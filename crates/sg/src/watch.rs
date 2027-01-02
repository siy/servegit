//! `sg pr wait` and `sg watch --mine`: an agent starts them in the background, and what they print wakes it. With them the
//! other commands that wait for the server.
//!
//! What those two print goes straight into the agent's context, and strangers write titles, branch names, comments and
//! logs. So a line holds only numbers, words of servegit and commit ids; every other text of an answer passes through
//! `word` or `commit`.

use crate::{CliErr, Client, say};
use reqwest::{Method, Response};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use servegit_core::*;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// So long without a byte, and the connection is dead or something on the way holds it back: the server sends an empty
/// line every 20 s when nothing happens. Then it is made anew.
const SILENCE: Duration = Duration::from_secs(90);
/// After that a PR is looked at again: that it waits for a reviewer is told by no event.
const LOOK: Duration = Duration::from_secs(30);
/// Before the next try, when the server does not answer.
const PAUSE: Duration = Duration::from_secs(2);
/// So long without a byte of the event stream, whatever was tried, and the command ends: nobody may wait for a server that
/// does not come back.
const AWAY: Duration = Duration::from_secs(30 * 60);
/// The exit code then.
const LOST: i32 = 7;
/// The exit code when for as long no builder was there for it.
const NO_BUILDER: i32 = 8;

/// The events of a repository, across restarts of the server.
struct Tail {
    client: Client,
    /// `org/name`, or empty for the events of all repositories.
    repo: String,
    /// The last event seen.
    seq: i64,
    /// When the server made it. Another time for that number, and the server was restored from a backup.
    time: Option<i64>,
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
    /// The server does not have this one, the last seen, any more: it was restored from a backup.
    Gone(i64),
}

impl Tail {
    fn new(client: &Client, repo: String) -> Result<Tail, CliErr> {
        let mut http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(SILENCE);
        if let Some(ref w) = client.way {
            http = http.unix_socket(w.path().to_path_buf()).no_proxy();
        }
        let http = http
            .build()
            .map_err(|e| CliErr::generic(e.to_string()))?;
        let client = Client {
            http,
            address: client.address.clone(),
            base_url: client.base_url.clone(),
            way: client.way.clone(),
            token: client.token.clone(),
            idem_key: None,
        };
        Ok(Tail { client, repo, seq: 0, time: None, stream: None, buf: Vec::new(), heard: Instant::now(), told: false })
    }

    /// From `since` on, or from now on. A fault of this first request ends the command: the address may be wrong.
    async fn start(client: &Client, repo: String, since: Option<i64>) -> Result<Tail, CliErr> {
        let mut tail = Tail::new(client, repo)?;
        let (newest, time) = marks(&tail.events(since.unwrap_or(i64::MAX), false).await?)?;
        (tail.seq, tail.time) = (since.unwrap_or(newest), time);
        Ok(tail)
    }

