/// The println of std panics when nobody reads on: `sg job list | head -1`, or a runner whose log reader has ended.
macro_rules! println {
    ($($text:tt)*) => {{ $crate::say(format_args!($($text)*)); }};
}

mod copies;
mod runner;
mod server;
mod status;
mod watch;
mod way;

use clap::{Parser, Subcommand};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use servegit_core::*;
use std::ffi::OsString;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;
use tokio_stream::StreamExt;

#[derive(Debug, Default, Serialize, Deserialize)]
struct CliConfig {
    url: Option<String>,
    token: Option<String>,
    default_org: Option<String>,
}

#[derive(Parser)]
#[command(name = "sg", version = servegit_core::VERSION, about = "CLI client for servegit")]
struct Cli {
    /// Server base URL (or SERVEGIT_URL)
    #[arg(long, env = "SERVEGIT_URL", global = true)]
    url: Option<String>,

    /// API bearer token (or SERVEGIT_TOKEN)
    #[arg(long, env = "SERVEGIT_TOKEN", hide_env_values = true, global = true)]
    token: Option<String>,

    /// Target repository as <org>/<repo> (or auto-detected from git remote origin)
    #[arg(short = 'R', long, env = "SERVEGIT_REPO", global = true)]
    repo: Option<String>,

    /// Output structured JSON
    #[arg(long, global = true)]
    json: bool,

    /// Idempotency key for mutating requests
    #[arg(long, global = true)]
    idempotency_key: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// What needs somebody, and then main, the queue, the builds and the builders
    Status {
        /// Only what needs somebody, and exit 1 if anything does (for a cron line)
        #[arg(long)]
        check: bool,
    },
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    Principal {
        #[command(subcommand)]
        cmd: PrincipalCmd,
    },
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    Pr {
        #[command(subcommand)]
        cmd: PrCmd,
    },
    Queue {
        #[command(subcommand)]
        cmd: QueueCmd,
    },
    Flaky {
        #[command(subcommand)]
        cmd: FlakyCmd,
    },
    Issue {
        #[command(subcommand)]
        cmd: IssueCmd,
    },
    Trial {
        #[command(subcommand)]
        cmd: TrialCmd,
    },
    Job {
        #[command(subcommand)]
        cmd: JobCmd,
    },
    Worker {
        #[command(subcommand)]
        cmd: WorkerCmd,
    },
    Runner {
        #[command(subcommand)]
        cmd: RunnerCmd,
    },
    Server {
        #[command(subcommand)]
        cmd: ServerCmd,
    },
    /// Save the running server, all repositories and its host key, as one tar archive (admin)
    ///
    /// With --keep-in it is for a timer on another machine: a new archive in that folder, and the old ones that are too many go.
    /// The token needs the scope `backup` only. --check says how old the newest one is, and asks no server.
    #[command(group(clap::ArgGroup::new("what").required(true).args(["output", "keep_in", "check"])))]
    Backup {
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long, value_name = "FOLDER")]
        keep_in: Option<PathBuf>,
        /// With --output: no file and exit code 9 if the server's fingerprint is still this one
        #[arg(long, value_name = "FINGERPRINT", requires = "output", conflicts_with_all = ["keep_in", "check"])]
        unless: Option<String>,
        /// With --keep-in: make no archive while no default branch has moved, unless the newest is this old (30m, 1h, 2d)
        #[arg(long, value_name = "TIME", requires = "keep_in", conflicts_with_all = ["output", "check"], value_parser = copies::span)]
        at_least_every: Option<std::time::Duration>,
        /// With --keep-in: so many of the newest stay
        #[arg(long, default_value_t = 24, requires = "keep_in", value_parser = clap::value_parser!(u32).range(1..))]
        last: u32,
        /// With --keep-in: and the last one of each of so many days
        #[arg(long, default_value_t = 14, requires = "keep_in")]
        days: u32,
        /// With --keep-in: a new archive is restored beside it and looked at before it counts; needs the program servegitd
        #[arg(long, requires = "keep_in")]
        verify: bool,
        /// Ends with 1 if the newest archive in this folder is too old, or there is none
        #[arg(long, value_name = "FOLDER")]
        check: Option<PathBuf>,
        /// With --check: what is too old
        #[arg(long, default_value_t = 26, requires = "check")]
        max_age_hours: u32,
    },
    /// Run on, and print one short line for each event about your own pull requests and jobs
    ///
    /// Lines hold only numbers, words of servegit and commit ids: `<seq> PR <n> <event> ...` or `<seq> job <id> <event> ...`.
    /// It connects again by itself and goes on after the last event it has seen; after 30 minutes in vain it ends with 7.
    /// A queue build is yours if one of your pull requests is in it.
    Watch {
        /// Has to be there: only what is about you
        #[arg(long, required = true)]
        mine: bool,
        /// Go on after this event instead of from now on
        #[arg(long)]
        since: Option<i64>,
    },
    Events {
        #[arg(long, default_value_t = 0)]
        since: i64,
        #[arg(long)]
        follow: bool,
        #[arg(long, default_value_t = 100)]
        limit: u32,
        /// Show events across all accessible repos (ignore git remote auto-detection)
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum AuthCmd {
    Status,
    Login {
        #[arg(long)]
        url: String,
        #[arg(long)]
        token: String,
    },
}

#[derive(Subcommand)]
enum PrincipalCmd {
    Create {
        name: String,
        #[arg(long, default_value = "agent")]
        kind: String,
        #[arg(long)]
        admin: bool,
        /// Its public SSH key, a file
        #[arg(long)]
        key: Option<PathBuf>,
        /// Its role in the repository of -R: read, ci_worker, write, land, admin
        #[arg(long)]
        role: Option<String>,
    },
    AddKey {
        name: String,
        #[arg(long)]
        title: String,
        #[arg(long)]
        file: PathBuf,
    },
    /// Make one SSH key void; the others stay (admin).
    RemoveKey {
        name: String,
        /// Its title or fingerprint
        key: String,
    },
    MintToken {
        name: String,
        #[arg(long)]
        token_name: String,
        #[arg(long, value_delimiter = ',')]
        scopes: Vec<String>,
        #[arg(long)]
        expires_in_secs: Option<u64>,
        /// Kinds of jobs it may claim: trial, pr_check, queue_stage [default: trial,pr_check]
        #[arg(long, value_delimiter = ',')]
        kinds: Option<Vec<String>>,
    },
    /// Make all tokens and SSH keys of a principal void at once (admin).
    Disable { name: String },
    /// Make them valid again (admin).
    Enable { name: String },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// All tokens, never the secret itself (admin).
    List,
    /// Withdraw a token by its id or name (admin).
    Revoke {
        // Not named "token": that is the global option.
        #[arg(value_name = "ID or NAME")]
        which: String,
    },
}

#[derive(Subcommand)]
enum RepoCmd {
    Create {
        slug: String,
        #[arg(long)]
        default_branch: Option<String>,
    },
    View,
    AddMember {
        principal: String,
        #[arg(long)]
        role: String,
    },
    /// Take its role in the repository away (admin of the repository).
    RemoveMember { principal: String },
}

#[derive(Subcommand)]
enum PrCmd {
    Create {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long)]
        head: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long, default_value = "squash")]
        strategy: String,
        #[arg(long)]
        depends_on: Option<i64>,
    },
    List {
        #[arg(long)]
        state: Option<String>,
    },
    View {
        number: i64,
    },
    /// Change title, text or the PR it stands on, by its author or an admin; what is not named stays as it is
    #[command(group(clap::ArgGroup::new("change").required(true).multiple(true).args(["title", "body", "depends_on"])))]
    Edit {
        number: i64,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        /// The PR it stands on from now on, or `none`; approvals stay if its own change stays the same
        #[arg(long, value_name = "PR|none", value_parser = parse_on)]
        depends_on: Option<On>,
    },
    Close {
        number: i64,
    },
    Reopen {
        number: i64,
    },
    Approve {
        number: i64,
        #[arg(long)]
        expected_head: Option<String>,
    },
    Approvals {
        number: i64,
    },
    ResolutionDiff {
        number: i64,
    },
    /// Fetch `refs/pull/<number>/restacked` and update current local branch.
    Sync {
        number: i64,
        #[arg(long, default_value = "origin")]
        remote: String,
    },
    /// Put a PR in the merge queue
    ///
    /// Refused (exit code 5) if it closes an issue that somebody else has claimed.
    Enqueue {
        number: i64,
        #[arg(long, default_value_t = 10)]
        priority: i32,
        /// Also if somebody else has claimed an issue that it closes (admin)
        #[arg(long)]
        despite_claim: bool,
    },
    Dequeue {
        number: i64,
    },
    /// Wait until a PR is merged, or somebody has to do something about it
    ///
    /// Prints one line and ends with 0 when it is merged, with 1 when it was evicted from the queue, is in conflict, was
    /// closed, or needs a reviewer, its author or an admin. A PR that was never put in the queue is waited for too.
    /// It looks when an event of the PR comes, and by itself every 30 s: no event tells that somebody is needed.
    /// A long queue and a restart of the server do not end it. It gives up after 30 minutes without the event stream, with
    /// 7, and after 30 minutes in which it waits for a build of the queue and no builder for that is there, with 8.
    Wait {
        number: i64,
    },
}

#[derive(Subcommand)]
enum QueueCmd {
    Status {
        #[arg(long)]
        branch: Option<String>,
    },
    /// Start no more builds of groups; what is under test goes on and may still land (admin)
    Pause,
    /// Go on after `sg queue pause` (admin)
    Resume,
}

#[derive(Subcommand)]
enum FlakyCmd {
    Add {
        test_name: String,
        #[arg(long = "path")]
        associated_paths: Vec<String>,
        #[arg(long, default_value_t = 604800)]
        expires_in_secs: u64,
    },
    List,
}

