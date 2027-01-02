//! `sg runner start`: claim a build job, run one command on its commit, report the verdict.
//!
//! Plain threads and blocking calls. A build is code that nobody may have read, and the token of this program can report
//! any verdict: what is done against that stands in docs/runner.md.

use super::{HOST_ALIAS, KNOWN_HOSTS, Settings};
use super::keeper::{Keepers, Program, WhileWaiting, adopt_orphans, become_user, kill_left_behind, left_behind, signals};
use crate::*;
use nix::errno::Errno;
use nix::libc;
use nix::sys::signal::Signal;
use nix::sys::stat::{Mode, umask};
use nix::sys::statvfs::statvfs;
use nix::unistd::{AccessFlags, Gid, User, access, geteuid, gethostname};
use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLL: Duration = Duration::from_secs(2);
const BEAT: Duration = Duration::from_secs(10);
pub const ANSWER: Duration = Duration::from_secs(30);
const UPLOAD: Duration = Duration::from_secs(300);
const GIT_LIMIT: Duration = Duration::from_secs(1800);
/// After a fault; twice as long after each more in a row.
const PAUSE: Duration = Duration::from_secs(10);
const LONGEST_PAUSE: Duration = Duration::from_secs(300);
const REPORT_FOR: Duration = Duration::from_secs(600);
/// Of the log its end, of the names of failed tests the first. With three bytes for each of these the verdict stays
/// below the 32 MB that the server takes.
const LOG_BYTES: u64 = 8 * 1024 * 1024;
const FAILED_BYTES: usize = 1024 * 1024;
const MACHINE_FAULT: i32 = 75;
const ENGINES: [&str; 7] = ["docker", "podman", "containerd", "crio", "buildkit", "lxd", "incus"];

/// SIGTERM or SIGINT came: end the present build without a verdict.
static STOPPING: AtomicBool = AtomicBool::new(false);
/// SIGUSR1 came: the present job is the last one.
static LAST_JOB: AtomicBool = AtomicBool::new(false);

/// Why a build ends without a verdict.
pub enum Stop {
    /// Of this runner or its machine, before the build began: the job waits, and none of its tries is used up.
    Fault(String),
    /// A try that is over: once the build runs whatever goes wrong may be its doing.
    NoVerdict(String),
    Cancelled,
    /// The job is no longer ours.
    Lost(String),
}

impl From<std::io::Error> for Stop {
    fn from(e: std::io::Error) -> Self {
        Stop::Fault(e.to_string())
    }
}

fn fault<T>(why: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Fault(why.into()))
}

struct Server {
    http: reqwest::blocking::Client,
    url: String,
    token: String,
    _way: Option<std::sync::Arc<way::WaySocket>>,
}

impl Server {
    /// Returns status and text of the answer; an error means that the server was not reached or did not get it all.
    fn post(&self, path: &str, body: &impl Serialize, limit: Duration) -> Result<(u16, String), String> {
        let send = || {
            let to = self.http.post(format!("{}/api/v1/jobs/{path}", self.url));
            let answer = to.bearer_auth(&self.token).json(body).timeout(limit).send()?;
            let status = answer.status();
            if status.is_server_error() || status == reqwest::StatusCode::REQUEST_TIMEOUT {
                answer.error_for_status_ref()?;
            }
            Ok((status.as_u16(), answer.text()?))
        };
        send().map_err(|e: reqwest::Error| {
            let mut why = e.to_string();
            let mut cause = std::error::Error::source(&e);
            while let Some(e) = cause {
                why += &format!(": {e}");
                cause = e.source();
            }
            why
        })
    }
}

struct Runner {
    server: Server,
    keepers: Keepers,
    git: String,
    ssh: OsString,
    repo: Option<String>,
    name: String,
    work: PathBuf,
    time_limit: Duration,
    ask_again: Duration,
    cache: Option<PathBuf>,
    until: Option<u64>,
    command: Vec<OsString>,
}

