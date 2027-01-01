//! `sg status`: what needs somebody, and then what is going on, in at most about 25 lines.

use crate::{one_line, say, short_oid, CliErr, Client};
use reqwest::Method;
use servegit_core::status::*;
use servegit_core::JobKind;

/// Of each list.
const PRS: usize = 8;
const ROWS: usize = 3;
const BUILDERS: usize = 6;

pub(crate) async fn run(client: &Client, (org, name): (String, String), json: bool, check: bool) -> Result<(), CliErr> {
    let status: RepoStatus = client.send(Method::GET, &format!("/api/v1/repos/{org}/{name}/status"), None::<&()>).await.map_err(|e| {
        // A server answers a path which it does not have with no words; one which has no such repository says so.
        if e.envelope.is_none() && e.message.starts_with("HTTP 404:") {
            CliErr::generic("the server has no status to give: it is older than this sg, or the address is wrong")
        } else {
            e
        }
    })?;
    if json {
        let value = match check {
            true => serde_json::json!({ "needs": status.needs, "builders_left_out": status.builders.is_none() }),
            false => serde_json::to_value(&status).map_err(|e| CliErr::generic(e.to_string()))?,
        };
        say(format_args!("{value:#}"));
    } else {
        let lines = match check {
            true => needs(&status, &format!("{org}/{name}")),
            false => text(&status, &format!("{org}/{name}")),
        };
        say(format_args!("{}", lines.join("\n")));
    }
    if check && !status.needs.is_empty() {
        std::process::exit(1);
    }
    Ok(())
}

fn took(secs: u64) -> String {
    match secs / 60 {
        0 => "under a minute".into(),
        m if m < 60 => format!("{m} min"),
        m if m < 24 * 60 => format!("{} h {} min", m / 60, m % 60),
        m => format!("{} d {} h", m / (24 * 60), m / 60 % 24),
    }
}

/// The first `max`, and how many are left out.
fn some<T>(all: &[T], max: usize, show: impl Fn(&T) -> String) -> String {
    let mut shown: Vec<String> = all.iter().take(max).map(show).collect();
    if all.len() > max {
        shown.push(format!("and {} more", all.len() - max));
    }
    shown.join(", ")
}

fn numbers(prs: &[i64]) -> String {
    prs.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(" ")
}

fn builds(kind: JobKind) -> &'static str {
    match kind {
        JobKind::QueueStage => "queue",
        JobKind::PrCheck => "PR check",
        JobKind::Trial => "trial",
    }
}

fn need(need: &Need, repo: &str) -> String {
    match need {
        Need::QueuePaused => format!("the queue is paused: it starts no build (an admin: sg queue resume -R {repo})"),
        Need::QueueOff => "the queue is switched off, and PRs are in it: nothing happens to them".into(),
        Need::NoBuilder { builds: kind, waiting, paused } => format!(
            "no builder for {} builds {}; waiting: {}, the longest {}",
            builds(*kind),
            if *paused { "takes work: a paused one is there for them" } else { "has asked for work for 10 minutes" },
            waiting.count,
            took(waiting.longest_secs)
        ),
        Need::SilentBuilder { name, heard_secs_ago: Some(secs) } => format!("builder {name} is silent for {}", took(*secs)),
        Need::SilentBuilder { name, heard_secs_ago: None } => format!("builder {name} has never been heard"),
        Need::LostBuild { job, prs, error, attempts, max_attempts } => {
            let error: String = one_line(error).chars().take(80).collect();
            format!("group {} lost its build #{job} (tried {attempts} of {max_attempts}): {error}", numbers(prs))
        }
        Need::Waits { by, prs } => {
            let who = match by.as_str() {
                "reviewer" => "a reviewer",
                "author" => "the author",
                _ => "an admin",
            };
            // A reviewer is nobody in particular; of an author it is a name.
            let list = some(prs, PRS, |p| match by.as_str() {
                "author" => format!("#{} by {} ({})", p.number, p.author, took(p.secs)),
                _ => format!("#{} ({})", p.number, took(p.secs)),
            });
            format!("waiting for {who}: {list}")
        }
    }
}