#[derive(Subcommand)]
enum IssueCmd {
    Create {
        #[arg(long)]
        title: String,
        #[arg(long, default_value = "")]
        body: String,
        #[arg(long = "label")]
        labels: Vec<String>,
        #[arg(long = "blocked-by")]
        blocked_by: Vec<i64>,
    },
    List {
        #[arg(long)]
        state: Option<String>,
        #[arg(long)]
        label: Option<String>,
        #[arg(long)]
        unclaimed: bool,
    },
    View {
        number: i64,
    },
    /// Change an issue; what is not named stays as it is
    #[command(group(clap::ArgGroup::new("change").required(true).multiple(true).args(["title", "body", "labels", "blocked_by", "reopen"])))]
    Edit {
        number: i64,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        body: Option<String>,
        /// All the labels it has from now on; alone, without a value: none
        #[arg(long = "label", num_args = 0..=1)]
        labels: Option<Vec<String>>,
        /// All the issues it waits for from now on; alone, without a value: none
        #[arg(long = "blocked-by", num_args = 0..=1)]
        blocked_by: Option<Vec<i64>>,
        #[arg(long)]
        reopen: bool,
    },
    Close {
        number: i64,
    },
    Claim {
        number: i64,
        #[arg(long, default_value_t = 1800)]
        ttl_secs: u64,
    },
    Release {
        number: i64,
    },
    Comment {
        number: i64,
        #[arg(long)]
        body: String,
    },
}

#[derive(Subcommand)]
enum TrialCmd {
    Create {
        #[arg(long)]
        commit: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long, default_value = "quick")]
        profile: String,
        #[arg(long, default_value_t = 10)]
        priority: i32,
        #[arg(long = "expect-fail")]
        expect_fail: Vec<String>,
        #[arg(long)]
        variants_file: Option<PathBuf>,
        #[arg(long)]
        supersede_key: Option<String>,
    },
}

#[derive(Subcommand)]
enum JobCmd {
    List {
        #[arg(long)]
        kind: Option<String>,
        #[arg(long)]
        state: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Only the builds of this commit, named by at least 8 of its characters
        #[arg(long, value_parser = commit_start)]
        commit: Option<String>,
    },
    View {
        id: i64,
    },
    /// What a build has printed, as the runner sent it
    Log {
        #[arg(required_unless_present = "commit", conflicts_with = "commit")]
        id: Option<i64>,
        /// Of the newest build of this commit, named by at least 8 of its characters
        #[arg(long, value_parser = commit_start)]
        commit: Option<String>,
    },
    Cancel {
        id: i64,
    },
    /// Wait until a job has ended: 0 if it passed, 1 if not
    ///
    /// A restart of the server does not end it. It gives up after 30 minutes without the server, with 7, and after 30
    /// minutes in which the job is queued and no builder for it is there, with 8.
    Wait {
        id: i64,
        #[arg(long, default_value_t = 2)]
        poll_secs: u64,
    },
}

/// The start of a commit, long enough to name one.
fn commit_start(text: &str) -> Result<String, String> {
    let right = (8..=64).contains(&text.len()) && text.bytes().all(|b| b.is_ascii_hexdigit());
    right.then(|| text.to_ascii_lowercase()).ok_or_else(|| "a commit is named by at least 8 of its characters".into())
}

/// A log as a terminal may be given it: the sequences which colour or name are taken out, and the `\r` of a `\r\n`
/// line end; any other control character is shown as one which cannot be.
fn printable(log: &str) -> String {
    let mut out = String::with_capacity(log.len());
    let mut rest = log;
    while let Some(c) = rest.chars().next() {
        let after = &rest[c.len_utf8()..];
        if c == '\u{1b}' {
            if let Some(next) = after_sequence(after) {
                rest = next;
                continue;
            }
        }
        if !(c == '\r' && after.starts_with('\n')) {
            out.push(if c.is_control() && c != '\n' && c != '\t' { '\u{fffd}' } else { c });
        }
        rest = after;
    }
    out
}

/// What follows the sequence which an escape character began, if the text after it makes a whole one.
fn after_sequence(text: &str) -> Option<&str> {
    if let Some(body) = text.strip_prefix('[') {
        let end = body.trim_start_matches(|c| matches!(c, '0'..='?')).trim_start_matches(|c| matches!(c, ' '..='/'));
        return end.strip_prefix(|c| matches!(c, '@'..='~'));
    }
    // A title or a link ends on its own line, or it is not one: nothing after an unended one is hidden.
    let body = text.strip_prefix(']')?;
    let end = body.find(['\u{7}', '\u{1b}', '\n'])?;
    body[end..].strip_prefix('\u{7}').or_else(|| body[end..].strip_prefix("\u{1b}\\"))
}

/// The builds of a repository, newest first, of one commit if it is named. With them, what of the answer is not to be
/// relied on.
async fn jobs_of(client: &Client, (org, name): (&str, &str), mut query: Vec<(&str, String)>, commit: Option<&str>) -> Result<(Vec<Job>, Option<String>), CliErr> {
    if let Some(c) = commit {
        query.push(("commit", c.to_string()));
    }
    let pairs: Vec<(&str, &str)> = query.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let path = with_query(&format!("/api/v1/repos/{org}/{name}/jobs"), &pairs);
    let mut jobs: Vec<Job> = client.send(Method::GET, &path, None::<&()>).await?;
    // A server which does not know the question gives all: none of another commit is ever shown for this one.
    let older = commit.is_some_and(|c| jobs.iter().any(|job| !job.head_oid.starts_with(c))).then(|| {
        format!("among the newest {} builds: the server is older than this sg and does not look for a commit", jobs.len())
    });
    jobs.retain(|job| commit.is_none_or(|c| job.head_oid.starts_with(c)));
    Ok((jobs, older))
}

fn with_query(path: &str, pairs: &[(&str, &str)]) -> String {
    if pairs.is_empty() {
        return path.to_string();
    }
    let mut url = reqwest::Url::parse(&format!("http://x{path}")).expect("valid API path");
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in pairs {
            q.append_pair(k, v);
        }
    }
    match url.query() {
        Some(q) => format!("{path}?{q}"),
        None => path.to_string(),
    }
}

/// The words of a build, or of anybody, in one line and without control characters.
fn one_line(text: &str) -> String {
    text.split(char::is_control).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
}

/// What somebody has written, each line moved in, so that none of it looks like a line of `sg` itself.
fn moved_in(text: &str) -> String {
    let line = |line: &str| format!("\n  {}", line.replace(|c: char| c.is_control() && c != '\t', ""));
    text.lines().map(line).collect()
}

/// Milliseconds since 1970 as `2026-01-31 18:05 UTC`.
fn utc(ms: i64) -> String {
    let (days, minutes) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000) / 60_000);
    // Counted in years which begin in March, so that the day of a leap year is the last one.
    let day = days + 719_468;
    let of_era = day.rem_euclid(146_097);
    let year = (of_era - of_era / 1460 + of_era / 36_524 - of_era / 146_096) / 365;
    let of_year = of_era - (365 * year + year / 4 - year / 100);
    let month = (5 * of_year + 2) / 153;
    let (date, month) = (of_year - (153 * month + 2) / 5 + 1, if month < 10 { month + 3 } else { month - 9 });
    let year = year + day.div_euclid(146_097) * 400 + i64::from(month <= 2);
    format!("{year}-{month:02}-{date:02} {:02}:{:02} UTC", minutes / 60, minutes % 60)
}

/// An issue as `issue view` gives it.
#[derive(Serialize)]
struct IssueWithComments {
    #[serde(flatten)]
    issue: Issue,
    comments: Vec<IssueComment>,
}

/// Of a job without a green verdict: the first error, and where the output of the build is.
fn why(job: &Job) -> String {
    match job.result.as_ref().and_then(|r| r.first_error.as_ref()) {
        Some(error) => format!("\n  {}\n  output: sg -R {} job log {}", one_line(error), job.repo, job.id),
        None => String::new(),
    }
}

/// Why nobody takes a job, and what an admin does about it, if the server knows that nobody is there.
fn nobody(job: &Job) -> Option<String> {
    job.no_builder.then(|| no_builder(&format!("job #{}", job.id), job.kind, &job.repo, job.builders_paused))
}

fn no_builder(who: &str, kind: JobKind, repo: &str, paused: bool) -> String {
    let (what, queue) = match kind {
        JobKind::QueueStage => ("the merge queue", " --for queue"),
        _ => ("trials", ""),
    };
    if paused {
        return format!("{who} waits: no builder for {what} takes work: a paused one is there for it. An admin sees them with sg server list, and lets one work again with sg server resume [<user>@]<host>");
    }
    let add = format!("sg server add [<user>@]<host> --places 1{queue} -R {repo} [-- <command>...]");
    format!("{who} waits: no builder for {what} has asked for work for 10 minutes. An admin sees them with sg server list, or adds one: {add}")
}

/// The last lines of what a build has printed.
fn log_end(log: &str) -> String {
    let lines: Vec<&str> = log.lines().collect();
    let line = |line: &&str| format!("\n  | {}", one_line(line).chars().take(200).collect::<String>());
    lines[lines.len().saturating_sub(20)..].iter().map(line).collect()
}

