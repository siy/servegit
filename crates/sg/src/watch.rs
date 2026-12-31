//! `sg pr wait` and `sg watch --mine`: an agent starts them in the background, and what they print wakes it.
//!
//! It goes straight into the agent's context, and strangers write titles, branch names, comments and logs. So a line holds
//! only numbers, words of servegit and commit ids; every other text of an answer passes through `word` or `commit`.

use crate::{CliErr, Client, say};
use reqwest::{Method, Response};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use servegit_core::*;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// So long without a byte, and the connection is dead or something on the way holds it back: the server sends an empty
/// line every 20 s when nothing happens. Then it is made anew.
pub const SILENCE: Duration = Duration::from_secs(90);
/// After that a PR is looked at again: that it waits for a reviewer is told by no event.
const LOOK: Duration = Duration::from_secs(30);
/// Before the next try, when the server does not answer.
const PAUSE: Duration = Duration::from_secs(2);
/// So long without a byte of the event stream, whatever was tried, and the command ends: nobody may wait for a server that
/// does not come back.
const AWAY: Duration = Duration::from_secs(30 * 60);
/// The exit code then.
const LOST: i32 = 7;

/// The events of a repository, across restarts of the server.
struct Tail {
    client: Client,
    repo: String,
    /// The last event seen.
    seq: i64,
    stream: Option<Response>,
    buf: Vec<u8>,
    /// When the event stream has given something last.
    heard: Instant,
    /// It was said that the server is away.
    told: bool,
}

enum Next {
    Event(Event),
    /// Nothing has happened for a while, or the connection has ended.
    Quiet,
    /// The server's newest event is older than this one, the last seen: it was restored from a backup.
    Gone(i64),
}

impl Tail {
    /// From `since` on, or from now on.
    async fn start(client: &Client, (org, name): (String, String), since: Option<i64>) -> Result<Tail, CliErr> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(SILENCE)
            .build()
            .map_err(|e| CliErr::generic(e.to_string()))?;
        let client = Client { http, base_url: client.base_url.clone(), token: client.token.clone(), idem_key: None };
        let repo = format!("{org}/{name}");
        let mut tail = Tail { client, repo, seq: 0, stream: None, buf: Vec::new(), heard: Instant::now(), told: false };
        // A fault of this first request ends the command: the address may be wrong.
        tail.seq = match since {
            Some(seq) => seq,
            None => newest(&tail.events(i64::MAX, false).await?)?,
        };
        Ok(tail)
    }

    async fn events(&self, since: i64, follow: bool) -> Result<Response, CliErr> {
        self.client.answer(&format!("/api/v1/events?repo={}&since={since}&follow={follow}", self.repo)).await
    }

    /// `path` is that of a thing in the repository.
    async fn ask<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, CliErr> {
        let path = format!("/api/v1/repos/{}/{path}", self.repo);
        loop {
            match self.client.send(Method::GET, &path, None::<&()>).await {
                Err(fault) => self.pause(fault).await?,
                answer => return answer,
            }
        }
    }

    /// For a wait without the event stream: here the answer itself shows that the server is there.
    async fn ask_only<T: DeserializeOwned>(&mut self, path: &str) -> Result<T, CliErr> {
        let answer = self.ask(path).await?;
        (self.heard, self.told) = (Instant::now(), false);
        Ok(answer)
    }

    /// An error if another try is in vain: the answer will not change, or it has gone on for too long.
    fn hope(&self, fault: CliErr) -> Result<(), CliErr> {
        if !fault.passing {
            return Err(fault);
        }
        if self.heard.elapsed() >= AWAY {
            let message = format!("gave up after {} minutes without the server; {}", AWAY.as_secs() / 60, fault.message);
            return Err(CliErr { exit_code: LOST, ..CliErr::generic(message) });
        }
        Ok(())
    }

    /// Before another try after no answer.
    async fn pause(&mut self, fault: CliErr) -> Result<(), CliErr> {
        self.hope(fault)?;
        if !self.told {
            eprintln!("the server does not answer, trying again");
        }
        self.told = true;
        tokio::time::sleep(PAUSE).await;
        Ok(())
    }

    async fn next(&mut self) -> Result<Next, CliErr> {
        loop {
            if let Some(end) = self.buf.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.buf.drain(..=end).collect();
                if line == b"\n" {
                    return Ok(Next::Quiet);
                }
                let event: Event = serde_json::from_slice(&line).map_err(|_| CliErr::generic("an event that this sg cannot read"))?;
                self.seq = event.seq;
                return Ok(Next::Event(event));
            }
            let Some(stream) = &mut self.stream else {
                let stream = match self.events(self.seq, true).await {
                    Ok(stream) => stream,
                    Err(fault) => {
                        self.pause(fault).await?;
                        return Ok(Next::Quiet);
                    }
                };
                let newest = newest(&stream)?;
                if newest < self.seq {
                    return Ok(Next::Gone(std::mem::replace(&mut self.seq, newest)));
                }
                self.stream = Some(stream);
                continue;
            };
            match stream.chunk().await {
                Ok(Some(bytes)) => {
                    (self.heard, self.told) = (Instant::now(), false);
                    self.buf.extend_from_slice(&bytes);
                }
                end => {
                    (self.stream, self.buf) = (None, Vec::new());
                    if end.is_err_and(|e| e.is_timeout()) {
                        let silent = SILENCE.as_secs();
                        let why = format!("the event stream was silent for {silent} s: a proxy holds it back, or the server is older than this sg");
                        self.pause(CliErr::no_answer(why)).await?;
                    } else {
                        // Nothing to speak of, if the server is there again after the pause.
                        self.hope(CliErr::no_answer("the event stream breaks off"))?;
                        tokio::time::sleep(PAUSE).await;
                    }
                    return Ok(Next::Quiet);
                }
            }
        }
    }
}