    async fn events(&self, since: i64, follow: bool) -> Result<Response, CliErr> {
        let repo = if self.repo.is_empty() { String::new() } else { format!("&repo={}", self.repo) };
        self.client.answer(&format!("/api/v1/events?since={since}&follow={follow}{repo}")).await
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
                (self.seq, self.time) = (event.seq, Some(event.created_at));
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
                let (newest, time) = marks(&stream)?;
                if newest < self.seq || self.time.is_some_and(|seen| time.is_some_and(|now| now != seen)) {
                    self.time = None;
                    return Ok(Next::Gone(std::mem::replace(&mut self.seq, newest)));
                }
                (self.stream, self.time) = (Some(stream), time.or(self.time));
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

/// The number of the server's newest event, and when the event asked from was made.
fn marks(answer: &Response) -> Result<(i64, Option<i64>), CliErr> {
    let number = |name| answer.headers().get(name).and_then(|n| n.to_str().ok()?.parse().ok());
    let newest = number(NEWEST_EVENT);
    let newest = newest.ok_or_else(|| CliErr::generic("the server does not say which event is its newest: it is older than this sg"))?;
    Ok((newest, number(EVENT_TIME)))
}

fn gone(seq: i64) -> String {
    format!("event {seq} is not on the server any more, as after a restore from a backup: some may be missing here, going on from now")
}

/// A restored server gives the number of a PR or a job again. Nobody may take another's end for that of their own.
fn same(what: &str, number: i64, made: &mut Option<i64>, now: i64) -> Result<(), CliErr> {
    if *made.get_or_insert(now) == now {
        return Ok(());
    }
    let message = format!("{what} {number} is another one now: the server was restored from a backup, and yours is not there any more");
    // Not 1: that is the end of a job which has failed.
    Err(CliErr { exit_code: ErrorCode::NotFound.cli_exit_code(), ..CliErr::generic(message) })
}

/// A word of servegit, as `check_failed` or `pr.merged`.
fn word(text: &str) -> &str {
    if text.len() <= 40 && text.bytes().all(|b| b.is_ascii_lowercase() || b"._".contains(&b)) { text } else { "?" }
}

fn commit(text: &str) -> &str {
    if [40, 64].contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit()) { text } else { "?" }
}

/// Why nothing more happens to the PR by itself, as a word and what belongs to it; None while there is hope. `made` is when
/// the PR was made, once that is known, `since` how long no builder has been there.
async fn look(tail: &mut Tail, number: i64, made: &mut Option<i64>, restored: bool, since: &mut Option<Instant>) -> Result<Option<(&'static str, String)>, CliErr> {
    // The entry first: a PR that is closed leaves the queue after that, and has to be seen as closed.
    let entry = match tail.ask::<QueueEntry>(&format!("pulls/{number}/queue-entry")).await {
        Err(e) if e.envelope.as_ref().is_some_and(|e| e.error.code == ErrorCode::NotFound) => None,
        entry => Some(entry?),
    };
    let pr: PullRequest = tail.ask(&format!("pulls/{number}")).await?;
    same("PR", number, made, pr.created_at)?;
    match pr.state {
        PrState::Merged => return Ok(Some(("merged", commit(&pr.merged_commit_oid.unwrap_or_default()).into()))),
        PrState::Closed => return Ok(Some(("closed", String::new()))),
        PrState::Open => {}
    }
    // The restore has taken it out of the queue, perhaps, and nobody would put it in again.
    let Some(entry) = entry else { return Ok(restored.then(|| ("needs_action", "author not_in_queue".into()))) };
    let who = format!("PR #{number}");
    let nobody = match entry.held.as_deref() {
        Some("paused") => Some(format!("{who} waits: the queue is paused. An admin lets it go on with sg queue resume -R {}", tail.repo)),
        Some(_) => Some(format!("{who} waits: the queue is switched off, by the setting queue.enabled")),
        None => entry.no_builder.then(|| crate::no_builder(&who, JobKind::QueueStage, &tail.repo, entry.builders_paused)),
    };
    let reason = entry.eviction_reason.unwrap_or_default();
    // What a person has to do comes before the word that nobody builds.
    let why = match entry.waiting_reason.as_deref().unwrap_or_default() {
        "dependency_not_merged" => "parent_not_in_queue".to_string(),
        why => match why.strip_prefix("waits for approval of #").and_then(|n| n.parse::<i64>().ok()) {
            Some(parent) => format!("approval_required PR {parent}"),
            None if why.starts_with("error: ") => "error".into(),
            None => word(why).into(),
        },
    };
    let end = match (entry.state, entry.action_required_by.as_str()) {
        (QueueEntryState::Evicted, _) if reason == "merge_conflict" => Some(("conflict", String::new())),
        (QueueEntryState::Evicted, _) => Some(("evicted", format!("{}{}", word(&reason), of_job(entry.eviction_details.as_ref())))),
        // Out of the queue; somebody has to put it in again.
        (QueueEntryState::Dequeued, _) => Some(("needs_action", "author dequeued".into())),
        (QueueEntryState::Waiting, by @ ("reviewer" | "author" | "admin")) => Some(("needs_action", format!("{by} {why}"))),
        _ => None,
    };
    if end.is_none() {
        alone(since, nobody)?;
    }
    Ok(end)
}

/// Which build put it out: ` job 7`, from the details of an eviction.
fn of_job(details: Option<&Value>) -> String {
    details.and_then(|d| d["job_id"].as_i64()).map(|id| format!(" job {id}")).unwrap_or_default()
}

/// 1 is the word of a PR or a job that has not come through. So a fault that would be a 1 too gets the code of a server
/// that gives no answer.
fn no_verdict(fault: CliErr) -> CliErr {
    CliErr { exit_code: if fault.exit_code == 1 { LOST } else { fault.exit_code }, ..fault }
}

pub async fn pr_wait(client: &Client, repo: (String, String), number: i64, json: bool) -> Result<(), CliErr> {
    if !pr_end(client, repo, number, json).await.map_err(no_verdict)? {
        std::process::exit(1);
    }
    Ok(())
}

/// Says how it ended; `true` if it was merged.
async fn pr_end(client: &Client, (org, name): (String, String), number: i64, json: bool) -> Result<bool, CliErr> {
    let mut tail = Tail::start(client, format!("{org}/{name}"), None).await?;
    let (mut made, mut restored, mut since) = (None, false, None);
    let (end, more) = 'end: loop {
        let looked = Instant::now();
        if let Some(end) = look(&mut tail, number, &mut made, restored, &mut since).await? {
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
                Next::Gone(seq) => {
                    eprintln!("{}", gone(seq));
                    restored = true;
                    break;
                }
                _ => break,
            }
        }
    };
    if json {
        println!("{}", json!({ "pr": number, "end": end, "more": more }));
    } else {
        println!("{}", format!("PR {number} {end} {more}").trim_end());
    }
    Ok(end == "merged")
}