#[derive(Subcommand)]
enum RunnerCmd {
    /// Make a login, a key and a token for a new runner of the repository of -R, in a new folder with the runner (admin)
    Add {
        name: String,
        folder: PathBuf,
        /// queue: builds of the merge queue only. trials: trials and checks of pull requests only. Whoever runs unlanded
        /// code must not hold a token whose word lets a change land.
        #[arg(long = "for", value_name = "queue|trials")]
        purpose: Option<String>,
        /// Where the runner fetches from; without it ssh://git@HOST:2222, with the host of the server's URL
        #[arg(long)]
        git: Option<String>,
        /// The runner reaches the server, and git too, at the server's SSH port and nowhere else. Port 2222 if none is said
        #[arg(long, value_name = "HOST:PORT", conflicts_with = "git")]
        ssh: Option<String>,
    },
    /// Claim build jobs, run COMMAND on each commit, report the verdicts (Linux)
    ///
    /// COMMAND runs in a new working copy of the commit. Its end is the verdict:
    ///   0      green
    ///   75     the machine is at fault, not the commit: another try, 3 at most (the setting default_max_attempts)
    ///   other  red, and so is a build that passes the time limit
    /// Its environment is PATH, HOME, LANG, SERVEGIT_JOB, SERVEGIT_KIND, SERVEGIT_PROFILE, SERVEGIT_BASE, SERVEGIT_COMMIT,
    /// SERVEGIT_FAILED_TESTS and with --cache SERVEGIT_CACHE, nothing else. With --build-user HOME is an empty folder, new
    /// for each build, and TMPDIR the same. For jobs with an expected failure it writes the failed tests, one name
    /// per line, into the file $SERVEGIT_FAILED_TESTS, which is there already and cannot be replaced.
    ///
    /// A build is code that nobody may have read, and the token of the runner can report any verdict. So either
    /// --build-user or --command-isolates has to be said. Git goes over ssh with the key of the runner and no other;
    /// $GIT_SSH_COMMAND may say more about how.
    ///
    /// SIGTERM ends the present build without a verdict, and its job goes back into the row. SIGUSR1, and the moment
    /// --until, let the present job end with its verdict and take no new one. All three end the runner with exit code 0.
    ///
    /// A runner builds one job at a time; start as many as the machine can bear, each with a --work of its own.
    /// No process of a build outlives it, even when the runner is killed: a build that starts something elsewhere
    /// (a container, say) has to end it on SIGTERM, for which it gets 10 seconds.
    #[command(verbatim_doc_comment, args_override_self = true)]
    Start {
        /// The folder of `sg runner add`: runner.toml, key and token. An option given here wins over what is in it
        folder: PathBuf,
        /// The server's URL
        #[arg(long)]
        server: Option<String>,
        /// Where to fetch from, like ssh://git@127.0.0.1:2222
        #[arg(long)]
        git: Option<String>,
        #[arg(long)]
        token_file: Option<PathBuf>,
        #[arg(long)]
        ssh_key: Option<PathBuf>,
        /// The runner's own folder for repositories, working copy and log; without it FOLDER/work
        #[arg(long)]
        work: Option<PathBuf>,
        /// The runner is started by root; COMMAND, and git in the working copy, run as this user, who can neither read
        /// the token or the SSH key nor touch the runner. It does not start if the user can, or may use a container
        /// engine, for that is to be root. The user is there for builds only: EVERY process of it is killed before and
        /// after each build. Two runners on one machine need two of them.
        #[arg(long, value_name = "USER", verbatim_doc_comment)]
        build_user: Option<String>,
        /// Your word that COMMAND itself keeps the build away; nothing is checked. If it does not, or if the build
        /// itself may use a container engine, a build can read the credentials of this machine: the token of this runner
        /// must then never carry the kind queue_stage.
        #[arg(long, verbatim_doc_comment)]
        command_isolates: bool,
        #[arg(long)]
        name: Option<String>,
        /// Seconds after which a build is red
        #[arg(long, default_value_t = 3600)]
        time_limit: u64,
        /// Seconds after which a runner that the server does not let in (401) asks again
        #[arg(long, value_name = "SECONDS", default_value_t = 60, value_parser = clap::value_parser!(u64).range(1..))]
        ask_again: u64,
        /// A folder that stays from build to build; COMMAND finds it as $SERVEGIT_CACHE. Without this option there is none.
        /// Whoever writes into it decides about every later build. It is made for the build user if it is not there
        #[arg(long, value_name = "FOLDER")]
        cache: Option<PathBuf>,
        /// Take no new job after this moment: 2030-01-31T18:00, local time unless it says another
        #[arg(long)]
        until: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Make this machine a builder, under systemd: users, units, and as many runners as --places says (Linux, root)
    ///
    /// Type the same line again to repair or update it, or with another number of places. If something has to change, the
    /// running builds end first, with their verdict; if nothing has, nothing happens.
    #[command(verbatim_doc_comment)]
    Install {
        /// The folder of `sg runner add`, which is moved to /etc/servegit-runner; without it that one is used
        folder: Option<PathBuf>,
        /// How many builds at the same moment
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=90))]
        places: u16,
        /// Percent of the machine's memory for all places together; each gets an equal share at most
        #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u16).range(1..=100))]
        memory: u16,
        /// What builds a commit, see `sg runner start --help`
        #[arg(last = true, default_values = ["sh", "ci/build.sh"])]
        command: Vec<String>,
    },
    /// Take away what `install` has made, when the running builds have ended (Linux, root)
    Remove {
        /// Do not wait: running builds are stopped, and their jobs go back into the row
        #[arg(long)]
        now: bool,
    },
    /// For `sg server add`, on the new machine: does it reach the server and git at these addresses?
    #[command(hide = true)]
    Reach { server: String, git: String },
    /// For the runner itself: run one program of a build and end whatever it started
    #[command(hide = true)]
    Keep {
        limit: u64,
        log: PathBuf,
        #[arg(long)]
        build_user: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
}

#[derive(Subcommand)]
enum ServerCmd {
    /// Make a machine a builder for the repository of -R, over ssh with your own login there (admin)
    ///
    /// It needs Linux, systemd, git, and root or sudo for you. Its login at the server gets the name of the machine.
    /// Type the same line again to repair or update it, or with another number of places; running builds end first.
    #[command(verbatim_doc_comment)]
    Add {
        #[arg(value_name = "[USER@]HOST")]
        host: String,
        /// How many builds at the same moment
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=90))]
        places: u16,
        /// Percent of the machine's memory for all places together; each gets an equal share at most
        #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u16).range(1..=100))]
        memory: u16,
        /// trials: trials and checks of pull requests. queue: builds of the merge queue, for a machine that has never
        /// run unlanded code. A builder keeps what it was made for: to change it, retire it first
        #[arg(long = "for", value_name = "trials|queue", default_value = "trials")]
        purpose: String,
        /// Where the builder fetches from; without it ssh://git@HOST:2222, with the host of the server's URL
        #[arg(long)]
        git: Option<String>,
        /// It reaches the server, and git too, at the server's SSH port and nowhere else. For a server that other machines
        /// see only there: all of it is encrypted, and the server is known by its key. Port 2222 if none is said
        #[arg(long, value_name = "HOST:PORT", conflicts_with = "git")]
        ssh: Option<String>,
        /// The sg for that machine, if this one does not run there
        #[arg(long, value_name = "FILE")]
        program: Option<PathBuf>,
        /// What builds a commit, see `sg runner start --help`
        #[arg(last = true, default_values = ["sh", "ci/build.sh"])]
        command: Vec<String>,
    },
    /// Let its running builds end, take the runner away there and its login here (admin)
    Retire {
        #[arg(value_name = "[USER@]HOST")]
        host: String,
        /// Do not wait: running builds are stopped, and their jobs go to another builder. Also for a machine that is gone
        #[arg(long)]
        now: bool,
    },
    /// No new build for this machine: the running ones end with their verdict (admin)
    ///
    /// The server keeps it, so it holds over a restart of the machine, and for one that does not answer. No ssh.
    #[command(verbatim_doc_comment)]
    Pause {
        #[arg(value_name = "[USER@]HOST")]
        host: String,
    },
    /// Let a paused builder take builds again (admin)
    Resume {
        #[arg(value_name = "[USER@]HOST")]
        host: String,
    },
    /// All builders: what they may take, what they build in the repository of -R, when they were last heard (admin)
    List,
}

#[derive(Subcommand)]
enum WorkerCmd {
    Claim {
        #[arg(long)]
        worker_id: String,
        #[arg(long, value_delimiter = ',')]
        kinds: Option<Vec<String>>,
        #[arg(long, value_delimiter = ',')]
        profiles: Option<Vec<String>>,
    },
    Heartbeat {
        job_id: i64,
        #[arg(long)]
        worker_id: String,
        #[arg(long)]
        lease_token: String,
    },
    Report {
        job_id: i64,
        #[arg(long)]
        worker_id: String,
        #[arg(long)]
        lease_token: String,
        #[arg(long)]
        file: PathBuf,
    },
}

fn parse_kinds(kinds: Vec<String>) -> Result<Vec<JobKind>, CliErr> {
    let parse = |k: &String| JobKind::parse(k).ok_or_else(|| CliErr::usage(format!("invalid kind '{k}'")));
    kinds.iter().map(parse).collect()
}

#[derive(Clone, Copy)]
struct On(Option<i64>);

fn parse_on(value: &str) -> Result<On, String> {
    match value {
        "none" => Ok(On(None)),
        n => n.parse().map(|n| On(Some(n))).map_err(|_| "a PR number or `none`".into()),
    }
}

fn parse_role(role: &str) -> Result<RepoRole, CliErr> {
    RepoRole::parse(role).ok_or_else(|| CliErr::usage("role must be read|ci_worker|write|land|admin"))
}

fn read_key(file: &std::path::Path) -> Result<String, CliErr> {
    std::fs::read_to_string(file).map_err(|e| CliErr::usage(format!("failed reading key file {}: {e}", file.display())))
}

fn ago(ms: i64) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    format!("{} min ago", (now.as_millis() as i64 - ms).max(0) / 60_000)
}

struct Client {
    http: reqwest::Client,
    /// The server as the user has named it: what others are told.
    address: String,
    /// Where the requests go: the same, or `way::BASE_URL` when talking over `way`.
    base_url: String,
    /// Kept alive while talking to the server over its SSH port.
    way: Option<std::sync::Arc<way::WaySocket>>,
    token: String,
    idem_key: Option<String>,
}