/// `sg events --follow`: every line as it comes, until the stream ends or is silent for too long.
pub async fn follow(client: &Client, path: &str, since: i64, silence: Duration) -> Result<(), CliErr> {
    let mut seen = since;
    let silent = |seen: i64| {
        let why = format!("the event stream was silent for {} s; go on with --since {seen}", silence.as_secs());
        CliErr { exit_code: LOST, ..CliErr::generic(why) }
    };
    let mut stream = tokio::time::timeout(silence, client.answer(path)).await.map_err(|_| silent(seen))??;
    let mut buf = Vec::new();
    loop {
        let part = tokio::time::timeout(silence, stream.chunk()).await.map_err(|_| silent(seen))?;
        let part = part.map_err(|e| CliErr::generic(e.to_string()))?;
        // The last line may have no end.
        buf.extend_from_slice(part.as_deref().unwrap_or(b"\n"));
        while let Some(end) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            if !line.trim().is_empty() && !say(format_args!("{}", line.trim())) {
                return Ok(());
            }
            seen = serde_json::from_str::<Event>(&line).map_or(seen, |event| event.seq);
        }
        if part.is_none() {
            return Ok(());
        }
    }
}

fn newest(answer: &Response) -> Result<i64, CliErr> {
    let number = answer.headers().get(NEWEST_EVENT).and_then(|n| n.to_str().ok()?.parse().ok());
    number.ok_or_else(|| CliErr::generic("the server does not say which event is its newest: it is older than this sg"))
}

/// A word of servegit, as `check_failed` or `pr.merged`.
fn word(text: &str) -> &str {
    if text.len() <= 40 && text.bytes().all(|b| b.is_ascii_lowercase() || b"._".contains(&b)) { text } else { "?" }
}

fn commit(text: &str) -> &str {
    if [40, 64].contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit()) { text } else { "?" }
}