pub fn start(cmd: RunnerCmd, repo: Option<String>) -> Result<(), CliErr> {
    let RunnerCmd::Start {
        folder, server, git, token_file, ssh_key, work, build_user, command_isolates, name, time_limit, ask_again, cache, until, command,
    } = cmd
    else {
        unreachable!("only for `start`")
    };
    if build_user.is_some() == command_isolates {
        let which = if command_isolates { "only one" } else { "one" };
        return Err(CliErr::usage(format!("{which} of the arguments --build-user --command-isolates is required")));
    }
    let settings = Settings::read(&folder)?;
    let missing = |what: &str| CliErr::usage(format!("no {what}, and none in {}", folder.join("runner.toml").display()));
    let server = server.or(settings.server).ok_or_else(|| missing("--server"))?;
    let git = git.or(settings.git).ok_or_else(|| missing("--git"))?;
    let until = until.as_deref().map(moment).transpose()?;
    let here = || format!("{}-{}", gethostname().unwrap_or_default().display(), std::process::id());

    let at = |path: &Path, e: std::io::Error| CliErr::generic(format!("{}: {e}", path.display()));
    let real = |path: PathBuf| path.canonicalize().map_err(|e| at(&path, e));
    umask(Mode::from_bits_truncate(0o022)); // the build user reads our copy of the repository
    let work = work.unwrap_or_else(|| folder.join("work"));
    std::fs::create_dir_all(&work).map_err(|e| at(&work, e))?;
    let (work, token_file) = (real(work)?, real(token_file.unwrap_or_else(|| folder.join("token")))?);
    let ssh_key = real(ssh_key.unwrap_or_else(|| folder.join("key")))?;
    let token = std::fs::read_to_string(&token_file).map_err(|e| at(&token_file, e))?.trim().to_string();
    let lock = File::create(work.join("lock")).map_err(|e| at(&work, e))?;
    if lock.try_lock().is_err() {
        return Err(CliErr::generic(format!("{} belongs to a runner that is alive", work.display())));
    }
    adopt_orphans().map_err(|e| CliErr::generic(format!("prctl: {e}")))?;
    let (user, held) = match build_user {
        Some(name) => check_build_user(&name, &[&token_file, &ssh_key], &work).map(|(user, held)| (Some(user), Some(held)))?,
        None => (None, None),
    };
    if user.is_some() && !way::is_ssh(&server) {
        check_server(&server)?;
    }
    let cache = cache.map(|path| kept_folder(path, user.as_ref())).transpose()?;
    listen_to_signals()?;

    let ssh = ssh_with_key(&folder, &ssh_key)?;
    let (http, near, way_sock) = match way::is_ssh(&server) {
        true => {
            let keys = way::Keys::Of { key: ssh_key, known: folder.join(KNOWN_HOSTS) };
            let sock = way::open(&server, keys, false)?;
            (reqwest::blocking::Client::builder().unix_socket(sock.path().to_path_buf()).no_proxy(), way::BASE_URL.to_string(), Some(sock))
        }
        false => (reqwest::blocking::Client::builder(), server.trim_end_matches('/').to_string(), None),
    };
    let http = http.build().map_err(|e| CliErr::generic(e.to_string()))?;
    let runner = Runner {
        server: Server { http, url: near, token, _way: way_sock },
        keepers: Keepers { log: work.join("log"), user, folder: lock, build_user: held },
        git: git.trim_end_matches('/').into(),
        ssh,
        repo: repo.or(settings.repo),
        name: name.or(settings.name).unwrap_or_else(here),
        work,
        time_limit: Duration::from_secs(time_limit),
        ask_again: Duration::from_secs(ask_again),
        cache,
        until,
        command,
    };
    println!("runner {} for {} at {}", runner.name, runner.repo.as_deref().unwrap_or("every repository"), server);
    runner.serve();
    Ok(())
}

/// The ssh of git with the key of the runner, and the server known by its key, if the folder has that.
pub fn ssh_with_key(folder: &Path, key: &Path) -> Result<OsString, CliErr> {
    // Quoted for the shell in which git starts it.
    let key = key.to_string_lossy().replace('\'', r"'\''");
    let mut ssh = std::env::var_os("GIT_SSH_COMMAND").unwrap_or("ssh".into());
    ssh.push(format!(" -o IdentitiesOnly=yes -i '{key}'"));
    let known = folder.join(KNOWN_HOSTS);
    if known.exists() {
        let known = known.canonicalize().map_err(|e| CliErr::generic(format!("{}: {e}", known.display())))?;
        let known = known.to_string_lossy().replace('\'', r"'\''");
        ssh.push(format!(" -o HostKeyAlias={HOST_ALIAS} -o 'UserKnownHostsFile=\"{known}\"'"));
    }
    Ok(ssh)
}

/// From here on the signals wait for this thread, and interrupt nothing. A keeper gives them back to its build.
fn listen_to_signals() -> Result<(), CliErr> {
    let set = signals();
    set.thread_block().map_err(|e| CliErr::generic(format!("signals: {e}")))?;
    std::thread::spawn(move || {
        loop {
            match set.wait() {
                Ok(Signal::SIGUSR1) => LAST_JOB.store(true, Relaxed),
                Ok(_) => STOPPING.store(true, Relaxed),
                Err(_) => {}
            }
        }
    });
    Ok(())
}

/// Seconds since 1970 of 2030-01-31T18:00, local time unless it says another: `date` knows the zones.
fn moment(text: &str) -> Result<u64, CliErr> {
    let wrong = || CliErr::usage(format!("--until {text}: not a time like 2030-01-31T18:00"));
    if text.as_bytes().get(4) != Some(&b'-') || text.as_bytes().get(7) != Some(&b'-') {
        return Err(wrong()); // `date` would take many other words
    }
    let out = Command::new("date").args(["-d", text, "+%s"]).output().map_err(|_| wrong())?;
    String::from_utf8_lossy(&out.stdout).trim().parse().map_err(|_| wrong())
}