/// Several lines of one kind are one, so that the rest of the answer stays in sight.
fn needs(status: &RepoStatus, repo: &str) -> Vec<String> {
    let (mut lines, mut silent, mut lost) = (Vec::new(), Vec::new(), Vec::new());
    for n in &status.needs {
        match n {
            Need::SilentBuilder { .. } => silent.push(need(n, repo)),
            Need::LostBuild { .. } => lost.push(need(n, repo)),
            _ => lines.push((matches!(n, Need::Waits { .. }), need(n, repo))),
        }
    }
    let one = |all: &[String]| all.first().map(|first| match all.len() - 1 {
        0 => first.clone(),
        more => format!("{first} (and {more} more such)"),
    });
    // What has stopped first, then who is waited for.
    let at = lines.iter().position(|(waits, _)| *waits).unwrap_or(lines.len());
    let mut lines: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();
    for (offset, line) in [one(&silent), one(&lost)].into_iter().flatten().enumerate() {
        lines.insert(at + offset, line);
    }
    let unseen = if status.builders.is_none() { " (silent builders are not looked for: only an admin sees the builders)" } else { "" };
    match lines.is_empty() {
        true => vec![format!("Nothing needs anybody.{unseen}")],
        false => lines.into_iter().map(|line| format!("! {line}")).collect(),
    }
}

fn text(status: &RepoStatus, repo: &str) -> Vec<String> {
    let mut lines = needs(status, repo);
    let branch = &status.branch;
    lines.push(match &status.head {
        None => format!("{branch}: no commit yet"),
        Some(head) => {
            let landed = status.landed_secs_ago.map_or("no PR has landed".into(), |secs| format!("last PR landed {} ago", took(secs)));
            format!("{branch} {}: {landed}, {} in the last 24 h", short_oid(head), status.landed_in_a_day)
        }
    });

    let behind = match status.behind.count {
        0 => "none waits behind".into(),
        n => format!("{n} in no group, the longest in the queue for {}", took(status.behind.longest_secs)),
    };
    lines.push(format!("queue: groups under test: {}; {behind}", status.groups.len()));
    for g in status.groups.iter().take(ROWS) {
        let on = if g.branch == *branch { String::new() } else { format!(" onto {}", g.branch) };
        let builder = g.builder.as_deref().map_or("waits for a builder".into(), |b| format!("on {b}"));
        lines.push(format!("  {}{on}  stage {}  {}  {builder}", numbers(&g.prs), g.stage, took(g.secs)));
    }
    if status.groups.len() > ROWS {
        lines.push(format!("  and {} more groups", status.groups.len() - ROWS));
    }

    let waiting = match status.waiting.count {
        0 => "none waits".into(),
        n => format!("{n} waiting, the longest for {}", took(status.waiting.longest_secs)),
    };
    lines.push(format!("other builds: {} running; {waiting}", status.running.len()));
    for r in status.running.iter().take(ROWS) {
        lines.push(format!("  #{} {} {}  {}  on {}", r.job, builds(r.builds), r.what, took(r.secs), r.builder));
    }
    if status.running.len() > ROWS {
        lines.push(format!("  and {} more", status.running.len() - ROWS));
    }

    lines.push(match &status.builders {
        None => "builders: left out, only an admin sees them".into(),
        Some(all) if all.is_empty() => "builders: none".into(),
        Some(all) => {
            // Those at work and those not heard of late say more than the idle ones.
            let mut all: Vec<&BuilderStatus> = all.iter().collect();
            all.sort_by_key(|b| (!b.busy, b.heard_secs_ago.is_some_and(|s| s < 120)));
            format!("builders: {}", some(&all, BUILDERS, |b| builder(b)))
        }
    });
    lines
}