/// Why nothing more happens to the PR by itself, as a word and what belongs to it; None while there is hope.
async fn look(tail: &mut Tail, number: i64) -> Result<Option<(&'static str, String)>, CliErr> {
    // The entry first: a PR that is closed leaves the queue after that, and has to be seen as closed.
    let entry = match tail.ask::<QueueEntry>(&format!("pulls/{number}/queue-entry")).await {
        Err(e) if e.envelope.as_ref().is_some_and(|e| e.error.code == ErrorCode::NotFound) => None,
        entry => Some(entry?),
    };
    let pr: PullRequest = tail.ask(&format!("pulls/{number}")).await?;
    match pr.state {
        PrState::Merged => return Ok(Some(("merged", commit(&pr.merged_commit_oid.unwrap_or_default()).into()))),
        PrState::Closed => return Ok(Some(("closed", String::new()))),
        PrState::Open => {}
    }
    let Some(entry) = entry else { return Ok(None) };
    let reason = entry.eviction_reason.unwrap_or_default();
    Ok(match (entry.state, entry.action_required_by.as_str()) {
        (QueueEntryState::Evicted, _) if reason == "merge_conflict" => Some(("conflict", String::new())),
        (QueueEntryState::Evicted, _) => Some(("evicted", word(&reason).into())),
        // Out of the queue; somebody has to put it in again.
        (QueueEntryState::Dequeued, _) => Some(("needs_action", "author".into())),
        (QueueEntryState::Waiting, by @ ("reviewer" | "author" | "admin")) => Some(("needs_action", by.into())),
        _ => None,
    })
}

pub async fn pr_wait(client: &Client, repo: (String, String), number: i64, json: bool) -> Result<(), CliErr> {
    let mut tail = Tail::start(client, repo, None).await?;
    let (end, more) = 'end: loop {
        let looked = Instant::now();
        if let Some(end) = look(&mut tail, number).await? {
            break end;
        }
        // An event is only the sign to look again. One thing it alone tells: the PR did not fit on what its parent became.
        loop {
            match tail.next().await? {
                Next::Event(e) if e.entity_type == "pull_request" && e.entity_id == number.to_string() => {
                    if e.event_type == "pr.restack_conflict" {
                        break 'end ("conflict", String::new());
                    }
                    break;
                }
                Next::Event(_) if looked.elapsed() < LOOK => {}
                _ => break,
            }
        }
    };
    if json {
        println!("{}", json!({ "pr": number, "end": end, "more": more }));
    } else {
        println!("{}", format!("PR {number} {end} {more}").trim_end());
    }
    if end != "merged" {
        std::process::exit(1);
    }
    Ok(())
}

/// The job when it has ended.
pub async fn job_wait(client: &Client, repo: (String, String), id: i64, poll: Duration) -> Result<Job, CliErr> {
    let mut tail = Tail::start(client, repo, Some(0)).await?;
    let path = format!("jobs/{id}");
    // A fault of the first request ends the command: the address may be wrong.
    let mut job: Job = tail.client.send(Method::GET, &format!("/api/v1/repos/{}/{path}", tail.repo), None::<&()>).await?;
    while !job.state.is_terminal() {
        tokio::time::sleep(poll).await;
        job = tail.ask_only(&path).await?;
    }
    Ok(job)
}

/// Who the caller is, and what is known to be theirs or not. Each PR and job is asked for once.
struct Mine {
    name: String,
    pulls: HashMap<i64, bool>,
    jobs: HashMap<i64, bool>,
}

impl Mine {
    async fn pull(&mut self, tail: &mut Tail, number: i64) -> Result<bool, CliErr> {
        if let Some(mine) = self.pulls.get(&number) {
            return Ok(*mine);
        }
        let pr: PullRequest = tail.ask(&format!("pulls/{number}")).await?;
        self.pulls.insert(number, pr.author == self.name);
        Ok(pr.author == self.name)
    }

    async fn job(&mut self, tail: &mut Tail, id: i64) -> Result<bool, CliErr> {
        if let Some(mine) = self.jobs.get(&id) {
            return Ok(*mine);
        }
        let job: Job = tail.ask(&format!("jobs/{id}")).await?;
        let mut mine = job.kind != JobKind::QueueStage && job.requested_by == self.name;
        if job.kind == JobKind::QueueStage {
            for number in job.meta["prs"].as_array().into_iter().flatten().filter_map(Value::as_i64) {
                mine |= self.pull(tail, number).await?;
            }
        }
        self.jobs.insert(id, mine);
        Ok(mine)
    }
}