/// The job when it has ended.
pub async fn job_wait(client: &Client, repo: (String, String), id: i64, poll: Duration) -> Result<Job, CliErr> {
    job_end(client, repo, id, poll).await.map_err(no_verdict)
}

async fn job_end(client: &Client, (org, name): (String, String), id: i64, poll: Duration) -> Result<Job, CliErr> {
    let mut tail = Tail::new(client, format!("{org}/{name}"))?;
    let path = format!("jobs/{id}");
    // A fault of the first request ends the command: the address may be wrong.
    let mut job: Job = tail.client.send(Method::GET, &format!("/api/v1/repos/{}/{path}", tail.repo), None::<&()>).await?;
    let mut made = Some(job.created_at);
    let mut since = None;
    while !job.state.is_terminal() {
        alone(&mut since, crate::nobody(&job))?;
        tokio::time::sleep(poll).await;
        job = tail.ask_only(&path).await?;
        same("job", id, &mut made, job.created_at)?;
    }
    Ok(job)
}

/// Says once why nobody builds, and gives up when it has been so for too long.
fn alone(since: &mut Option<Instant>, nobody: Option<String>) -> Result<(), CliErr> {
    let Some(why) = nobody else {
        *since = None;
        return Ok(());
    };
    if since.is_none() {
        eprintln!("{why}");
    }
    if since.get_or_insert_with(Instant::now).elapsed() < AWAY {
        return Ok(());
    }
    let message = format!("gave up after {} minutes: {why}", AWAY.as_secs() / 60);
    Err(CliErr { exit_code: NO_BUILDER, ..CliErr::generic(message) })
}

/// Who the caller is, and what is known to be theirs or not. Each PR and job is asked for once.
struct Mine {
    name: String,
    pulls: HashMap<i64, bool>,
    jobs: HashMap<i64, bool>,
    /// Issues whose claim I have lost; the next one who claims such an issue may do my work again.
    lost: HashSet<i64>,
}