impl Runner {
    fn goes_on(&self) -> bool {
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        !(STOPPING.load(Relaxed) || LAST_JOB.load(Relaxed) || self.until.is_some_and(|end| now() >= end))
    }

    fn serve(&self) {
        let claim = ClaimJobRequest { worker_id: self.name.clone(), repo: self.repo.clone(), kinds: None, profiles: None };
        let (mut pause, mut let_in) = (PAUSE, true);
        while self.goes_on() {
            match self.server.post("claim", &claim, ANSWER) {
                Ok((200, text)) => match serde_json::from_str::<ClaimedJob>(&text) {
                    Ok(claimed) => {
                        let_in = true;
                        let repo = claimed.job.repo.clone();
                        if self.do_job(claimed) {
                            pause = PAUSE;
                        } else {
                            self.recover(&repo, pause);
                            pause = (pause * 2).min(LONGEST_PAUSE);
                        }
                        continue;
                    }
                    Err(e) => println!("claim not understood: {e}"),
                },
                Ok((401, text)) => {
                    if let_in {
                        let every = self.ask_again.as_secs();
                        println!("the server does not let this runner in, asking every {every} s: 401 {text}");
                    }
                    let_in = false;
                    self.wait(self.ask_again);
                    continue;
                }
                Ok((204, _)) => let_in = true,
                Ok((status, text)) => println!("claim refused: {status} {text}"),
                Err(e) => println!("server not reached: {e}"),
            }
            sleep(POLL);
        }
    }

    fn wait(&self, time: Duration) {
        let start = Instant::now();
        while self.goes_on() && start.elapsed() < time {
            sleep(POLL);
        }
    }

    /// After a fault: a machine that fails at once would take each job away from the others, again and again.
    fn recover(&self, repo: &str, pause: Duration) {
        let url = self.url(repo);
        println!("no new job for {} s, and until git can read {url}", pause.as_secs());
        self.wait(pause);
        let mut on = || if STOPPING.load(Relaxed) { fault("the runner was stopped") } else { Ok(()) };
        while self.goes_on() {
            if matches!(self.ask_git(&url, &mut on), Ok(Some(0))) {
                return println!("git can read {url}, asking for jobs again");
            }
            sleep(POLL);
        }
    }

    fn ask_git(&self, url: &str, while_waiting: WhileWaiting) -> Result<Option<i32>, Stop> {
        let argv = ls_remote(url);
        let env = self.with_key(self.git_alone()?);
        self.keepers.run(Program { argv, cwd: &self.work, env, limit: ANSWER, as_build_user: false }, while_waiting)
    }

    /// What git could not do is the fault of the commit if git can be reached and the disk is not full.
    fn whose(&self, stop: Stop, url: &str, while_waiting: WhileWaiting) -> Stop {
        match stop {
            Stop::Fault(why) if !STOPPING.load(Relaxed) && !self.disk_full() => match self.ask_git(url, while_waiting) {
                Ok(Some(0)) => Stop::NoVerdict(why),
                Err(end @ (Stop::Cancelled | Stop::Lost(_))) => end,
                _ => Stop::Fault(why),
            },
            other => other,
        }
    }

    /// Measured, and nothing that git or a build says counts: a file name can bring any words into that.
    fn disk_full(&self) -> bool {
        statvfs(&self.work).is_ok_and(|disk| {
            let no_file_more = disk.files() > 0 && disk.files_available() < 16; // some file systems do not count them
            no_file_more || disk.blocks_available() * disk.fragment_size() < 16 * 1024 * 1024
        })
    }

    fn url(&self, repo: &str) -> String {
        format!("{}/{repo}.git", self.git)
    }

    /// Our own environment and the settings `alone`, with the runner's key.
    fn with_key(&self, alone: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
        std::env::vars_os().chain(alone).chain([("GIT_SSH_COMMAND".into(), self.ssh.clone())]).collect()
    }