pub async fn watch(client: &Client, repo: (String, String), since: Option<i64>, json: bool) -> Result<(), CliErr> {
    let mut tail = Tail::start(client, repo, since).await?;
    let me: WhoAmI = tail.client.send(Method::GET, "/api/v1/principals/me", None::<&()>).await?;
    let mut mine = Mine { name: me.principal.name, pulls: HashMap::new(), jobs: HashMap::new() };
    loop {
        let next = tail.next().await?;
        if let Next::Gone(_) = next {
            // The restored server gives the same numbers again, to other things.
            (mine.pulls, mine.jobs) = (HashMap::new(), HashMap::new());
        }
        let read_on = match next {
            Next::Quiet => true,
            Next::Gone(seq) if json => say(format_args!("{}", json!({ "seq": tail.seq, "gone": seq }))),
            Next::Gone(seq) => say(format_args!(
                "{} the server has no event {seq} any more: some may be missing here, going on from now",
                tail.seq
            )),
            Next::Event(e) => {
                let Ok(number) = e.entity_id.parse::<i64>() else { continue };
                let (what, is_mine) = match e.entity_type.as_str() {
                    "pull_request" => ("PR", mine.pull(&mut tail, number).await?),
                    "job" => ("job", mine.job(&mut tail, number).await?),
                    _ => continue,
                };
                if !is_mine {
                    continue;
                }
                let (event, more) = (word(&e.event_type), more(&e));
                if json {
                    say(format_args!("{}", json!({ "seq": e.seq, what.to_lowercase(): number, "event": event, "more": more })))
                } else {
                    say(format_args!("{}", format!("{} {what} {number} {event} {more}", e.seq).trim_end()))
                }
            }
        };
        if !read_on {
            return Ok(());
        }
    }
}