fn builder(b: &BuilderStatus) -> String {
    let at = if b.busy { "busy" } else { "free" };
    // The use of its key is written down at most once a minute.
    let heard = match b.heard_secs_ago {
        None => " (never heard)".into(),
        Some(secs) if secs < 120 => String::new(),
        Some(secs) => format!(" (heard {} ago)", took(secs)),
    };
    let paused = if b.paused { ", paused" } else { "" };
    format!("{} {at}{paused}{heard}", b.name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn quiet() -> RepoStatus {
        RepoStatus {
            branch: "main".into(),
            needs: vec![],
            head: Some("0123456789abcdef".into()),
            landed_secs_ago: Some(720),
            landed_in_a_day: 5,
            groups: vec![],
            behind: Waiting::default(),
            running: vec![],
            waiting: Waiting::default(),
            builders: Some(vec![]),
        }
    }

    /// Everything at once, and more of it than is shown.
    fn full() -> RepoStatus {
        let waits = |by: &str| Need::Waits { by: by.into(), prs: (1..=300).map(|number| WaitingPr { number, author: "a".into(), secs: 7200 }).collect() };
        let silent = |n| Need::SilentBuilder { name: format!("s{n}"), heard_secs_ago: Some(600) };
        let lost = |job| Need::LostBuild { job, prs: vec![1, 2], error: "disk full\nmore".into(), attempts: 1, max_attempts: 3 };
        let waiting = Waiting { count: 4, longest_secs: 180 };
        let mut needs = vec![Need::QueuePaused, Need::QueueOff];
        needs.extend([JobKind::Trial, JobKind::PrCheck, JobKind::QueueStage].map(|builds| Need::NoBuilder { builds, waiting: waiting.clone(), paused: false }));
        needs.extend([silent(1), silent(2), lost(8), lost(9), waits("reviewer"), waits("author"), waits("admin")]);
        RepoStatus {
            needs,
            groups: (1..=5).map(|job| GroupStatus { branch: "main".into(), prs: vec![job], job, stage: "merge".into(), secs: 360, builder: None }).collect(),
            running: (1..=5).map(|job| RunningBuild { job, builds: JobKind::PrCheck, what: "topic".into(), secs: 10, builder: "w".into() }).collect(),
            behind: waiting.clone(),
            waiting,
            builders: Some((0..20).map(|n| BuilderStatus { name: format!("b{n}"), busy: n == 19, paused: false, heard_secs_ago: Some(5) }).collect()),
            ..quiet()
        }
    }

    #[test]
    fn a_quiet_repository() {
        assert_eq!(text(&quiet(), "o/r"), [
            "Nothing needs anybody.",
            "main 01234567: last PR landed 12 min ago, 5 in the last 24 h",
            "queue: groups under test: 0; none waits behind",
            "other builds: 0 running; none waits",
            "builders: none",
        ]);
    }

    #[test]
    fn who_may_not_see_the_builders_is_told_so() {
        let lines = text(&RepoStatus { builders: None, head: None, ..quiet() }, "o/r");
        assert!(lines[0].starts_with("Nothing needs anybody. (silent builders are not looked for"), "{lines:?}");
        assert_eq!((lines[1].as_str(), lines.last().unwrap().as_str()), ("main: no commit yet", "builders: left out, only an admin sees them"));
    }

    #[test]
    fn long_lists_are_cut_and_say_so() {
        let lines = text(&full(), "o/r");
        assert!(lines.len() <= 25, "{} lines: {lines:#?}", lines.len());
        let all = lines.join("\n");
        for part in [
            "! the queue is paused",
            "! builder s1 is silent for 10 min (and 1 more such)",
            "! group #1 #2 lost its build #8 (tried 1 of 3): disk full more (and 1 more such)",
            "! waiting for a reviewer: #1 (2 h 0 min), ",
            "#8 (2 h 0 min), and 292 more",
            "! waiting for the author: #1 by a (2 h 0 min), ",
            "  and 2 more groups",
            "  and 2 more\n",
            "builders: b19 busy, b0 free, ",
            "and 14 more",
        ] {
            assert!(all.contains(part), "{part:?} is not in {all}");
        }
        let first_wait = lines.iter().position(|l| l.starts_with("! waiting")).unwrap();
        assert!(lines[..first_wait].iter().any(|l| l.contains("lost its build")), "what has stopped comes first: {lines:#?}");
    }
}