    /// Returns false if this machine was at fault.
    fn do_job(&self, ClaimedJob { job, lease_token, .. }: ClaimedJob) -> bool {
        println!("job {}: {} {}", job.id, job.repo, job.head_oid);
        let who = HeartbeatRequest { worker_id: self.name.clone(), lease_token };
        let mut report = ReportJobRequest {
            worker_id: who.worker_id.clone(),
            lease_token: who.lease_token.clone(),
            outcome: WorkerOutcome::Completed,
            summary: None,
            first_error: None,
            variant_results: vec![],
            log: None,
        };
        let built = File::create(&self.keepers.log).map_err(Stop::from);
        let built = built.and_then(|_| job.variants.iter().map(|variant| self.build(&job, &who, variant)).collect());
        match built {
            Ok(results) => report.variant_results = results,
            Err(Stop::Lost(why)) => {
                println!("job {}: given up, {why}", job.id);
                return true;
            }
            Err(Stop::Cancelled) => report.outcome = WorkerOutcome::Cancelled,
            Err(Stop::NoVerdict(why)) => {
                let none = |v: &JobVariant| VariantReportInput {
                    index: v.index,
                    commit_oid: v.commit_oid.clone(),
                    tree_oid: String::new(),
                    compiler_errors: vec![],
                    test_runner_completed: false,
                    failed_tests: vec![],
                    infra_error: true,
                    first_error: None,
                    summary: None,
                    log_url: None,
                };
                report.variant_results = job.variants.iter().map(none).collect();
                report.first_error = Some(why);
            }
            Err(Stop::Fault(mut why)) => {
                if self.disk_full() {
                    why = format!("the disk of {} is full: {why}", self.work.display());
                }
                println!("job {}: {why}", job.id);
                let _ = self.write(why.clone()); // it may be the log that has no room
                report.outcome = WorkerOutcome::InfraError;
                report.first_error = Some(why);
            }
        }
        report.log = Some(self.log_tail().unwrap_or_else(|e| format!("[the log cannot be read: {e}]")));
        self.report(job.id, &mut report);
        if let Err(Stop::Fault(why)) = output(Command::new("rm").arg("-rf").args([self.work.join("home"), self.work.join("copy")])) {
            println!("the folders of the last build stay until the next one: {why}");
        }
        self.empty_shared_folders();
        let _ = remove_leftovers(&self.work.join("repos")); // the next build does it again, and says why it cannot
        report.outcome != WorkerOutcome::InfraError
    }

    /// Removes what the build user has left in the folders that all users share, and no file of anybody else.
    fn empty_shared_folders(&self) {
        let Some(user) = &self.keepers.user else { return };
        let mut find = Command::new("find");
        find.args(["/tmp", "/var/tmp", "/dev/shm"].iter().filter(|folder| Path::new(folder).exists()));
        find.args(["-xdev", "-user", &user.name]);
        if let Some(cache) = &self.cache {
            let cache = cache.to_string_lossy().replace(['\\', '*', '?', '['], "?"); // a pattern
            find.args(["!", "-path", &cache, "!", "-path", &format!("{cache}/*")]);
        }
        let _ = find.arg("-delete").stderr(std::process::Stdio::null()).status(); // a folder with a file of others stays
    }