/// The state, the reason or the commit that an event tells.
fn more(e: &Event) -> String {
    let text = |key: &str| e.payload[key].as_str();
    let reason = text("reason").filter(|_| e.event_type.starts_with("queue."));
    let oid = text("merged_commit_oid").or_else(|| text("head_oid"));
    [text("state").map(word), reason.map(word), oid.map(commit)].into_iter().flatten().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A server that knows the events, and the address of it. To each later request it gives the next of `answers`, and
    /// the last one again and again.
    async fn server(answers: &[(&str, &str)]) -> Client {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let events = (format!("200 OK\r\n{NEWEST_EVENT}: 1"), "");
        let later = answers.iter().map(|(status, body)| (status.to_string(), *body));
        let whole = |(status, body): (String, &str)| {
            // A body that is said to be longer never comes.
            let length = if status.contains("Content-Length") { "".into() } else { format!("\r\nContent-Length: {}", body.len()) };
            format!("HTTP/1.1 {status}{length}\r\nConnection: close\r\n\r\n{body}")
        };
        let answers: Vec<String> = std::iter::once(events).chain(later).map(whole).collect();
        tokio::spawn(async move {
            let mut open = Vec::new();
            for n in 0..1000 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 4096]).await;
                stream.write_all(answers[n.min(answers.len() - 1)].as_bytes()).await.unwrap();
                open.push(stream);
            }
        });
        Client { http: reqwest::Client::new(), base_url, token: "t".into(), idem_key: None }
    }

    async fn wait_ends_with(answers: &[(&str, &str)]) -> String {
        let client = server(answers).await;
        let wait = pr_wait(&client, ("o".into(), "r".into()), 7, false);
        let end = tokio::time::timeout(Duration::from_secs(20), wait).await;
        end.expect("it waits on").expect_err("no fault").message
    }

    #[tokio::test]
    async fn an_answer_that_does_not_pass_ends_the_wait_though_it_is_not_in_the_form_of_servegit() {
        assert_eq!(wait_ends_with(&[("404 Not Found", "<p>\n\u{1b}no</p>")]).await, "HTTP 404: <p> no</p>");
        assert_eq!(wait_ends_with(&[("401 Unauthorized", "")]).await, "HTTP 401: ");
        assert_eq!(wait_ends_with(&[("403 Forbidden", "")]).await, "HTTP 403: ");
        assert!(wait_ends_with(&[("200 OK", "<p>log in</p>")]).await.starts_with("failed parsing JSON"));
    }

    #[tokio::test]
    async fn a_proxy_without_its_server_is_asked_again_but_not_for_ever() {
        let answers = ["502 Bad Gateway", "503 Service Unavailable", "429 Too Many Requests", "404 Not Found"].map(|a| (a, ""));
        assert_eq!(wait_ends_with(&answers).await, "HTTP 404: ");

        let client = server(&[("502 Bad Gateway", "")]).await;
        let mut tail = Tail::start(&client, ("o".into(), "r".into()), None).await.ok().unwrap();
        tail.heard = long_ago();
        let end = tokio::time::timeout(Duration::from_secs(1), tail.ask::<Value>("pulls/7")).await;
        let end = end.expect("it waits on").expect_err("no fault");
        assert_eq!(end.message, "gave up after 30 minutes without the server; HTTP 502: ");
        assert_eq!(end.exit_code, LOST);
    }

    /// Answers to other requests do not count: a stream that is held back would never bring an event.
    #[tokio::test]
    async fn an_event_stream_that_is_held_back_is_made_anew_but_not_for_ever() {
        // The head of the answer comes, and of its body never a byte.
        let held = format!("200 OK\r\n{NEWEST_EVENT}: 1\r\nContent-Length: 9");
        let client = server(&[(&held, "")]).await;
        let mut tail = Tail::start(&client, ("o".into(), "r".into()), None).await.ok().unwrap();
        // The real time is that of `SILENCE`; a test of the whole program waits for it.
        tail.client.http = reqwest::Client::builder().read_timeout(Duration::from_millis(200)).build().unwrap();
        for _ in 0..2 {
            assert!(matches!(tail.next().await, Ok(Next::Quiet)));
        }
        tail.heard = long_ago();
        let end = tail.next().await.err().map(|e| (e.exit_code, e.message)).expect("it waits on");
        assert!(end.0 == LOST && end.1.contains("silent for 90 s: a proxy holds it back"), "{end:?}");
    }

    /// A job may run for longer than that.
    #[tokio::test]
    async fn without_the_event_stream_every_answer_counts() {
        let client = server(&[("200 OK", "1"), ("502 Bad Gateway", ""), ("404 Not Found", "")]).await;
        let mut tail = Tail::start(&client, ("o".into(), "r".into()), None).await.ok().unwrap();
        tail.heard = long_ago();
        assert_eq!(tail.ask_only::<Value>("jobs/7").await.ok(), Some(json!(1)));
        assert_eq!(tail.ask_only::<Value>("jobs/7").await.expect_err("no fault").message, "HTTP 404: ");
    }

    #[tokio::test]
    async fn events_followed_end_when_nothing_comes_and_name_the_last_one() {
        let event = json!({"seq": 5, "repo_id": 1, "event_type": "e", "entity_type": "t", "entity_id": "1", "actor_id": 1, "payload": {}, "created_at": 1});
        let one = format!("{event}\n");
        let client = server(&[("200 OK\r\nContent-Length: 9999", &one)]).await;
        client.answer("/").await.ok().unwrap();
        let follow = follow(&client, "/", 3, Duration::from_millis(500));
        let end = tokio::time::timeout(Duration::from_secs(20), follow).await.expect("it waits on").expect_err("no fault");
        assert_eq!((end.exit_code, end.message.ends_with("; go on with --since 5")), (LOST, true), "{}", end.message);
    }

    fn long_ago() -> Instant {
        Instant::now().checked_sub(AWAY).unwrap()
    }
}