/// Of `sg backup --unless`: the fingerprint is still the same.
const EXIT_UNCHANGED: i32 = 9;

enum Saved {
    Archive { bytes: u64, fingerprint: Option<String> },
    Unchanged { fingerprint: String, tips: String },
}

/// `org/name=commit ...` with the commits cut short.
fn tips_line(tips: &str) -> String {
    let short = |tip: &str| tip.split_once('=').map_or(tip.to_string(), |(repo, commit)| format!("{repo}={}", short_oid(commit)));
    match tips {
        "" => "no repository".to_string(),
        _ => tips.split(' ').map(short).collect::<Vec<_>>().join(" "),
    }
}

struct CliErr {
    exit_code: i32,
    message: String,
    envelope: Option<ApiErrorEnvelope>,
    /// No answer, or one which a later try may change: the server restarts, or a proxy does not reach it.
    passing: bool,
}

impl CliErr {
    fn usage(msg: impl Into<String>) -> Self {
        Self {
            exit_code: 2,
            message: msg.into(),
            envelope: None,
            passing: false,
        }
    }

    fn no_answer(msg: impl Into<String>) -> Self {
        Self { passing: true, ..Self::generic(msg) }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self { exit_code: 4, ..Self::generic(msg) }
    }

    fn generic(msg: impl Into<String>) -> Self {
        Self {
            exit_code: 1,
            message: msg.into(),
            envelope: None,
            passing: false,
        }
    }
}

impl Client {
    /// For the next request of a command that sends several: an idempotency key belongs to one request.
    fn step(&self, what: &str) -> Client {
        Client {
            http: self.http.clone(),
            address: self.address.clone(),
            base_url: self.base_url.clone(),
            way: self.way.clone(),
            token: self.token.clone(),
            idem_key: self.idem_key.as_ref().map(|k| format!("{k}:{what}")),
        }
    }

    async fn add_key(&self, principal: &str, title: String, public_key: String) -> Result<SshKey, CliErr> {
        let path = format!("/api/v1/principals/{principal}/ssh-keys");
        self.send(Method::POST, &path, Some(&AddSshKeyRequest { title, public_key })).await
    }

    async fn set_role(&self, (org, repo): &(String, String), principal: &str, role: RepoRole) -> Result<(), CliErr> {
        let path = format!("/api/v1/repos/{org}/{repo}/members/{principal}");
        self.send_empty(Method::PUT, &path, Some(&SetMemberRequest { role })).await
    }

    async fn text(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<String, CliErr> {
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let mut req = self
            .http
            .request(method, &url)
            .bearer_auth(&self.token);
        if let Some(ref k) = self.idem_key {
            req = req.header("Idempotency-Key", k);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CliErr::no_answer(format!("request failed: {e}")))?;
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| CliErr::no_answer(format!("failed reading response: {e}")))?;

        if !status.is_success() {
            return Err(parse_error_response(status, &text));
        }

        Ok(text)
    }

    /// An answer whose body is still to come.
    async fn answer(&self, path: &str) -> Result<reqwest::Response, CliErr> {
        let url = format!("{}{path}", self.base_url.trim_end_matches('/'));
        let sent = self.http.get(&url).bearer_auth(&self.token).send().await;
        let resp = sent.map_err(|e| CliErr::no_answer(format!("request failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(parse_error_response(status, &resp.text().await.unwrap_or_default()));
        }
        Ok(resp)
    }

    async fn send<T: serde::de::DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<T, CliErr> {
        serde_json::from_str(&self.text(method, path, body).await?)
            .map_err(|e| CliErr::generic(format!("failed parsing JSON response: {e}")))
    }

    /// The answer's body as a file only its owner can read. It gets its name when it is whole.
    /// With `unless`, a server whose fingerprint is still that one sends none.
    async fn save(&self, path: &str, output: &std::path::Path, unless: Option<&str>) -> Result<Saved, CliErr> {
        let failed = |e: &dyn std::fmt::Display| CliErr::generic(format!("{}: {e}", output.display()));
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let mut request = self.http.post(&url).bearer_auth(&self.token);
        if let Some(fingerprint) = unless {
            request = request.header(reqwest::header::IF_NONE_MATCH, format!("\"{fingerprint}\""));
        }
        let resp = request
            .send()
            .await
            .map_err(|e| CliErr::generic(format!("request failed: {e}")))?;
        let header = |name: &str| resp.headers().get(name).and_then(|v| v.to_str().ok()).map(str::to_string);
        let fingerprint = header("etag").map(|it| it.trim_matches('"').to_string());
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(Saved::Unchanged { fingerprint: fingerprint.unwrap_or_default(), tips: header("servegit-tips").unwrap_or_default() });
        }
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(parse_error_response(status, &resp.text().await.unwrap_or_default()));
        }
        let mut part = output.as_os_str().to_owned();
        part.push(".part");
        let _ = std::fs::remove_file(&part);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&part)
            .map_err(|e| failed(&e))?;
        let mut bytes = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| failed(&e))?;
            file.write_all(&chunk).map_err(|e| failed(&e))?;
            bytes += chunk.len() as u64;
        }
        file.sync_all().map_err(|e| failed(&e))?;
        std::fs::rename(&part, output).map_err(|e| failed(&e))?;
        Ok(Saved::Archive { bytes, fingerprint })
    }

    async fn send_empty(
        &self,
        method: Method,
        path: &str,
        body: Option<&impl Serialize>,
    ) -> Result<(), CliErr> {
        let url = format!("{}{}", self.base_url.trim_end_matches('/'), path);
        let mut req = self.http.request(method, &url).bearer_auth(&self.token);
        if let Some(ref k) = self.idem_key {
            req = req.header("Idempotency-Key", k);
        }
        if let Some(b) = body {
            req = req.json(b);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| CliErr::generic(format!("request failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            if let Ok(env) = serde_json::from_str::<ApiErrorEnvelope>(&text) {
                return Err(CliErr {
                    exit_code: env.error.code.cli_exit_code(),
                    message: env.error.message.clone(),
                    envelope: Some(env),
                    passing: false,
                });
            }
            return Err(CliErr::generic(format!("HTTP {}: {}", status.as_u16(), text)));
        }
        Ok(())
    }
}

fn config_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join(".config/servegit/config.toml"))
}

fn load_config() -> CliConfig {
    let Some(path) = config_path() else {
        return CliConfig::default();
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return CliConfig::default();
    };
    toml::from_str(&text).unwrap_or_default()
}

fn save_config(cfg: &CliConfig) -> Result<(), CliErr> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let path = config_path().ok_or_else(|| CliErr::generic("HOME not set"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| CliErr::generic(e.to_string()))?;
        let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
    }
    let text = toml::to_string_pretty(cfg).map_err(|e| CliErr::generic(e.to_string()))?;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
        .map_err(|e| CliErr::generic(e.to_string()))?;
    f.write_all(text.as_bytes())
        .map_err(|e| CliErr::generic(e.to_string()))?;
    Ok(())
}

fn short_oid(oid: &str) -> &str {
    oid.get(..8).unwrap_or(oid)
}

fn parse_error_response(status: reqwest::StatusCode, text: &str) -> CliErr {
    if let Ok(env) = serde_json::from_str::<ApiErrorEnvelope>(text) {
        return CliErr {
            exit_code: env.error.code.cli_exit_code(),
            message: env.error.message.clone(),
            passing: matches!(env.error.code, ErrorCode::Internal | ErrorCode::RequestTimeout),
            envelope: Some(env),
        };
    }
    // Not in servegit's form: from a proxy, from another server, or from one that is stopping.
    let text = one_line(text).chars().take(200).collect::<String>();
    let passing = status.is_server_error() || matches!(status.as_u16(), 408 | 429);
    CliErr { passing, ..CliErr::generic(format!("HTTP {}: {text}", status.as_u16())) }
}

fn detect_git_repo() -> Option<(String, String)> {
    let out = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8_lossy(&out.stdout).trim().to_string();
    parse_remote_url(&url)
}

fn parse_remote_url(url: &str) -> Option<(String, String)> {
    // Handles ssh://git@host:2222/org/repo.git, https://host/org/repo.git, git@host:org/repo.git
    let tail = if let Some(rest) = url.strip_prefix("ssh://").or_else(|| url.strip_prefix("http://")).or_else(|| url.strip_prefix("https://")) {
        let (_, path) = rest.split_once('/')?;
        path
    } else if let Some((_, path)) = url.split_once(':') {
        path
    } else {
        url
    };
    parse_repo_slug(tail.trim_start_matches('/')).ok()
}

fn detect_git_branch() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let b = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if b.is_empty() || b == "HEAD" {
        None
    } else {
        Some(b)
    }
}

fn resolve_repo(flag: Option<&str>) -> Result<(String, String), CliErr> {
    if let Some(s) = flag {
        return parse_repo_slug(s).map_err(CliErr::usage);
    }
    detect_git_repo()
        .ok_or_else(|| CliErr::usage("could not detect <org>/<repo>; pass --repo <org>/<repo>"))
}

/// Prints a line; false if nobody reads any more, which is no fault.
fn say(line: std::fmt::Arguments) -> bool {
    match writeln!(std::io::stdout(), "{line}") {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => false,
        Err(e) => {
            eprintln!("error: standard output: {e}");
            std::process::exit(1)
        }
        Ok(()) => true,
    }
}

fn print_output<T: Serialize>(json_mode: bool, val: &T, human: impl FnOnce() -> String) {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(val).unwrap());
    } else {
        println!("{}", human());
    }
}