    fn build(&self, job: &Job, who: &HeartbeatRequest, variant: &JobVariant) -> Result<VariantReportInput, Stop> {
        let mut last_beat: Option<Instant> = None;
        let mut alive = || {
            if STOPPING.load(Relaxed) {
                return fault("the runner was stopped");
            }
            if last_beat.is_some_and(|at| at.elapsed() < BEAT) {
                return Ok(());
            }
            last_beat = Some(Instant::now());
            match self.server.post(&format!("{}/heartbeat", job.id), who, ANSWER) {
                Ok((200, text)) => match serde_json::from_str::<HeartbeatResponse>(&text) {
                    Ok(answer) if answer.cancelled => return Err(Stop::Cancelled),
                    Ok(_) => {}
                    Err(e) => println!("job {}: heartbeat not understood: {e}", job.id),
                },
                Ok((_, text)) => return Err(Stop::Lost(text)),
                Err(e) => println!("job {}: no answer to a heartbeat: {e}", job.id),
            }
            Ok(())
        };
        let url = self.url(&job.repo);
        let step = |alive: WhileWaiting, what: &str, program: Program| match self.keepers.run(program, alive)? {
            Some(0) => Ok(()),
            _ => fault(format!("{what} failed")),
        };
        let user = self.keepers.user.as_ref();
        let commit = &variant.commit_oid;
        kill_left_behind(user.map(|u| u.uid));
        self.empty_shared_folders();

        // Our own copy of the repository. No build can write to it, and only here the runner's keys are used.
        let repos = self.work.join("repos");
        std::fs::create_dir_all(&repos)?;
        remove_leftovers(&repos)?;
        self.write(format!("{}: {commit}", variant.name))?;
        let bare = repos.join(format!("{}.git", job.repo));
        let alone = self.git_alone()?;
        output(Command::new("git").args(["init", "-q", "--bare"]).arg(&bare).envs(alone.clone()))?;
        let fetch = git_fetch(&bare, &url, &variant.target_ref);
        let ours: Vec<_> = std::env::vars_os().collect();
        let mut fetch = || {
            let env = self.with_key(alone.clone());
            let program = Program { argv: fetch.clone(), cwd: &self.work, env, limit: GIT_LIMIT, as_build_user: false };
            step(&mut alive, "git fetch", program).map_err(|e| self.whose(e, &url, &mut alive))
        };
        match fetch() {
            Err(Stop::NoVerdict(_)) => fetch()?, // git answers again
            end => end?,
        }
        // A change is compared with the base, which may be newer than what the commit stands on.
        // Try fetching the exact base commit first (handles non-default protected branches too), then fall back to HEAD.
        let base = format!("{}^{{commit}}", job.base_oid);
        let has = |base: &str| Command::new("git").arg("-C").arg(&bare).args(["cat-file", "-e", base]).envs(alone.clone()).stderr(std::process::Stdio::null()).status();
        if !has(&base)?.success() {
            for refspec in [job.base_oid.as_str(), "+HEAD:refs/base"] {
                let argv = words(&[&"git", &"-C", &bare, &"fetch", &"-q", &"--no-tags", &"--", &url, &refspec]);
                let program = Program { argv, cwd: &self.work, env: self.with_key(alone.clone()), limit: GIT_LIMIT, as_build_user: false };
                self.keepers.run(program, &mut alive)?;
                if has(&base)?.success() {
                    break;
                }
            }
            if !has(&base)?.success() {
                self.write(format!("the base {} is not on the default branch, the build goes on without it", job.base_oid))?;
            }
        }
        let tree = format!("{commit}^{{tree}}");
        let tree = output(Command::new("git").arg("-C").arg(&bare).args(["rev-parse", "--verify", &tree]).envs(alone.clone()));
        let tree = tree.map_err(|e| self.whose(e, &url, &mut alive))?;

        // Working copy and home folder are new for each build, so no hook or setting of an earlier one is in them.
        let (copy, home, failed_file) = (self.work.join("copy"), self.work.join("home"), self.work.join("failed-tests"));
        let own = |name: &str, default: &str| std::env::var_os(name).unwrap_or(default.into());
        let mut env: Vec<(OsString, OsString)> = [
            ("PATH", own("PATH", "/usr/local/bin:/usr/bin:/bin")),
            ("HOME", if user.is_some() { home.clone().into() } else { own("HOME", "/") }),
            ("LANG", own("LANG", "C.UTF-8")),
            ("SERVEGIT_JOB", job.id.to_string().into()),
            ("SERVEGIT_KIND", job.kind.as_str().into()),
            ("SERVEGIT_PROFILE", job.profile.clone().into()),
            ("SERVEGIT_BASE", job.base_oid.clone().into()),
            ("SERVEGIT_COMMIT", commit.into()),
            ("SERVEGIT_FAILED_TESTS", failed_file.clone().into()),
        ]
        .map(|(name, value)| (name.into(), value))
        .into();
        if user.is_some() {
            env.push(("TMPDIR".into(), home.clone().into()));
        }
        env.extend(self.cache.iter().map(|path| ("SERVEGIT_CACHE".into(), path.into())));
        let argv = words(&[&"rm", &"-rf", &copy, &home, &failed_file]);
        let program = Program { argv, cwd: &self.work, env: ours, limit: GIT_LIMIT, as_build_user: false };
        step(&mut alive, "removing the last working copy", program)?;
        std::fs::create_dir(&copy)?;
        std::fs::create_dir(&home)?;
        // It lies in a folder of ours: the build can write into it, but not put a link to another file there.
        File::create_new(&failed_file)?;
        if let Some(user) = user {
            for path in [&copy, &home, &failed_file] {
                chown(path, Some(user.uid.as_raw()), Some(user.gid.as_raw()))?;
            }
        }
        let script = r#"git init -q . && echo "$1" > .git/objects/info/alternates && git checkout -q --detach "$2""#;
        let argv = words(&[&"sh", &"-c", &script, &"sh", &bare.join("objects"), commit]);
        let program = Program { argv, cwd: &copy, env: [env.clone(), alone].concat(), limit: GIT_LIMIT, as_build_user: true };
        step(&mut alive, "git checkout", program).map_err(|e| self.whose(e, &url, &mut alive))?;

        let (code, end, failed) = self.run_command(&copy, env, &failed_file, &mut alive).map_err(|stop| match stop {
            Stop::Fault(why) => Stop::NoVerdict(why), // a build can bring about each of them, by taking all the memory say
            other => other,
        })?;
        Ok(VariantReportInput {
            index: variant.index,
            commit_oid: commit.clone(),
            tree_oid: tree,
            compiler_errors: vec![],
            // Red without a list of failed tests means: they did not all run.
            test_runner_completed: code == Some(0) || (code.is_some() && !failed.is_empty()),
            failed_tests: failed,
            infra_error: false,
            first_error: (code != Some(0)).then_some(end),
            summary: None,
            log_url: None,
        })
    }