impl Mine {
    /// What an event of an issue says to me: only what has happened to a claim of mine, and not by me.
    fn issue(&mut self, number: i64, e: &Event) -> Option<String> {
        let me = e.payload["assignee"] == self.name.as_str();
        match e.event_type.as_str() {
            "issue.claim_ends_soon" if me => {
                let left = (e.payload["claim_expires_at"].as_i64().unwrap_or_default() - e.created_at).max(0);
                Some(format!("{} min", left / 60_000))
            }
            "issue.claim_expired" if me => {
                self.lost.insert(number);
                Some(String::new())
            }
            "issue.released" if me => Some(String::new()),
            "issue.closed" if me => Some(e.payload["closed_by_pr"].as_i64().map(|pr| format!("PR {pr}")).unwrap_or_default()),
            "issue.claimed" => (self.lost.remove(&number) && !me).then(|| "somebody_else".into()),
            _ => None,
        }
    }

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

pub async fn watch(client: &Client, (org, name): (String, String), since: Option<i64>, json: bool) -> Result<(), CliErr> {
    let mut tail = Tail::start(client, format!("{org}/{name}"), since).await?;
    let me: WhoAmI = tail.client.send(Method::GET, "/api/v1/principals/me", None::<&()>).await?;
    let mut mine = Mine { name: me.principal.name, pulls: HashMap::new(), jobs: HashMap::new(), lost: HashSet::new() };
    loop {
        let next = tail.next().await?;
        if let Next::Gone(_) = next {
            // The restored server gives the same numbers again, to other things.
            (mine.pulls, mine.jobs, mine.lost) = (HashMap::new(), HashMap::new(), HashSet::new());
        }
        let read_on = match next {
            Next::Quiet => true,
            Next::Gone(seq) if json => say(format_args!("{}", json!({ "seq": tail.seq, "gone": seq }))),
            Next::Gone(seq) => say(format_args!("{} {}", tail.seq, gone(seq))),
            Next::Event(e) => {
                let Ok(number) = e.entity_id.parse::<i64>() else { continue };
                let (what, more) = match e.entity_type.as_str() {
                    "pull_request" => ("PR", mine.pull(&mut tail, number).await?.then(|| more(&e))),
                    "job" => ("job", mine.job(&mut tail, number).await?.then(|| more(&e))),
                    "issue" => ("issue", mine.issue(number, &e)),
                    _ => continue,
                };
                let Some(more) = more else { continue };
                let event = word(&e.event_type);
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

/// `sg events --follow`: each event as the server gives it, one JSON object to a line.
pub async fn follow(client: &Client, repo: String, since: i64) -> Result<(), CliErr> {
    let mut tail = Tail::start(client, repo, Some(since)).await?;
    loop {
        let read_on = match tail.next().await? {
            Next::Quiet => true,
            Next::Gone(seq) => {
                eprintln!("{}", gone(seq));
                true
            }
            Next::Event(e) => say(format_args!("{}", serde_json::to_string(&e).unwrap_or_default())),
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
    let words = [text("state").map(word), reason.map(word), oid.map(commit)].into_iter().flatten().collect::<Vec<_>>().join(" ");
    words + &of_job(e.payload.get("details"))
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
        Client { http: reqwest::Client::new(), address: base_url.clone(), base_url, way: None, token: "t".into(), idem_key: None }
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

    /// 1 is a PR that has not come through, or a red job: no fault may look like it.
    #[tokio::test]
    async fn a_fault_has_another_exit_code_than_the_end_of_a_pull_request() {
        let gone = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap();
        let nobody = Client { http: reqwest::Client::new(), address: String::new(), base_url: format!("http://{gone}"), way: None, token: "t".into(), idem_key: None };
        let strange = server(&[("200 OK", "<p>log in</p>")]).await;
        let repo = || ("o".to_string(), "r".to_string());
        for client in [&nobody, &strange] {
            assert_eq!(pr_wait(client, repo(), 7, false).await.expect_err("no fault").exit_code, LOST);
            assert_eq!(job_wait(client, repo(), 7, PAUSE).await.expect_err("no fault").exit_code, LOST);
        }
    }

    #[tokio::test]
    async fn a_proxy_without_its_server_is_asked_again_but_not_for_ever() {
        let answers = ["502 Bad Gateway", "503 Service Unavailable", "429 Too Many Requests", "404 Not Found"].map(|a| (a, ""));
        assert_eq!(wait_ends_with(&answers).await, "HTTP 404: ");

        let client = server(&[("502 Bad Gateway", "")]).await;
        let mut tail = Tail::start(&client, "o/r".into(), None).await.ok().unwrap();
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
        let mut tail = Tail::start(&client, "o/r".into(), None).await.ok().unwrap();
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
        let mut tail = Tail::start(&client, "o/r".into(), None).await.ok().unwrap();
        tail.heard = long_ago();
        assert_eq!(tail.ask_only::<Value>("jobs/7").await.ok(), Some(json!(1)));
        assert_eq!(tail.ask_only::<Value>("jobs/7").await.expect_err("no fault").message, "HTTP 404: ");
    }

    #[test]
    fn a_job_without_a_builder_is_given_up_only_when_it_was_so_all_the_time() {
        let job = |no_builder| -> Job {
            serde_json::from_value(json!({
                "id": 3, "repo_id": 1, "repo": "o/r", "kind": "trial", "requested_by": "a", "priority": 1, "profile": "p",
                "base_oid": "", "head_oid": "", "variants": [], "state": "queued", "attempt": 0, "max_attempts": 3,
                "meta": {}, "created_at": 1, "no_builder": no_builder
            }))
            .unwrap()
        };
        let mut since = Some(long_ago());
        assert!(alone(&mut since, crate::nobody(&job(false))).is_ok() && since.is_none());
        assert!(alone(&mut since, crate::nobody(&job(true))).is_ok() && since.is_some());
        since = Some(long_ago());
        let end = alone(&mut since, crate::nobody(&job(true))).expect_err("it waits on");
        assert!(end.exit_code == NO_BUILDER && end.message.contains("no builder for trials has asked"), "{}", end.message);
    }

    #[tokio::test]
    async fn a_pull_request_in_a_queue_without_a_builder_is_given_up_only_when_it_was_so_all_the_time() {
        let entry = |no_builder: bool| {
            json!({
                "id": 1, "repo_id": 1, "branch": "main", "pr_number": 7, "priority": 1, "original_enqueued_at": 1, "state": "queued",
                "action_required_by": "none", "created_at": 1, "updated_at": 1, "no_builder": no_builder
            })
            .to_string()
        };
        let pull = json!({
            "id": 1, "repo_id": 1, "number": 7, "author": "a", "title": "", "body": "", "state": "open", "base_branch": "main",
            "head_branch": "h", "base_oid": "", "head_oid": "", "merge_strategy": "squash", "meta": {}, "created_at": 1, "updated_at": 1
        })
        .to_string();
        for (nobody, before, after) in [(false, Some(long_ago()), Ok(false)), (true, None, Ok(true)), (true, Some(long_ago()), Err(NO_BUILDER))] {
            let client = server(&[("200 OK", &entry(nobody)), ("200 OK", &pull)]).await;
            let mut tail = Tail::start(&client, "o/r".into(), None).await.ok().unwrap();
            let mut since = before;
            let end = look(&mut tail, 7, &mut None, false, &mut since).await;
            assert_eq!(end.map(|_| since.is_some()).map_err(|e| e.exit_code), after);
        }
    }

    fn long_ago() -> Instant {
        Instant::now().checked_sub(AWAY).unwrap()
    }
}