fn main() {
    let cli = Cli::parse();
    let json_mode = cli.json;

    let done = match cli.command {
        Commands::Runner { cmd } if !matches!(cmd, RunnerCmd::Add { .. }) => runner::run(cmd, cli.repo),
        _ => tokio::runtime::Runtime::new().expect("threads for the client").block_on(run(cli)),
    };
    if let Err(err) = done {
        if json_mode {
            if let Some(env) = err.envelope {
                eprintln!("{}", serde_json::to_string(&env).unwrap());
            } else {
                eprintln!(
                    "{}",
                    serde_json::json!({ "error": { "code": "cli_error", "message": err.message } })
                );
            }
        } else {
            eprintln!("error: {}", err.message);
        }
        std::process::exit(err.exit_code);
    }
}

async fn run(cli: Cli) -> Result<(), CliErr> {
    let cfg = load_config();

    if let Commands::Auth {
        cmd: AuthCmd::Login { url, token },
    } = cli.command
    {
        let mut new_cfg = cfg;
        new_cfg.url = Some(url.clone());
        new_cfg.token = Some(token);
        save_config(&new_cfg)?;
        print_output(
            cli.json,
            &serde_json::json!({ "saved": true, "url": url }),
            || format!("Logged in to {url}"),
        );
        return Ok(());
    }

    if let Commands::Backup { check: Some(folder), max_age_hours, .. } = &cli.command {
        let kept = copies::check(folder, *max_age_hours)?;
        print_output(cli.json, &kept, || kept.text());
        return Ok(());
    }

    let address = cli
        .url
        .or(cfg.url)
        .ok_or_else(|| CliErr::usage("missing server URL (pass --url, SERVEGIT_URL, or `sg auth login`)"))?;
    let token = cli
        .token
        .or(cfg.token)
        .ok_or_else(|| CliErr::usage("missing token (pass --token, SERVEGIT_TOKEN, or `sg auth login`)"))?;

    let (base_url, way_sock) = if way::is_ssh(&address) {
        (way::BASE_URL.to_string(), Some(way::open(&address, way::Keys::Own, true)?))
    } else {
        (address.clone(), None)
    };
    let mut http = reqwest::Client::builder().connect_timeout(std::time::Duration::from_secs(10));
    if let Some(ref w) = way_sock {
        http = http.unix_socket(w.path().to_path_buf()).no_proxy();
    }
    let client = Client {
        http: http.build().map_err(|e| CliErr::generic(e.to_string()))?,
        address,
        base_url,
        way: way_sock,
        token,
        idem_key: cli.idempotency_key,
    };

    match cli.command {
        Commands::Auth { cmd: AuthCmd::Status } => {
            let me: WhoAmI = client.send(Method::GET, "/api/v1/principals/me", None::<&()>).await?;
            print_output(cli.json, &me, || {
                format!(
                    "{} ({:?}, admin={}) scopes={:?}",
                    me.principal.name, me.principal.kind, me.principal.is_admin, me.scopes
                )
            });
        }
        Commands::Auth { cmd: AuthCmd::Login { .. } } => unreachable!(),

        Commands::Backup { keep_in: Some(folder), at_least_every, last, days, verify, .. } => {
            let how = copies::Keep { folder, at_least_every, last: last as usize, days: days.into(), verify };
            let kept = copies::keep(&client, how).await?;
            print_output(cli.json, &kept, || kept.text());
        }
        Commands::Backup { output, unless, .. } => {
            let output = output.ok_or_else(|| CliErr::usage("--output or --keep-in"))?;
            match client.save("/api/v1/backup", &output, unless.as_deref()).await? {
                Saved::Unchanged { fingerprint, tips } => {
                    let unchanged = serde_json::json!({ "unchanged": true, "fingerprint": fingerprint, "tips": tips });
                    print_output(cli.json, &unchanged, || format!("nothing has landed, no archive made: {}", tips_line(&tips)));
                    std::process::exit(EXIT_UNCHANGED);
                }
                Saved::Archive { bytes, fingerprint } => {
                    let made = serde_json::json!({ "output": output, "bytes": bytes, "fingerprint": fingerprint });
                    print_output(cli.json, &made, || {
                        let line = format!("{bytes} bytes written to {}", output.display());
                        fingerprint.map_or(line.clone(), |it| format!("{line}, fingerprint {it}"))
                    });
                }
            }
        }

        Commands::Principal { cmd } => match cmd {
            PrincipalCmd::Create { name, kind, admin, key, role } => {
                let kind = PrincipalKind::parse(&kind)
                    .ok_or_else(|| CliErr::usage("kind must be user|agent|service"))?;
                // All that can be wrong here is found before the principal exists.
                let key = key.as_deref().map(read_key).transpose()?;
                let role = match role {
                    Some(role) => Some((resolve_repo(cli.repo.as_deref())?, parse_role(&role)?)),
                    None => None,
                };
                let p: Principal = client
                    .send(
                        Method::POST,
                        "/api/v1/principals",
                        Some(&CreatePrincipalRequest {
                            name,
                            kind,
                            is_admin: admin,
                        }),
                    )
                    .await?;
                let mut done = format!("Created principal '{}' (id={})", p.name, p.id);
                if let Some(key) = key {
                    let k = client.step("key").add_key(&p.name, p.name.clone(), key).await?;
                    done += &format!("\nAdded SSH key {}", k.fingerprint);
                }
                if let Some((repo, role)) = role {
                    client.step("role").set_role(&repo, &p.name, role).await?;
                    done += &format!("\nGranted {} on {}/{}", role.as_str(), repo.0, repo.1);
                }
                print_output(cli.json, &p, || done);
            }
            PrincipalCmd::AddKey { name, title, file } => {
                let k = client.add_key(&name, title, read_key(&file)?).await?;
                print_output(cli.json, &k, || {
                    format!("Added SSH key {} ({})", k.title, k.fingerprint)
                });
            }
            PrincipalCmd::RemoveKey { name, key } => {
                let path = format!("/api/v1/principals/{name}/ssh-keys/remove");
                let k: serde_json::Value = client.send(Method::POST, &path, Some(&RemoveSshKeyRequest { key })).await?;
                print_output(cli.json, &k, || format!("SSH key {} of '{name}' is void", k["fingerprint"].as_str().unwrap_or_default()));
            }
            PrincipalCmd::Disable { name } => {
                let path = format!("/api/v1/principals/{name}/disable");
                let p: serde_json::Value = client.send(Method::POST, &path, None::<&()>).await?;
                print_output(cli.json, &p, || format!("Tokens and SSH keys of '{name}' are void"));
            }
            PrincipalCmd::Enable { name } => {
                let path = format!("/api/v1/principals/{name}/enable");
                let p: serde_json::Value = client.send(Method::POST, &path, None::<&()>).await?;
                print_output(cli.json, &p, || format!("Tokens and SSH keys of '{name}' are valid again"));
            }
            PrincipalCmd::MintToken {
                name,
                token_name,
                scopes,
                expires_in_secs,
                kinds,
            } => {
                let mut parsed = Vec::new();
                for s in scopes {
                    let sc = TokenScope::parse(&s).ok_or_else(|| {
                        CliErr::usage(format!("invalid scope '{s}'"))
                    })?;
                    parsed.push(sc);
                }
                let t: CreatedToken = client
                    .send(
                        Method::POST,
                        &format!("/api/v1/principals/{name}/tokens"),
                        Some(&CreateTokenRequest {
                            name: token_name,
                            scopes: parsed,
                            expires_in_secs,
                            kinds: kinds.map(parse_kinds).transpose()?,
                        }),
                    )
                    .await?;
                print_output(cli.json, &t, || format!("Token: {}", t.token));
            }
        },

        Commands::Token { cmd: TokenCmd::List } => {
            let tokens: Vec<ApiToken> = client.send(Method::GET, "/api/v1/tokens", None::<&()>).await?;
            print_output(cli.json, &tokens, || {
                let line = |t: &ApiToken| {
                    let scopes: Vec<&str> = t.scopes.iter().map(|s| s.as_str()).collect();
                    let claims = match t.scopes.iter().any(|s| s.implies(TokenScope::CiWorker)) {
                        true => t.kinds.iter().map(|k| k.as_str()).collect::<Vec<_>>().join(","),
                        false => "-".into(),
                    };
                    format!(
                        "{}\t{}\t{}\t{}\tclaims {claims}\tlast used {}{}",
                        t.id,
                        t.principal,
                        t.name,
                        scopes.join(","),
                        t.last_used_at.map_or("never".into(), ago),
                        t.revoked_at.map_or(String::new(), |at| format!("\twithdrawn {}", ago(at)))
                            + if t.principal_disabled_at.is_some() { "\tprincipal disabled" } else { "" },
                    )
                };
                tokens.iter().map(line).collect::<Vec<_>>().join("\n")
            });
        }
        Commands::Token { cmd: TokenCmd::Revoke { which } } => {
            let req = which.parse().map_or(RevokeTokenRequest::Name(which.clone()), RevokeTokenRequest::Id);
            let t: ApiToken = client.send(Method::POST, "/api/v1/tokens/revoke", Some(&req)).await?;
            print_output(cli.json, &t, || format!("Token {} '{}' of {} is withdrawn", t.id, t.name, t.principal));
        }

        Commands::Runner { cmd: RunnerCmd::Add { name, folder, purpose, git, ssh } } => {
            let at = runner::At::new(&client, git, ssh)?;
            let repo = resolve_repo(cli.repo.as_deref());
            let made = runner::add(&client, repo, &name, &folder, purpose.as_deref(), at).await?;
            print_output(cli.json, &made, || made.text());
        }
        Commands::Runner { .. } => unreachable!("main runs these"),

        Commands::Status { check } => {
            status::run(&client, resolve_repo(cli.repo.as_deref())?, cli.json, check).await?;
        }

        Commands::Server { cmd } => {
            let repo = resolve_repo(cli.repo.as_deref());
            match cmd {
                ServerCmd::Add { host, places, memory, purpose, git, ssh, program, command } => {
                    let at = runner::At::new(&client, git, ssh)?;
                    let setup = server::Setup { places, memory, purpose, at, program, command };
                    server::add(&client, repo, &host, setup).await?
                }
                ServerCmd::Retire { host, now } => server::retire(&client, &host, now).await?,
                ServerCmd::Pause { host } => server::pause(&client, &host, true).await?,
                ServerCmd::Resume { host } => server::pause(&client, &host, false).await?,
                ServerCmd::List => {
                    let servers = server::list(&client, repo).await?;
                    print_output(cli.json, &servers, || servers.iter().map(|s| s.text()).collect::<Vec<_>>().join("\n"));
                }
            }
        }

        Commands::Repo { cmd } => match cmd {
            RepoCmd::Create {
                slug,
                default_branch,
            } => {
                let (org, name) = parse_repo_slug(&slug).map_err(CliErr::usage)?;
                let r: Repo = client
                    .send(
                        Method::POST,
                        "/api/v1/repos",
                        Some(&CreateRepoRequest {
                            org: Some(org),
                            name,
                            default_branch,
                            config: None,
                        }),
                    )
                    .await?;
                print_output(cli.json, &r, || {
                    format!("Created repository {}/{} (default={})", r.org, r.name, r.default_branch)
                });
            }
            RepoCmd::View => {
                let (org, name) = resolve_repo(cli.repo.as_deref())?;
                let r: Repo = client
                    .send(Method::GET, &format!("/api/v1/repos/{org}/{name}"), None::<&()>)
                    .await?;
                print_output(cli.json, &r, || {
                    format!(
                        "{}/{} default={} protected={:?}",
                        r.org, r.name, r.default_branch, r.protected_branches()
                    )
                });
            }
            RepoCmd::RemoveMember { principal } => {
                let (org, name) = resolve_repo(cli.repo.as_deref())?;
                let path = format!("/api/v1/repos/{org}/{name}/members/{principal}");
                client.send_empty(Method::DELETE, &path, None::<&()>).await?;
                print_output(cli.json, &serde_json::json!({"ok": true}), || format!("'{principal}' is no member of {org}/{name} any more"));
            }
            RepoCmd::AddMember { principal, role } => {
                let role = parse_role(&role)?;
                let repo = resolve_repo(cli.repo.as_deref())?;
                client.set_role(&repo, &principal, role).await?;
                let (org, name) = repo;
                print_output(
                    cli.json,
                    &serde_json::json!({ "repo": format!("{org}/{name}"), "principal": principal, "role": role }),
                    || format!("Granted {role:?} to {principal} on {org}/{name}"),
                );
            }
        },

        Commands::Pr { cmd } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            match cmd {
                PrCmd::Create {
                    title,
                    body,
                    head,
                    base,
                    strategy,
                    depends_on,
                } => {
                    let head_branch = head
                        .or_else(detect_git_branch)
                        .ok_or_else(|| CliErr::usage("pass --head <branch>"))?;
                    let merge_strategy = MergeStrategy::parse(&strategy)
                        .filter(|s| *s != MergeStrategy::Rebase)
                        .ok_or_else(|| CliErr::usage("strategy must be squash|merge"))?;
                    let pr: PullRequest = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/pulls"),
                            Some(&CreatePullRequest {
                                title,
                                body,
                                head_branch,
                                base_branch: base,
                                merge_strategy,
                                depends_on_pr: depends_on,
                                meta: None,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &pr, || {
                        format!("Created PR #{}: {} ({} -> {})", pr.number, pr.title, pr.head_branch, pr.base_branch)
                    });
                }
                PrCmd::List { state } => {
                    let mut pairs = Vec::new();
                    if let Some(ref s) = state {
                        pairs.push(("state", s.as_str()));
                    }
                    let path = with_query(&format!("/api/v1/repos/{org}/{name}/pulls"), &pairs);
                    let prs: Vec<PullRequest> = client.send(Method::GET, &path, None::<&()>).await?;
                    print_output(cli.json, &prs, || {
                        prs.iter()
                            .map(|p| format!("#{} [{:?}] {} ({} -> {})", p.number, p.state, p.title, p.head_branch, p.base_branch))
                            .collect::<Vec<_>>()
                            .join("\n")
                    });
                }
                PrCmd::Wait { number } => watch::pr_wait(&client, (org, name), number, cli.json).await?,
                PrCmd::View { number } => {
                    let pr: PullRequest = client
                        .send(
                            Method::GET,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &pr, || {
                        let fc = pr.changed_files.as_ref().map(|c| c.files.len()).unwrap_or(0);
                        format!(
                            "PR #{} [{:?}] {}\n{} ({}) -> {} | files: {}",
                            pr.number, pr.state, pr.title, pr.head_branch, short_oid(&pr.head_oid), pr.base_branch, fc
                        )
                    });
                }
                PrCmd::Edit { number, title, body, depends_on } => {
                    let depends_on_pr = depends_on.map(|on| on.0);
                    let change = UpdatePullRequest { title, body, state: None, merge_strategy: None, meta: None, depends_on_pr };
                    let path = format!("/api/v1/repos/{org}/{name}/pulls/{number}");
                    let pr: PullRequest = client.send(Method::PATCH, &path, Some(&change)).await?;
                    print_output(cli.json, &pr, || format!("Changed PR #{}: {}", pr.number, one_line(&pr.title)));
                }
                PrCmd::Close { number } => {
                    let pr: PullRequest = client
                        .send(
                            Method::PATCH,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}"),
                            Some(&UpdatePullRequest {
                                title: None,
                                body: None,
                                state: Some(PrState::Closed),
                                merge_strategy: None,
                                meta: None,
                                depends_on_pr: None,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &pr, || format!("Closed PR #{}", pr.number));
                }
                PrCmd::Reopen { number } => {
                    let pr: PullRequest = client
                        .send(
                            Method::PATCH,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}"),
                            Some(&UpdatePullRequest {
                                title: None,
                                body: None,
                                state: Some(PrState::Open),
                                merge_strategy: None,
                                meta: None,
                                depends_on_pr: None,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &pr, || format!("Reopened PR #{}", pr.number));
                }
                PrCmd::Approve {
                    number,
                    expected_head,
                } => {
                    let app: PrApproval = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}/approve"),
                            Some(&ApprovePrRequest {
                                expected_head_oid: expected_head,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &app, || {
                        format!(
                            "Approved PR #{} on {} by {}",
                            app.pr_number,
                            short_oid(&app.orig_head_oid),
                            app.approver
                        )
                    });
                }
                PrCmd::Approvals { number } => {
                    let status: ApprovalStatus = client
                        .send(
                            Method::GET,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}/approvals"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &status, || {
                        let mut text = format!(
                            "PR #{} satisfied={} approvers={:?} missing_rules={}",
                            status.pr_number,
                            status.satisfied,
                            status.valid_approvers,
                            status.missing_rules.len()
                        );
                        for a in status.approvals.iter().filter(|a| a.state.is_valid() && !a.not_counting_for.is_empty()) {
                            text.push_str(&format!(
                                "\n{}'s approval no longer counts for {}: files were edited by hand since",
                                a.approver,
                                a.not_counting_for.join(", ")
                            ));
                        }
                        text
                    });
                }
                PrCmd::ResolutionDiff { number } => {
                    let res: ResolutionDiffResponse = client
                        .send(
                            Method::GET,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}/resolution-diff"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &res, || {
                        if res.has_resolution_delta {
                            res.diff.clone()
                        } else {
                            format!("No hand-resolution delta recorded for PR #{number}")
                        }
                    });
                }
                PrCmd::Sync { number, remote } => {
                    // Safety checks (H4): verify PR is open, has a fresh restacked_oid, worktree is clean, and branch matches.
                    let pr: PullRequest = client
                        .send(
                            Method::GET,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}"),
                            None::<&()>,
                        )
                        .await?;
                    if pr.state != PrState::Open {
                        return Err(CliErr::usage(format!(
                            "PR #{number} is {:?}, cannot sync",
                            pr.state
                        )));
                    }
                    if pr.restacked_oid.is_none() {
                        return Err(CliErr::usage(format!(
                            "PR #{number} has no server-restacked commit available"
                        )));
                    }
                    let cur_branch = detect_git_branch().ok_or_else(|| {
                        CliErr::usage("HEAD is detached; switch to the PR branch before `sg pr sync`")
                    })?;
                    if cur_branch != pr.head_branch {
                        return Err(CliErr::usage(format!(
                            "current branch '{cur_branch}' does not match PR #{number} branch '{}'",
                            pr.head_branch
                        )));
                    }
                    let status_out = Command::new("git")
                        .args(["status", "--porcelain"])
                        .output()
                        .map_err(|e| CliErr::generic(format!("git status failed: {e}")))?;
                    if !status_out.stdout.is_empty() {
                        return Err(CliErr::usage(
                            "working tree has uncommitted changes; commit or stash before `sg pr sync`",
                        ));
                    }
                    let head_out = Command::new("git")
                        .args(["rev-parse", "HEAD"])
                        .output()
                        .map_err(|e| CliErr::generic(format!("git rev-parse HEAD failed: {e}")))?;
                    if !head_out.status.success() {
                        return Err(CliErr::generic("git rev-parse HEAD failed"));
                    }
                    let local_head = String::from_utf8_lossy(&head_out.stdout).trim().to_string();
                    if local_head != pr.head_oid && pr.restacked_oid.as_deref() != Some(local_head.as_str()) {
                        return Err(CliErr::usage(format!(
                            "local HEAD ({}) does not match PR #{number} head ({}); push or reset before `sg pr sync`",
                            short_oid(&local_head),
                            short_oid(&pr.head_oid)
                        )));
                    }

                    let refspec = format!("refs/pull/{number}/restacked");
                    let fetch = Command::new("git")
                        .args(["fetch", &remote, &refspec])
                        .output()
                        .map_err(|e| CliErr::generic(format!("git fetch failed: {e}")))?;
                    if !fetch.status.success() {
                        return Err(CliErr::generic(format!(
                            "git fetch {remote} {refspec} failed: {}",
                            String::from_utf8_lossy(&fetch.stderr).trim()
                        )));
                    }
                    let reset = Command::new("git")
                        .args(["reset", "--hard", "FETCH_HEAD"])
                        .output()
                        .map_err(|e| CliErr::generic(format!("git reset failed: {e}")))?;
                    if !reset.status.success() {
                        return Err(CliErr::generic(format!(
                            "git reset failed: {}",
                            String::from_utf8_lossy(&reset.stderr).trim()
                        )));
                    }
                    print_output(
                        cli.json,
                        &serde_json::json!({ "synced": true, "pr": number, "ref": refspec }),
                        || format!("Synced local branch '{}' to {refspec}", pr.head_branch),
                    );
                }
                PrCmd::Enqueue { number, priority, despite_claim } => {
                    let entry: QueueEntry = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}/enqueue"),
                            Some(&EnqueuePrRequest { priority, despite_claim }),
                        )
                        .await?;
                    print_output(cli.json, &entry, || {
                        format!(
                            "PR #{} queue state={}{}",
                            entry.pr_number,
                            entry.state.as_str(),
                            entry.waiting_reason.as_ref().map_or(String::new(), |why| format!(" waiting_reason={why}"))
                        )
                    });
                }
                PrCmd::Dequeue { number } => {
                    let entry: QueueEntry = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/pulls/{number}/dequeue"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &entry, || {
                        format!("Dequeued PR #{} (state={:?})", entry.pr_number, entry.state)
                    });
                }
            }
        }

        Commands::Queue { cmd: cmd @ (QueueCmd::Pause | QueueCmd::Resume) } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            let (word, now) = if matches!(cmd, QueueCmd::Pause) { ("pause", "is paused") } else { ("resume", "goes on") };
            let st: QueueStatusResponse = client.send(Method::POST, &format!("/api/v1/repos/{org}/{name}/queue/{word}"), None::<&()>).await?;
            print_output(cli.json, &st, || {
                let building = if st.active_batches.is_empty() { String::new() } else { format!("; under test: {}", st.active_batches.len()) };
                format!("The queue of {org}/{name} {now}{building}; PRs in it: {}", st.entries.len())
            });
        }

        Commands::Queue {
            cmd: QueueCmd::Status { branch },
        } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            let mut pairs = Vec::new();
            if let Some(ref b) = branch {
                pairs.push(("branch", b.as_str()));
            }
            let path = with_query(&format!("/api/v1/repos/{org}/{name}/queue"), &pairs);
            let st: QueueStatusResponse = client.send(Method::GET, &path, None::<&()>).await?;
            let mut text = format!(
                "Queue {} paused={} active_batches={} entries={}",
                st.branch,
                st.paused,
                st.active_batches.len(),
                st.entries.len()
            );
            if !st.enabled {
                text += " switched off (queue.enabled)";
            }
            for group in st.active_batches.iter().filter(|_| !cli.json) {
                let prs: Vec<String> = group.pr_specs.iter().map(|pr| format!("#{}", pr.number)).collect();
                text += &format!("\n  {}: ", prs.join(" "));
                text += &match group.job_id {
                    Some(id) => {
                        let job: Job = client.send(Method::GET, &format!("/api/v1/repos/{org}/{name}/jobs/{id}"), None::<&()>).await?;
                        let last = job.result.and_then(|r| r.first_error).map(|e| format!(", last without a verdict: {}", one_line(&e)));
                        let tries = format!("{}/{}", job.attempt, job.max_attempts);
                        format!("job {id} {} attempts={tries}{}", job.state.as_str(), last.unwrap_or_default())
                    }
                    None => "no job yet".into(),
                };
            }
            print_output(cli.json, &st, || text);
        }

        Commands::Flaky { cmd } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            match cmd {
                FlakyCmd::Add {
                    test_name,
                    associated_paths,
                    expires_in_secs,
                } => {
                    let entry: FlakyTestEntry = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/flaky-tests"),
                            Some(&CreateFlakyTestRequest {
                                test_name,
                                associated_paths,
                                expires_in_secs,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &entry, || {
                        format!("Registered flaky test '{}' (expires_at={})", entry.test_name, entry.expires_at)
                    });
                }
                FlakyCmd::List => {
                    let items: Vec<FlakyTestEntry> = client
                        .send(
                            Method::GET,
                            &format!("/api/v1/repos/{org}/{name}/flaky-tests"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &items, || {
                        items
                            .iter()
                            .map(|f| format!("{} hits={} paths={:?}", f.test_name, f.hit_count, f.associated_paths))
                            .collect::<Vec<_>>()
                            .join("\n")
                    });
                }
            }
        }

        Commands::Issue { cmd } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            match cmd {
                IssueCmd::Create {
                    title,
                    body,
                    labels,
                    blocked_by,
                } => {
                    let issue: Issue = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/issues"),
                            Some(&CreateIssueRequest {
                                title,
                                body,
                                labels,
                                blocked_by,
                                meta: None,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &issue, || {
                        format!("Created issue #{}: {}", issue.number, one_line(&issue.title))
                    });
                }
                IssueCmd::List {
                    state,
                    label,
                    unclaimed,
                } => {
                    let mut pairs: Vec<(&str, &str)> = Vec::new();
                    if let Some(ref s) = state {
                        pairs.push(("state", s.as_str()));
                    }
                    if let Some(ref l) = label {
                        pairs.push(("label", l.as_str()));
                    }
                    if unclaimed {
                        pairs.push(("unclaimed", "true"));
                    }
                    let path = with_query(&format!("/api/v1/repos/{org}/{name}/issues"), &pairs);
                    let items: Vec<Issue> = client.send(Method::GET, &path, None::<&()>).await?;
                    print_output(cli.json, &items, || {
                        items
                            .iter()
                            .map(|i| {
                                format!(
                                    "#{} [{:?}] {} (assignee={:?}, blocked_by={:?})",
                                    i.number, i.state, one_line(&i.title), i.assignee, i.blocked_by
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    });
                }
                IssueCmd::View { number } => {
                    let path = format!("/api/v1/repos/{org}/{name}/issues/{number}");
                    let issue: Issue = client.send(Method::GET, &path, None::<&()>).await?;
                    let comments = client.send(Method::GET, &format!("{path}/comments"), None::<&()>).await?;
                    let all = IssueWithComments { issue, comments };
                    print_output(cli.json, &all, || {
                        let issue = &all.issue;
                        let comment =
                            |c: &IssueComment| format!("\n\n{}, {}:{}", c.author, utc(c.created_at), moved_in(&c.body));
                        format!(
                            "Issue #{} [{:?}] {}\nAssignee: {:?} | Labels: {:?} | Blocked by: {:?}{}{}",
                            issue.number,
                            issue.state,
                            one_line(&issue.title),
                            issue.assignee,
                            issue.labels,
                            issue.blocked_by,
                            moved_in(&issue.body),
                            all.comments.iter().map(comment).collect::<String>()
                        )
                    });
                }
                IssueCmd::Edit { number, title, body, labels, blocked_by, reopen } => {
                    let state = reopen.then_some(IssueState::Open);
                    let change = UpdateIssueRequest { title, body, state, labels, blocked_by, meta: None };
                    let path = format!("/api/v1/repos/{org}/{name}/issues/{number}");
                    let issue: Issue = client.send(Method::PATCH, &path, Some(&change)).await?;
                    print_output(cli.json, &issue, || format!("Changed issue #{}: {}", issue.number, one_line(&issue.title)));
                }
                IssueCmd::Close { number } => {
                    let issue: Issue = client
                        .send(
                            Method::PATCH,
                            &format!("/api/v1/repos/{org}/{name}/issues/{number}"),
                            Some(&UpdateIssueRequest {
                                title: None,
                                body: None,
                                state: Some(IssueState::Closed),
                                labels: None,
                                blocked_by: None,
                                meta: None,
                            }),
                        )
                        .await?;
                    print_output(cli.json, &issue, || format!("Closed issue #{}", issue.number));
                }
                IssueCmd::Claim { number, ttl_secs } => {
                    let issue: Issue = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/issues/{number}/claim"),
                            Some(&ClaimIssueRequest { ttl_secs }),
                        )
                        .await?;
                    print_output(cli.json, &issue, || {
                        let until = issue.claim_expires_at.map(utc).unwrap_or_default();
                        format!("Claimed issue #{} as {} until {until}", issue.number, issue.assignee.as_deref().unwrap_or_default())
                    });
                }
                IssueCmd::Release { number } => {
                    let issue: Issue = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/issues/{number}/release"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &issue, || format!("Released issue #{}", issue.number));
                }
                IssueCmd::Comment { number, body } => {
                    let c: IssueComment = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/issues/{number}/comments"),
                            Some(&CreateCommentRequest { body }),
                        )
                        .await?;
                    print_output(cli.json, &c, || {
                        format!("Added comment #{} to issue #{}", c.id, c.issue_number)
                    });
                }
            }
        }

        Commands::Trial {
            cmd:
                TrialCmd::Create {
                    commit,
                    base,
                    profile,
                    priority,
                    expect_fail,
                    variants_file,
                    supersede_key,
                },
        } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            let variants = if let Some(path) = variants_file {
                let text = std::fs::read_to_string(&path)
                    .map_err(|e| CliErr::usage(format!("failed reading variants file: {e}")))?;
                let v: Vec<TrialVariantInput> = serde_json::from_str(&text)
                    .map_err(|e| CliErr::usage(format!("invalid variants JSON: {e}")))?;
                Some(v)
            } else {
                None
            };
            let job: Job = client
                .send(
                    Method::POST,
                    &format!("/api/v1/repos/{org}/{name}/trials"),
                    Some(&CreateTrialRequest {
                        base_ref: base,
                        commit_oid: commit,
                        expect_fail,
                        variants,
                        profile,
                        priority,
                        supersede_key,
                        meta: None,
                    }),
                )
                .await?;
            print_output(cli.json, &job, || {
                format!(
                    "Created trial job #{} [{:?}] variants={} profile={}{}",
                    job.id,
                    job.state,
                    job.variants.len(),
                    job.profile,
                    nobody(&job).map(|n| format!("\n  {n}")).unwrap_or_default()
                )
            });
        }

        Commands::Job { cmd } => {
            let (org, name) = resolve_repo(cli.repo.as_deref())?;
            match cmd {
                JobCmd::List { kind, state, limit, commit } => {
                    let mut qs = vec![("limit", limit.to_string())];
                    if let Some(k) = kind {
                        qs.push(("kind", k));
                    }
                    if let Some(s) = state {
                        qs.push(("state", s));
                    }
                    let (jobs, older) = jobs_of(&client, (&org, &name), qs, commit.as_deref()).await?;
                    if let Some(older) = older {
                        eprintln!("looked only {older}");
                    }
                    print_output(cli.json, &jobs, || {
                        jobs.iter()
                            .map(|j| format!("#{} [{:?}] {:?} profile={} prio={}", j.id, j.state, j.kind, j.profile, j.priority))
                            .collect::<Vec<_>>()
                            .join("\n")
                    });
                }
                JobCmd::View { id } => {
                    let job: Job = client
                        .send(
                            Method::GET,
                            &format!("/api/v1/repos/{org}/{name}/jobs/{id}"),
                            None::<&()>,
                        )
                        .await?;
                    let mut end = String::new();
                    if !cli.json {
                        match client.text(Method::GET, &format!("/api/v1/repos/{org}/{name}/jobs/{id}/log"), None::<&()>).await {
                            Ok(log) => end = log_end(&log),
                            Err(e) if e.envelope.as_ref().is_some_and(|e| e.error.code == ErrorCode::NotFound) => {} // not built yet
                            Err(e) => return Err(e),
                        }
                    }
                    print_output(cli.json, &job, || {
                        format!(
                            "Job #{} [{:?}] {:?} profile={} attempts={}/{}{}{}{end}",
                            job.id, job.state, job.kind, job.profile, job.attempt, job.max_attempts, why(&job),
                            nobody(&job).map(|n| format!("\n  {n}")).unwrap_or_default()
                        )
                    });
                }
                JobCmd::Log { id, commit } => {
                    let id = match (id, commit) {
                        (Some(id), _) => id,
                        (None, commit) => {
                            let commit = commit.unwrap_or_default();
                            let (jobs, older) = jobs_of(&client, (&org, &name), Vec::new(), Some(&commit)).await?;
                            let none = || {
                                let within = older.map(|older| format!(" {older}")).unwrap_or_default();
                                CliErr::not_found(format!("no build of commit {commit}{within}"))
                            };
                            jobs.first().ok_or_else(none)?.id
                        }
                    };
                    let job = format!("/api/v1/repos/{org}/{name}/jobs/{id}");
                    // A job which is not there is an error; one without output is not.
                    let _: Job = client.send(Method::GET, &job, None::<&()>).await?;
                    let log = match client.text(Method::GET, &format!("{job}/log"), None::<&()>).await {
                        Ok(log) => Some(log),
                        Err(e) if e.envelope.as_ref().is_some_and(|e| e.error.code == ErrorCode::NotFound) => None,
                        Err(e) => return Err(e),
                    };
                    print_output(cli.json, &serde_json::json!({"job": id, "log": log}), || match &log {
                        Some(log) => printable(log.strip_suffix('\n').unwrap_or(log)),
                        None => format!("job #{id} has no log yet"),
                    });
                }
                JobCmd::Cancel { id } => {
                    let job: Job = client
                        .send(
                            Method::POST,
                            &format!("/api/v1/repos/{org}/{name}/jobs/{id}/cancel"),
                            None::<&()>,
                        )
                        .await?;
                    print_output(cli.json, &job, || {
                        format!("Job #{} state is now {:?}", job.id, job.state)
                    });
                }
                JobCmd::Wait { id, poll_secs } => {
                    let poll = std::time::Duration::from_secs(poll_secs.max(1));
                    let job = watch::job_wait(&client, (org, name), id, poll).await?;
                    print_output(cli.json, &job, || format!("Job #{} finished: {:?}{}", job.id, job.state, why(&job)));
                    if job.state != JobState::Passed {
                        std::process::exit(1);
                    }
                }
            }
        }

        Commands::Worker { cmd } => match cmd {
            WorkerCmd::Claim {
                worker_id,
                kinds,
                profiles,
            } => {
                let parsed_kinds = kinds.map(parse_kinds).transpose()?;
                let url = format!("{}/api/v1/jobs/claim", client.base_url.trim_end_matches('/'));
                let resp = client
                    .http
                    .post(&url)
                    .bearer_auth(&client.token)
                    .json(&ClaimJobRequest {
                        worker_id,
                        repo: cli.repo,
                        kinds: parsed_kinds,
                        profiles,
                    })
                    .send()
                    .await
                    .map_err(|e| CliErr::generic(e.to_string()))?;
                if resp.status() == reqwest::StatusCode::NO_CONTENT {
                    print_output(cli.json, &Value::Null, || "No claimable jobs".into());
                } else if resp.status().is_success() {
                    let claimed: ClaimedJob = resp
                        .json()
                        .await
                        .map_err(|e| CliErr::generic(e.to_string()))?;
                    print_output(cli.json, &claimed, || {
                        format!("Claimed job #{} lease_token={}", claimed.job.id, claimed.lease_token)
                    });
                } else {
                    let st = resp.status();
                    let txt = resp.text().await.unwrap_or_default();
                    return Err(parse_error_response(st, &txt));
                }
            }
            WorkerCmd::Heartbeat {
                job_id,
                worker_id,
                lease_token,
            } => {
                let resp: HeartbeatResponse = client
                    .send(
                        Method::POST,
                        &format!("/api/v1/jobs/{job_id}/heartbeat"),
                        Some(&HeartbeatRequest {
                            worker_id,
                            lease_token,
                        }),
                    )
                    .await?;
                print_output(cli.json, &resp, || {
                    format!(
                        "Heartbeat ok (cancelled={}, lease_expires_at={})",
                        resp.cancelled, resp.lease_expires_at
                    )
                });
            }
            WorkerCmd::Report {
                job_id,
                worker_id,
                lease_token,
                file,
            } => {
                let text = std::fs::read_to_string(&file)
                    .map_err(|e| CliErr::usage(format!("failed reading report file: {e}")))?;
                let mut val: Value = serde_json::from_str(&text)
                    .map_err(|e| CliErr::usage(format!("invalid report JSON: {e}")))?;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("worker_id".into(), Value::String(worker_id));
                    obj.insert("lease_token".into(), Value::String(lease_token));
                }
                let req: ReportJobRequest = serde_json::from_value(val)
                    .map_err(|e| CliErr::usage(format!("invalid report schema: {e}")))?;
                let job: Job = client
                    .send(
                        Method::POST,
                        &format!("/api/v1/jobs/{job_id}/report"),
                        Some(&req),
                    )
                    .await?;
                print_output(cli.json, &job, || {
                    format!("Reported job #{} -> {:?}", job.id, job.state)
                });
            }
        },

        Commands::Watch { mine: _, since } => {
            let repo = resolve_repo(cli.repo.as_deref())?;
            watch::watch(&client, repo, since, cli.json).await?;
        }

        Commands::Events {
            since,
            follow,
            limit,
            all,
        } => {
            let repo_param = if all {
                None
            } else {
                cli.repo
                    .as_deref()
                    .and_then(|s| parse_repo_slug(s).ok())
                    .or_else(detect_git_repo)
                    .map(|(o, r)| format!("{o}/{r}"))
            };
            if follow {
                return watch::follow(&client, repo_param.unwrap_or_default(), since).await;
            }
            let since_s = since.to_string();
            let limit_s = limit.to_string();
            let mut pairs = vec![("since", since_s.as_str()), ("limit", limit_s.as_str())];
            if let Some(ref rp) = repo_param {
                pairs.push(("repo", rp.as_str()));
            }
            let path = with_query("/api/v1/events", &pairs);
            let events: Vec<Event> = client.send(Method::GET, &path, None::<&()>).await?;
            print_output(cli.json, &events, || {
                events
                    .iter()
                    .map(|e| {
                        format!(
                            "[{}] {} {}:{} {}",
                            e.seq, e.event_type, e.entity_type, e.entity_id, e.payload
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            });
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{utc, with_query};

    #[test]
    fn a_time_is_the_right_day_at_the_edges_of_months_and_leap_years() {
        for (seconds, text) in [
            (0, "1970-01-01 00:00 UTC"),
            (951_782_399, "2000-02-28 23:59 UTC"),
            (951_782_400, "2000-02-29 00:00 UTC"),
            (951_868_800, "2000-03-01 00:00 UTC"),
            (1_798_761_599, "2026-12-31 23:59 UTC"),
            (1_798_761_600, "2027-01-01 00:00 UTC"),
            (1_835_395_200, "2028-02-29 00:00 UTC"),
            (4_107_542_400, "2100-03-01 00:00 UTC"),
        ] {
            assert_eq!(utc(seconds * 1000), text);
        }
    }

    #[test]
    fn with_query_percent_encodes_special_characters() {
        assert_eq!(with_query("/api/v1/events", &[]), "/api/v1/events");
        assert_eq!(
            with_query(
                "/api/v1/repos/o/r/pulls",
                &[("head_branch", "feat/c++#1&x=y"), ("state", "open")],
            ),
            "/api/v1/repos/o/r/pulls?head_branch=feat%2Fc%2B%2B%231%26x%3Dy&state=open"
        );
    }
}