    /// Returns the exit code of the build, the same in words, and the tests that it says have failed.
    fn run_command(
        &self,
        copy: &Path,
        env: Vec<(OsString, OsString)>,
        failed_file: &Path,
        while_waiting: &mut dyn FnMut() -> Result<(), Stop>,
    ) -> Result<(Option<i32>, String, Vec<String>), Stop> {
        let start = Instant::now();
        let program = Program { argv: self.command.clone(), cwd: copy, env, limit: self.time_limit, as_build_user: true };
        let code = self.keepers.run(program, while_waiting)?;
        let end = match code {
            Some(code) => format!("exit code {code}"),
            None => format!("time limit of {} s passed", self.time_limit.as_secs()),
        };
        self.write(format!("{end}, after {:.0} s", start.elapsed().as_secs_f64()))?;
        if STOPPING.load(Relaxed) && code != Some(0) {
            return fault("the runner was stopped"); // and maybe the build by the same signal
        }
        if code == Some(MACHINE_FAULT) {
            return fault("the build says that the machine is at fault");
        }
        let mut failed = vec![];
        match File::open(failed_file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {} // a container may have deleted it
            file => _ = file?.take(FAILED_BYTES as u64 + 1).read_to_end(&mut failed)?,
        }
        if failed.len() > FAILED_BYTES {
            let whole_lines = failed.iter().rposition(|byte| *byte == b'\n').unwrap_or(0);
            failed.truncate(whole_lines);
            self.write("only the first 1 MiB of the failed tests is taken".into())?;
        }
        let failed = harmless(&failed);
        Ok((code, end, failed.lines().map(str::trim).filter(|name| !name.is_empty()).map(String::from).collect()))
    }

    fn write(&self, text: String) -> std::io::Result<()> {
        File::options().append(true).open(&self.keepers.log)?.write_all(format!("==> {text}\n").as_bytes())
    }

    /// The environment that keeps git from the settings, attributes and hooks of the machine and of its users: with
    /// `--command-isolates` all builds have one home folder.
    fn git_alone(&self) -> std::io::Result<Vec<(OsString, OsString)>> {
        let home = self.work.join("no-settings");
        match std::fs::remove_dir_all(&home) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
            _ => std::fs::create_dir(&home)?,
        }
        let home = home.as_os_str();
        // `gc` at the end of a fetch has to stay in it: what is left behind gets killed.
        let settings = [("core.hooksPath", "/dev/null"), ("gc.autoDetach", "false"), ("maintenance.autoDetach", "false")];
        let mut env: Vec<(OsString, OsString)> = vec![
            ("HOME".into(), home.into()),
            ("XDG_CONFIG_HOME".into(), home.into()),
            ("GIT_CONFIG_GLOBAL".into(), "/dev/null".into()),
            ("GIT_CONFIG_SYSTEM".into(), "/dev/null".into()),
            ("GIT_ATTR_NOSYSTEM".into(), "1".into()),
            ("LC_ALL".into(), "C".into()), // for the reader of the log
            ("GIT_CONFIG_COUNT".into(), settings.len().to_string().into()),
        ];
        for (i, (name, value)) in settings.into_iter().enumerate() {
            env.push((format!("GIT_CONFIG_KEY_{i}").into(), name.into()));
            env.push((format!("GIT_CONFIG_VALUE_{i}").into(), value.into()));
        }
        Ok(env)
    }

    fn log_tail(&self) -> std::io::Result<String> {
        let mut file = File::open(&self.keepers.log)?;
        let cut = file.metadata()?.len().saturating_sub(LOG_BYTES);
        file.seek(SeekFrom::Start(cut))?;
        let mut tail = vec![];
        file.take(LOG_BYTES).read_to_end(&mut tail)?;
        let tail = harmless(&tail);
        Ok(if cut > 0 { format!("[the first {cut} bytes are left out]\n{tail}") } else { tail })
    }

    fn report(&self, id: i64, report: &mut ReportJobRequest) {
        let (start, mut whole) = (Instant::now(), true);
        loop {
            match self.server.post(&format!("{id}/report"), report, UPLOAD) {
                Ok((413, text)) if whole => {
                    println!("job {id}: verdict too large, sent again without log and failed tests: {text}");
                    whole = false;
                    report.log = Some("[log and failed tests are left out, they were too large to be sent]\n".into());
                    for variant in report.variant_results.iter_mut().filter(|v| !v.failed_tests.is_empty()) {
                        variant.failed_tests.clear();
                        variant.test_runner_completed = false; // red without a list, as in `build`
                    }
                    continue;
                }
                Ok((200, text)) => {
                    let answer: Value = serde_json::from_str(&text).unwrap_or_default();
                    return println!("job {id}: {}", answer["state"].as_str().unwrap_or("reported"));
                }
                Ok((_, text)) => return println!("job {id}: verdict refused: {text}"),
                Err(e) => println!("job {id}: verdict not delivered: {e}"),
            }
            if STOPPING.load(Relaxed) || start.elapsed() > REPORT_FOR {
                return;
            }
            sleep(POLL);
        }
    }
}

/// As text without control characters, which JSON makes six bytes of each and a terminal obeys.
fn harmless(bytes: &[u8]) -> String {
    let harmful = |c: char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    String::from_utf8_lossy(bytes).replace(harmful, "\u{fffd}")
}

fn words(words: &[&dyn AsRef<OsStr>]) -> Vec<OsString> {
    words.iter().map(|w| w.as_ref().to_owned()).collect()
}

/// What a short program of our own says; its complaints go to ours.
fn output(command: &mut Command) -> Result<String, Stop> {
    let out = command.stderr(std::process::Stdio::inherit()).output();
    let out = out.or_else(|e| fault(format!("{}: {e}", command.get_program().display())))?;
    if !out.status.success() {
        let argv: Vec<_> = std::iter::once(command.get_program()).chain(command.get_args()).map(OsStr::to_string_lossy).collect();
        return fault(format!("{}: {}", argv.join(" "), out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().into())
}

/// Of a git that was killed or had no room: its locks, and the half of a pack, which would keep the disk full. These
/// copies of the repositories are ours alone.
fn remove_leftovers(folder: &Path) -> std::io::Result<()> {
    for entry in std::fs::read_dir(folder)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            remove_leftovers(&entry.path())?;
        } else if entry.path().extension().is_some_and(|e| e == "lock") || entry.file_name().as_encoded_bytes().starts_with(b"tmp_") {
            std::fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The sockets on which a container engine listens, by their names.
fn engine_sockets() -> std::io::Result<Vec<String>> {
    let table = std::fs::read("/proc/net/unix")?;
    let paths = String::from_utf8_lossy(&table).lines().filter_map(|l| Some(format!("/{}", l.split_once(" /")?.1))).collect::<Vec<_>>();
    Ok(paths.into_iter().filter(|path| ENGINES.iter().any(|engine| path.contains(engine))).collect())
}

/// Whoever listens where the server is looked for is told the token. On this machine a build could, while the server is
/// away; it has no certificate, and the low ports are only for root.
fn check_server(server: &str) -> Result<(), CliErr> {
    let wrong = |e: String| CliErr::usage(format!("--server {server}: {e}"));
    let url = reqwest::Url::parse(server).map_err(|e| wrong(e.to_string()))?;
    let low = std::fs::read_to_string("/proc/sys/net/ipv4/ip_unprivileged_port_start");
    let low = low.ok().and_then(|text| text.trim().parse().ok()).unwrap_or(1024);
    if url.scheme() == "https" || url.port_or_known_default().is_some_and(|port| port < low) {
        return Ok(());
    }
    for at in url.socket_addrs(|| None).map_err(|e| wrong(e.to_string()))? {
        if std::net::TcpListener::bind((at.ip(), 0)).is_ok() {
            let instead = match low {
                0 => "use https, or take the ports below 1024 from the users: docker run --sysctl net.ipv4.ip_unprivileged_port_start=1024".into(),
                _ => format!("use https or a port below {low}"),
            };
            return Err(wrong(format!("a build could listen there while the server is away, and be told the token: {instead}")));
        }
    }
    Ok(())
}

/// The folder for `--cache`, made if it is not there. One that belongs to somebody else is not given away.
fn kept_folder(path: PathBuf, user: Option<&User>) -> Result<PathBuf, CliErr> {
    let failed = |e: std::io::Error| CliErr::generic(format!("{}: {e}", path.display()));
    let made = std::fs::create_dir(&path);
    let real = path.canonicalize().map_err(failed)?;
    if let Some(user) = user {
        if made.is_ok() {
            chown(&real, Some(user.uid.as_raw()), Some(user.gid.as_raw())).map_err(failed)?;
        } else if real.metadata().map_err(failed)?.uid() != user.uid.as_raw() {
            return Err(CliErr::generic(format!("{} does not belong to {}", real.display(), user.name)));
        }
    }
    Ok(real)
}

/// The account of the build user and the lock on it, or the end of this program if it could reach one of the secrets.
fn check_build_user(name: &str, secrets: &[&Path], work: &Path) -> Result<(User, File), CliErr> {
    let no = |why: String| Err(CliErr::generic(why));
    let failed = |e: std::io::Error| CliErr::generic(format!("checking {name}: {e}"));
    if !geteuid().is_root() {
        return no("--build-user needs a runner that is started by root".into());
    }
    let Some(user) = User::from_name(name).map_err(|e| failed(e.into()))? else {
        return no(format!("there is no user {name}"));
    };
    if user.uid.is_root() {
        return no("root cannot be the build user".into());
    }
    // The kernel is asked, by a process of that user: the `test` of some distributions leaves out the further groups.
    let may = |how: AccessFlags, path: &Path, groups: &[Gid]| {
        let asked = CString::new(path.as_os_str().as_bytes()).map_err(|e| failed(e.into()))?;
        let mut ask = Command::new("access"); // never started, the process ends before
        become_user(&mut ask, &user, groups.into());
        let answer = move || {
            let code = match access(asked.as_c_str(), how) {
                Ok(()) => 0,
                Err(Errno::EACCES | Errno::EPERM | Errno::EROFS | Errno::ENOENT | Errno::ENOTDIR) => 1,
                Err(_) => 2,
            };
            // SAFETY: ends the child at once, without what the parent has registered for its own end.
            unsafe { libc::_exit(code) }
        };
        // SAFETY: runs in the child between fork and exec; two system calls, no memory is taken and no lock.
        unsafe { ask.pre_exec(answer) };
        let end = ask.status().map_err(failed)?;
        match end.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed(std::io::Error::other(format!("access to {}: {end}", path.display())))),
        }
    };
    for secret in secrets {
        if may(AccessFlags::R_OK, secret, &[])? || secret.metadata().map_err(failed)?.uid() == user.uid.as_raw() {
            return no(format!("{name} can read {}", secret.display()));
        }
    }
    // A build gets a home folder of its own, but ssh and others look up the one of the account.
    if user.dir.metadata().is_ok_and(|at| at.uid() == user.uid.as_raw()) || may(AccessFlags::W_OK, &user.dir, &[])? {
        let home = user.dir.display();
        return no(format!("{name} can change its home folder {home}, and so one build the next: chown root:root {home}; chmod 755 {home}"));
    }
    // With all groups of the account. A build has only the first of them, but who is in such a group is root.
    // `id` asks the directory service too, which a static program cannot.
    let no_answer = |why: String| failed(std::io::Error::other(format!("id -G {name}: {why}")));
    let ids = Command::new("id").args(["-G", name]).output().map_err(|e| no_answer(e.to_string()))?;
    let groups: Result<Vec<_>, _> = String::from_utf8_lossy(&ids.stdout).trim().split(' ').map(|id| id.parse().map(Gid::from_raw)).collect();
    let groups = match groups {
        Ok(groups) if ids.status.success() => groups,
        _ => return Err(no_answer(ids.status.to_string())),
    };
    for path in engine_sockets().map_err(failed)? {
        if may(AccessFlags::W_OK, path.as_ref(), &groups)? {
            return no(format!("{name} can use the container engine at {path}, and with it be root on this machine"));
        }
    }
    for folder in work.ancestors() {
        let at = folder.metadata().map_err(failed)?;
        let sticky = at.mode() & 0o1000 != 0;
        if at.uid() == user.uid.as_raw() || (may(AccessFlags::W_OK, folder, &[])? && !sticky) {
            return no(format!("{name} can change {}, choose another --work", folder.display()));
        }
    }
    if !may(AccessFlags::X_OK, work, &[])? {
        return no(format!("{name} cannot enter {}, choose another --work", work.display()));
    }
    let lock_dir = Path::new("/run/servegit-runner");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(lock_dir).map_err(failed)?;
    std::fs::set_permissions(lock_dir, std::fs::Permissions::from_mode(0o700)).map_err(failed)?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_dir.join(format!("build-user-{}.lock", user.uid)))
        .map_err(failed)?;
    if lock.try_lock().is_err() {
        return no(format!("{name} is the build user of another runner on this machine"));
    }
    if !left_behind(Some(user.uid)).is_empty() {
        return no(format!("{name} has running processes; a build user is for builds only, each of its processes gets killed"));
    }
    Ok((user, lock))
}

/// Root runs these with an address out of a file: behind `--` it is never an option.
pub fn ls_remote(url: &str) -> Vec<OsString> {
    words(&[&"git", &"ls-remote", &"-q", &"--", &url, &"HEAD"])
}

fn git_fetch(bare: &Path, url: &str, from: &str) -> Vec<OsString> {
    words(&[&"git", &"-C", &bare, &"fetch", &"-q", &"--no-tags", &"--", &url, &format!("+{from}:refs/job")])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_that_git_would_take_as_an_option_runs_nothing() {
        let folder = std::env::temp_dir().join(format!("servegit-address-{}", std::process::id()));
        let bare = folder.join("bare.git");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(Command::new("git").args(["init", "-q", "--bare"]).arg(&bare).status().unwrap().success());
        let ran = folder.join("ran");
        let touch = format!("touch {}", ran.display());
        for url in [format!("--upload-pack={touch};"), format!("ext::{touch}"), format!("ssh://-oProxyCommand={touch}/x")] {
            for argv in [ls_remote(&url), git_fetch(&bare, &url, "refs/heads/main")] {
                let end = Command::new(&argv[0]).args(&argv[1..]).current_dir(&folder).output().unwrap();
                assert!(!end.status.success() && !ran.exists(), "{argv:?}");
            }
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_program_that_failed_or_is_not_there_is_named_without_the_settings_it_got() {
        let end = output(Command::new("sh").args(["-c", "exit 3"]).env("GIT_CONFIG_GLOBAL", "/dev/null"));
        assert!(matches!(&end, Err(Stop::Fault(why)) if why == "sh -c exit 3: exit status: 3"), "{:?}", end.map_err(|e| match e {
            Stop::Fault(why) => why,
            _ => "another end".into(),
        }));
        let end = output(&mut Command::new("no-such-program"));
        assert!(matches!(&end, Err(Stop::Fault(why)) if why.starts_with("no-such-program: No such file")));
    }
}
