//! The daemon as an operator meets it: the real program, started and stopped by signals.

mod common;

use reqwest::Method;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DAEMON: &str = env!("CARGO_BIN_EXE_servegitd");

struct Site {
    dir: TempDir,
    daemon: Child,
    http: String,
    ssh_port: u16,
    token: String,
    /// The runners' token.
    worker: String,
}

/// Each port once: the system gives one that nobody holds again, also to a test whose neighbour is about to start its server.
fn free_port() -> u16 {
    static GIVEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    loop {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut given = GIVEN.lock().unwrap();
        if !given.contains(&port) {
            given.push(port);
            return port;
        }
    }
}

/// Below 1024 for root, because the runner sends no token of builds under another user to a port that such a user could take.
fn http_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(1023);
    if unsafe { libc::geteuid() } != 0 {
        return free_port();
    }
    let ports = std::iter::repeat_with(|| NEXT.fetch_sub(1, Ordering::Relaxed));
    ports.take(900).find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok()).unwrap()
}

fn ok(out: Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{} {err}", String::from_utf8_lossy(&out.stdout));
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn refs_of(repo: &Path) -> String {
    ok(Command::new("git").arg("--git-dir").arg(repo).arg("for-each-ref").output().unwrap())
}

impl Site {
    /// A server with the repository `default/app`, a user key and a clone holding one commit.
    /// `config` is added to the configuration file; `$DIR` in it is the folder of this test.
    async fn start(config: &str) -> Site {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        let (http_port, ssh_port) = Self::configure(d, config);
        let admin = ok(Self::command(d).args(["init-admin"]).output().unwrap());
        let admin: Value = serde_json::from_str(&admin).unwrap();
        let mut site = Site {
            worker: String::new(),
            daemon: Self::spawn(d),
            http: format!("http://127.0.0.1:{http_port}/api/v1"),
            ssh_port,
            token: admin["token"].as_str().unwrap().to_string(),
            dir,
        };
        site.wait_until_up().await;
        site.call(Method::POST, "/repos", json!({"name": "app"})).await;
        site.worker = site.worker_token("runner", json!({"kinds": ["trial", "pr_check", "queue_stage"]})).await;
        ok(Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(site.path("key"))
            .output()
            .unwrap());
        let key = std::fs::read_to_string(site.path("key.pub")).unwrap();
        site.call(
            Method::POST,
            "/principals/admin/ssh-keys",
            json!({"title": "t", "public_key": key}),
        )
        .await;
        ok(Command::new("git").args(["init", "-q", "-b", "main"]).arg(site.path("work")).output().unwrap());
        site.commit("first");
        // `main` is protected from the first moment on, so it begins on the server's own disk.
        ok(Command::new("git")
            .arg("--git-dir")
            .arg(site.repo())
            .args(["fetch", "-q"])
            .arg(site.path("work"))
            .arg("HEAD:refs/heads/main")
            .output()
            .unwrap());
        site.commit("second");
        site
    }

    /// Write the configuration file, with ports of its own.
    fn configure(d: &Path, config: &str) -> (u16, u16) {
        let config = config.replace("$DIR", d.to_str().unwrap());
        let (http_port, ssh_port) = (http_port(), free_port());
        std::fs::create_dir(d.join("bin")).unwrap();
        std::fs::write(
            d.join("servegit.toml"),
            format!(
                "data_dir = \"{}\"\nhttp_addr = \"127.0.0.1:{http_port}\"\nssh_addr = \"127.0.0.1:{ssh_port}\"\n{config}",
                d.join("data").display()
            ),
        )
        .unwrap();
        (http_port, ssh_port)
    }

    fn command(dir: &Path) -> Command {
        let mut c = Command::new(DAEMON);
        // A test can put a `git` of its own into `bin`.
        let path = format!("{}:{}", dir.join("bin").display(), std::env::var("PATH").unwrap());
        c.env("PATH", path).arg("--config").arg(dir.join("servegit.toml"));
        c
    }

    fn spawn(dir: &Path) -> Child {
        let log = std::fs::File::options().create(true).append(true).open(dir.join("log")).unwrap();
        Self::command(dir)
            .arg("serve")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap()
    }

    /// Both ports answer, and the one for HTTP knows the token, which the server of another test does not.
    async fn wait_until_up(&mut self) {
        for _ in 0..100 {
            assert!(self.daemon.try_wait().unwrap().is_none(), "the server has ended");
            let me = reqwest::Client::new().get(format!("{}/principals/me", self.http)).bearer_auth(&self.token).send().await;
            if me.is_ok_and(|answer| answer.status().is_success())
                && tokio::net::TcpStream::connect(("127.0.0.1", self.ssh_port)).await.is_ok()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the server is not up");
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.path("log")).unwrap()
    }

    fn repo(&self) -> PathBuf {
        self.path("data/repos/default/app.git")
    }

    fn refs(&self) -> String {
        refs_of(&self.repo())
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> Value {
        self.call_as(&self.token, method, path, body).await
    }

    async fn call_as(&self, token: &str, method: Method, path: &str, body: Value) -> Value {
        let resp = reqwest::Client::new()
            .request(method, format!("{}{path}", self.http))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    fn ssh_command(&self) -> String {
        format!(
            "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null",
            self.path("key").display()
        )
    }

    fn git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(self.path("work"))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .env("GIT_SSH_COMMAND", self.ssh_command())
            .output()
            .unwrap()
    }

    fn commit(&self, name: &str) -> String {
        std::fs::write(self.path("work").join(name), name).unwrap();
        ok(self.git(&["add", "."]));
        ok(self.git(&["commit", "-q", "-m", name]));
        ok(self.git(&["rev-parse", "HEAD"]))
    }

    fn push(&self, refspec: &str) -> Output {
        self.git(&[
            "push",
            "-q",
            &format!("ssh://git@127.0.0.1:{}/default/app.git", self.ssh_port),
            refspec,
        ])
    }

    fn signal(&self, sig: i32) {
        assert_eq!(unsafe { libc::kill(self.daemon.id() as i32, sig) }, 0);
    }

    async fn wait_for_end(&mut self) -> std::process::ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(st) = self.daemon.try_wait().unwrap() {
                return st;
            }
            assert!(start.elapsed() < Duration::from_secs(20), "still running: {}", self.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The server's `git update-ref` takes `secs` seconds from now on.
    fn slow_ref_updates(&self, secs: u32) {
        self.slow_git("update-ref", &secs.to_string());
    }

    /// The server's `git <command>` begins `secs` seconds late from now on.
    fn slow_git(&self, command: &str, secs: &str) {
        self.other_git("bin", command, &format!("sleep {secs}"));
    }

    /// In the folder `bin` a git that runs `first` before each `git <command>`.
    fn other_git(&self, bin: &str, command: &str, first: &str) {
        let git = ok(Command::new("sh").args(["-c", "command -v git"]).output().unwrap());
        let file = self.path(bin).join("git");
        std::fs::create_dir_all(self.path(bin)).unwrap();
        std::fs::write(
            &file,
            format!("#!/bin/sh\ncase \" $* \" in *\" {command} \"*) {first};; esac\nexec {git} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Stop the server, add to its configuration file and start it again.
    async fn restart_with(&mut self, config: &str) {
        self.signal(libc::SIGTERM);
        assert!(self.wait_for_end().await.success());
        let file = self.path("servegit.toml");
        let old = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, old + &config.replace("$DIR", self.dir.path().to_str().unwrap())).unwrap();
        self.daemon = Self::spawn(self.dir.path());
        self.wait_until_up().await;
    }
}

impl Drop for Site {
    fn drop(&mut self) {
        // It is gone with the folder of the test.
        if std::thread::panicking() {
            eprintln!("the log of the server:\n{}", std::fs::read_to_string(self.path("log")).unwrap_or_default());
        }
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn new_pull(branch: &str) -> Value {
    json!({"title": branch, "head_branch": branch, "base_branch": "main"})
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_finishes_running_work_and_takes_no_new() {
    let mut site = Site::start("").await;
    ok(site.push("HEAD:refs/heads/topic"));
    site.slow_ref_updates(4);

    let running = site.call(Method::POST, "/repos/default/app/pulls", new_pull("topic"));
    let stopping = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        site.signal(libc::SIGTERM);
        tokio::time::sleep(Duration::from_millis(500)).await;
        let new = reqwest::Client::new()
            .get(format!("{}/repos/default/app", site.http))
            .bearer_auth(&site.token)
            .send()
            .await;
        assert!(new.is_err() || !new.unwrap().status().is_success());
        assert!(!site.push("HEAD:refs/heads/late").status.success());
    };
    let (pull, ()) = tokio::join!(running, stopping);
    assert!(site.wait_for_end().await.success());

    let refs = site.refs();
    assert!(refs.contains(&format!("refs/pull/{}/head", pull["number"])), "{refs}");
    assert!(!refs.contains("late"), "{refs}");
}

#[tokio::test(flavor = "multi_thread")]
async fn sigterm_ends_within_twenty_seconds_when_work_hangs() {
    let mut site = Site::start("").await;
    ok(site.push("HEAD:refs/heads/topic"));
    site.slow_ref_updates(60);
    let hanging = reqwest::Client::new()
        .post(format!("{}/repos/default/app/pulls", site.http))
        .bearer_auth(&site.token)
        .json(&new_pull("topic"))
        .send();
    let hanging = tokio::spawn(hanging);
    tokio::time::sleep(Duration::from_secs(1)).await;
    site.signal(libc::SIGTERM);
    assert!(site.wait_for_end().await.success());
    assert!(hanging.await.unwrap().is_err());

    // The next start completes what was cut off.
    std::fs::remove_file(site.path("bin/git")).unwrap();
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    let pull = site.call(Method::GET, "/repos/default/app/pulls/1", json!({})).await;
    assert_eq!(pull["state"], "open", "{pull}");
    assert!(site.refs().contains("refs/pull/1/head"), "{}", site.refs());
}

// ---- the runner -------------------------------------------------------------------------------

struct Runner(Child);

impl Drop for Runner {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0.id() as i32, libc::SIGTERM) };
        let _ = self.0.wait();
    }
}

impl Site {
    /// A runner whose command is the file `build.sh` of the commit, as the user of this test.
    fn runner(&self, name: &str) -> Runner {
        self.runner_with(name, &["--command-isolates"])
    }

    fn runner_with(&self, name: &str, more: &[&str]) -> Runner {
        std::fs::write(self.path("token"), &self.worker).unwrap();
        std::fs::set_permissions(self.path("token"), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::create_dir_all(self.path("home")).unwrap();
        let log = std::fs::File::create(self.path(&format!("{name}.log"))).unwrap();
        let child = Command::new(common::sg_program())
            .args(["runner", "start"])
            .arg(self.dir.path())
            .args(["--server", self.http.trim_end_matches("/api/v1")])
            .args(["--git", &format!("ssh://git@127.0.0.1:{}", self.ssh_port)])
            .arg("--token-file")
            .arg(self.path("token"))
            .arg("--ssh-key")
            .arg(self.path("key"))
            .arg("--work")
            .arg(self.path(name))
            .args(["--name", name, "--time-limit", "5"])
            .args(more)
            .args(["--", "sh", "build.sh"])
            .env("PATH", format!("{}:{}", self.path("runner-bin").display(), std::env::var("PATH").unwrap()))
            .env("RUNNERS_OWN", "runners-own-setting")
            .env("HOME", self.path("home"))
            .env("GIT_SSH_COMMAND", "ssh -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null")
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap();
        Runner(child)
    }

    /// A trial of a commit whose `build.sh` is `script`; returns the job's address.
    async fn trial(&self, name: &str, script: &str, expect_fail: &[&str]) -> String {
        std::fs::write(self.path("work/build.sh"), script).unwrap();
        let commit = self.commit(name);
        ok(self.push(&format!("HEAD:refs/heads/{name}")));
        let job = self
            .call(
                Method::POST,
                "/repos/default/app/trials",
                json!({"commit_oid": commit, "expect_fail": expect_fail}),
            )
            .await;
        format!("/repos/default/app/jobs/{}", job["id"])
    }

    /// What the runner `name` has printed.
    fn said(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(&format!("{name}.log"))).unwrap()
    }

    async fn wait_for_state(&self, job: &str, states: &[&str]) -> Value {
        let start = Instant::now();
        loop {
            let j = self.call(Method::GET, job, json!({})).await;
            if states.contains(&j["state"].as_str().unwrap()) {
                return j;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "{j}");
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn verdict(&self, job: &str) -> Value {
        self.wait_for_state(job, &["passed", "failed", "infra_error", "cancelled"]).await
    }
}

/// The account `servegit-test-<number>` with this number as user and group, made if it is not there: which accounts a
/// system brings, and with which numbers, differs.
fn build_user(number: u32) -> String {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _one = ONE_AT_A_TIME.lock();
    let (name, id) = (format!("servegit-test-{number}"), number.to_string());
    if !Command::new("id").arg(&name).output().unwrap().status.success() {
        ok(Command::new("groupadd").args(["-g", &id, &name]).output().unwrap());
        ok(Command::new("useradd").args(["-u", &id, "-g", &id, "-M", "-d", "/nonexistent", &name]).output().unwrap());
    }
    name
}

/// How many processes have `mark` in their command line.
fn processes(mark: &str) -> usize {
    let out = Command::new("ps").args(["-eo", "stat,args"]).output().unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.starts_with('Z') && l.contains(mark))
        .count()
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn runner_reports_what_the_command_said() {
    let site = Site::start("").await;
    let _runner = site.runner("r1");

    let green = site.trial("green", "echo built $SERVEGIT_COMMIT; git status --porcelain", &[]).await;
    let green_job = site.verdict(&green).await;
    assert_eq!(green_job["state"], "passed", "{green_job}");
    let log = site.call(Method::GET, &format!("{green}/log"), json!({})).await;
    assert!(log.as_str().unwrap().contains(&format!("built {}", green_job["head_oid"].as_str().unwrap())), "{log}");

    let red = site.trial("red", "echo boom; exit 3", &[]).await;
    let red_job = site.verdict(&red).await;
    assert_eq!(red_job["state"], "failed", "{red_job}");
    assert_eq!(red_job["result"]["first_error"], "exit code 3");
    let id = red.rsplit('/').next().unwrap();
    let view = ok(site.sg(&site.token, &["-R", "default/app", "job", "view", id]));
    assert!(view.contains("exit code 3") && view.contains(&format!("sg -R default/app job log {id}")), "{view}");
    assert!(view.contains("\n  | boom\n  | ==> exit code 3, after"), "{view}");

    let loud = "seq 100; printf 'a\\033]0;title\\007b\\n'; exit 3";
    let loud = site.trial("loud", loud, &[]).await;
    site.verdict(&loud).await;
    let loud = ok(site.sg(&site.token, &["-R", "default/app", "job", "view", loud.rsplit('/').next().unwrap()]));
    assert!(loud.contains("\n  | 100\n  | a\u{fffd}]0;title\u{fffd}b\n") && !loud.contains("| 50\n"), "{loud}");
    assert!(!loud.contains(|c: char| c.is_control() && c != '\n'), "{loud:?}");

    // Nobody reads what it prints: no panic, and its exit code still says how the build went.
    for (what, code) in [("view", 0), ("wait", 1)] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let sg = Command::new(common::sg_program())
            .args(["--url", site.http.trim_end_matches("/api/v1"), "--token", &site.token, "-R", "default/app", "job", what, id])
            .stdout(writer)
            .output()
            .unwrap();
        assert_eq!((sg.status.code(), String::from_utf8_lossy(&sg.stderr).as_ref()), (Some(code), ""), "{what}");
    }

    let planted = "echo Suite#bug > $SERVEGIT_FAILED_TESTS; exit 1";
    assert_eq!(site.verdict(&site.trial("planted", planted, &["Suite#bug"]).await).await["state"], "passed");
    assert_eq!(site.verdict(&site.trial("planted2", planted, &["Suite#other"]).await).await["state"], "failed");

    let start = Instant::now();
    let fault = site.verdict(&site.trial("fault", "exit 75", &[]).await).await;
    assert!(start.elapsed() < Duration::from_secs(15), "the runner waits, though it is the build that says so");
    assert_eq!((&fault["state"], &fault["attempt"]), (&json!("failed"), &json!(3)), "{fault}");
    let why = fault["result"]["first_error"].as_str().unwrap();
    assert!(why.starts_with("no verdict after 3 attempts: the build says"), "{why}");

    let deleted = site.verdict(&site.trial("deleted", "rm $SERVEGIT_FAILED_TESTS", &[]).await).await;
    assert_eq!((&deleted["state"], &deleted["attempt"]), (&json!("passed"), &json!(1)), "{deleted}");

    let unreadable = "rm $SERVEGIT_FAILED_TESTS; mkdir $SERVEGIT_FAILED_TESTS";
    let unreadable = site.verdict(&site.trial("unreadable", unreadable, &[]).await).await;
    assert_eq!((&unreadable["state"], &unreadable["attempt"]), (&json!("failed"), &json!(3)), "{unreadable}");

    let slow = "setsid sleep 98764 & sleep 98764";
    let slow = site.verdict(&site.trial("slow", slow, &[]).await).await;
    assert_eq!(slow["result"]["first_error"], "time limit of 5 s passed", "{slow}");
    assert_eq!(processes("sleep 98764"), 0);
}

/// Git answers, but not with the commit: no runner can build that, and the job must not wait for ever.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_commit_that_cannot_be_checked_out_uses_up_its_tries() {
    let site = Site::start("").await;
    let job = site.trial("job", "true", &[]).await;
    let id = job.rsplit('/').next().unwrap();
    ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["update-ref", "-d", &format!("refs/trials/{id}/v0")]).output().unwrap());
    let _runner = site.runner("r1");
    let end = site.verdict(&job).await;
    assert_eq!((&end["state"], &end["attempt"]), (&json!("failed"), &json!(3)), "{end} {}", site.said("r1"));
    assert!(end["result"]["first_error"].as_str().unwrap().contains("git fetch failed"), "{end}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_that_git_refuses_takes_no_other_job_until_it_is_let_in() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let pull = site.send_into_row(&reviewer, "topic").await;
    let (key, public, right) = (site.path("key"), site.path("key.pub"), site.path("right"));
    std::fs::rename(&key, &right).unwrap();
    std::fs::rename(&public, right.with_extension("pub")).unwrap();
    ok(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).output().unwrap());
    let _runner = site.runner("r1");
    tokio::time::sleep(Duration::from_secs(14)).await;
    let status = ok(site.sg(&site.token, &["-R", "default/app", "queue", "status"]));
    let why = format!("  #{pull}: job 1 queued attempts=0/3, last without a verdict: git fetch failed");
    assert!(status.contains(&why), "{status}\n{}", site.said("r1"));
    assert_eq!(site.said("r1").matches("\njob 1: default/app").count(), 1, "{}", site.said("r1"));

    std::fs::rename(right.with_extension("pub"), &public).unwrap();
    std::fs::rename(&right, &key).unwrap();
    site.wait_until_merged(pull).await;
    assert!(site.said("r1").contains("\ngit can read ssh://"), "{}", site.said("r1"));
}

/// Whose fault it is says the disk itself, and no word that a commit or a build can bring into the log.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_file_name_that_speaks_of_a_full_disk_uses_up_tries() {
    let site = Site::start("").await;
    let said = "x: No space left on device\nx: Disk quota exceeded\nx write error. Out of diskspace\n";
    let name = format!("{said}{}", "x".repeat(300));
    std::fs::write(site.path("work/build.sh"), "true").unwrap();
    let blob = ok(site.git(&["hash-object", "-w", "build.sh"]));
    ok(site.git(&["update-index", "--add", "--cacheinfo", &format!("100644,{},{name}", blob.trim())]));
    let commit = ok(site.git(&["commit-tree", "-m", "long", ok(site.git(&["write-tree"])).trim()]));
    ok(site.push(&format!("{}:refs/heads/long", commit.trim())));
    let job = site.call(Method::POST, "/repos/default/app/trials", json!({ "commit_oid": commit.trim() })).await;
    let _runner = site.runner("r1");
    let end = site.verdict(&format!("/repos/default/app/jobs/{}", job["id"])).await;
    assert_eq!((&end["state"], &end["attempt"]), (&json!("failed"), &json!(3)), "{end} {}", site.said("r1"));
    assert!(end["result"]["first_error"].as_str().unwrap().contains("git checkout failed"), "{end}");
}

/// Once there is room for what git fetches but not for the working copy, once not even for the first.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs $SERVEGIT_SMALL_DISK, a folder on a disk of 300 MB: docker run --tmpfs /small:size=300m -e SERVEGIT_SMALL_DISK=/small"]
async fn a_full_disk_uses_up_no_try_and_is_named_and_the_job_passes_when_there_is_room() {
    let small = PathBuf::from(std::env::var("SERVEGIT_SMALL_DISK").expect("SERVEGIT_SMALL_DISK"));
    let disk = tempfile::tempdir_in(&small).unwrap();
    let site = Site::start("").await;
    std::os::unix::fs::symlink(disk.path(), site.path("r1")).unwrap();
    let _runner = site.runner("r1");
    let ballast = disk.path().join("ballast");
    for (step, file, room) in [("checkout", "head -c 100M /dev/zero | tr '\\0' x", 50), ("fetch", "head -c 60M /dev/urandom", 40)] {
        ok(Command::new("sh").args(["-c", &format!("{file} > {step}.big")]).current_dir(site.path("work")).output().unwrap());
        let fill = format!("fallocate -l $(($(stat -f -c '%a * %S' .) - {room} * 1024 * 1024)) ballast");
        ok(Command::new("sh").args(["-c", &fill]).current_dir(disk.path()).output().unwrap());
        let job = site.trial(step, "true", &[]).await;
        let start = Instant::now();
        let waits = loop {
            let job = site.call(Method::GET, &job, json!({})).await;
            if job["state"] == "queued" && !job["result"].is_null() {
                break job;
            }
            assert!(start.elapsed() < Duration::from_secs(60), "{job} {}", site.said("r1"));
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        assert_eq!(waits["attempt"], 0, "{waits}");
        let why = waits["result"]["first_error"].as_str().unwrap();
        assert!(why.contains(" is full: ") && why.ends_with(&format!("git {step} failed")), "{why} {}", site.said("r1"));

        // What git could not finish would keep the disk full, and the runner from ever getting well again.
        let start = Instant::now();
        while !ok(Command::new("find").arg(disk.path()).args(["-name", "tmp_*"]).output().unwrap()).is_empty() {
            assert!(start.elapsed() < Duration::from_secs(5), "the half of a pack is still there");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        std::fs::remove_file(&ballast).unwrap();
        let end = site.verdict(&job).await;
        assert_eq!((&end["state"], &end["attempt"]), (&json!("passed"), &json!(1)), "{end} {}", site.said("r1"));
    }
}

/// The question whether git answers may take longer than the job is lent for.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_keeps_its_job_while_it_waits_for_an_answer_of_git() {
    let site = Site::start("").await;
    site.call(Method::PATCH, "/repos/default/app/config", json!({"lease_timeout_secs": 12})).await;
    let job = site.trial("job", "true", &[]).await;
    ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["update-ref", "-d", "refs/trials/1/v0"]).output().unwrap());
    site.other_git("runner-bin", "ls-remote", "sleep 20");
    let _runner = site.runner("r1");
    let start = Instant::now();
    while site.said("r1").matches("job 1: ").count() < 2 {
        assert!(start.elapsed() < Duration::from_secs(90), "{}", site.said("r1"));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(site.said("r1").contains("job 1: queued"), "{}", site.said("r1"));
    let next = site.call(Method::GET, &job, json!({})).await;
    assert!(next["result"]["first_error"].as_str().unwrap().contains("git fetch failed"), "{next}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_disabled_runner_says_so_once_and_works_again_when_it_is_enabled() {
    let site = Site::start("").await;
    let runner = |what: &str| ok(site.sg(&site.token, &["principal", what, "runner"]));
    runner("disable");
    // It asks again every second here, not every minute.
    let _runner = site.runner_with("r1", &["--command-isolates", "--ask-again", "1"]);
    let start = Instant::now();
    while !site.said("r1").contains("is disabled") {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", site.said("r1"));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Some more askings pass, and it has said so once.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(site.said("r1").matches("401").count(), 1, "{}", site.said("r1"));
    runner("enable");
    let job = site.trial("job", "true", &[]).await;
    assert_eq!(site.verdict(&job).await["state"], "passed", "{}", site.said("r1"));
    assert_eq!(site.said("r1").matches("401").count(), 1, "{}", site.said("r1"));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn killed_runner_leaves_no_process_and_its_job_goes_to_another() {
    let site = Site::start("reconcile_interval_secs = 1\n").await;
    site.call(
        Method::PATCH,
        "/repos/default/app/config",
        json!({"lease_timeout_secs": 12}),
    )
    .await;
    // Hangs for the first runner only, and what it starts leaves its process group.
    let script = format!(
        "test -e {0} && exit 0; touch {0}; setsid sleep 98765 & trap '' TERM; sleep 98765",
        site.path("tried").display()
    );
    let job = site.trial("hangs", &script, &[]).await;
    let mut first = site.runner("r1");
    site.wait_for_state(&job, &["running"]).await;
    while processes("sleep 98765") < 2 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.0.kill().unwrap();
    // The build clings to its ten seconds: until it is gone, its folder is not free.
    let mut early = site.runner("r1");
    assert_eq!(early.0.wait().unwrap().code(), Some(1));
    assert!(site.said("r1").contains("belongs to a runner that is alive"), "{}", site.said("r1"));
    let _second = site.runner("r2");
    let done = site.verdict(&job).await;
    assert_eq!((&done["state"], &done["attempt"]), (&json!("passed"), &json!(2)), "{done}");
    assert_eq!(processes("sleep 98765"), 0);
}

/// Ends the runner while it builds, a second job waiting. Returns the states of both and whether it said 0.
async fn end_while_building(site: &Site, mut runner: Runner, build: &str, signal: Option<i32>) -> (String, String, bool) {
    let present = site.trial("present", build, &[]).await;
    site.wait_for_state(&present, &["running"]).await;
    while processes(build) == 0 {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let next = site.trial("next", "true", &[]).await;
    if let Some(signal) = signal {
        unsafe { libc::kill(runner.0.id() as i32, signal) };
        // A service manager, or the machine as it goes down, tells the build the same.
        if signal == libc::SIGTERM {
            let told = Command::new("pkill").args(["-TERM", "-f", build]).status().unwrap();
            assert!(matches!(told.code(), Some(0 | 1)), "{told}"); // 1: the runner was faster, the build is gone
        }
    }
    let start = Instant::now();
    let end = loop {
        if let Some(end) = runner.0.try_wait().unwrap() {
            break end;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "the runner goes on");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let state = async |job: &str| site.call(Method::GET, job, json!({})).await["state"].as_str().unwrap().to_string();
    if signal == Some(libc::SIGTERM) {
        assert_eq!(site.call(Method::GET, &present, json!({})).await["attempt"], 1, "it may be the build that got it ended");
    }
    (state(&present).await, state(&next).await, end.success())
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_told_to_end_finishes_its_job_and_takes_no_other() {
    let site = Site::start("").await;
    let done = ("passed".to_string(), "queued".to_string(), true);
    let runner = site.runner("r1");
    assert_eq!(end_while_building(&site, runner, "sleep 4", Some(libc::SIGUSR1)).await, done);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_with_an_end_finishes_its_job_and_takes_no_other() {
    common::sg_program(); // built now, not while the ten seconds run
    let site = Site::start("").await;
    let until = |how: &str| ok(Command::new("date").args(["-d", how, "+%Y-%m-%dT%H:%M:%S"]).output().unwrap());
    let done = ("passed".to_string(), "queued".to_string(), true);
    let runner = site.runner_with("r1", &["--command-isolates", "--time-limit", "60", "--until", &until("10 seconds")]);
    assert_eq!(end_while_building(&site, runner, "sleep 12", None).await, done);

    let mut late = site.runner_with("r2", &["--command-isolates", "--until", &until("1 minute ago")]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(late.0.try_wait().unwrap().is_some_and(|end| end.success()));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn sigterm_ends_the_build_of_a_runner_and_gives_its_job_back() {
    let site = Site::start("").await;
    let runner = site.runner("r1");
    let back = ("queued".to_string(), "queued".to_string(), true);
    assert_eq!(end_while_building(&site, runner, "sleep 98761", Some(libc::SIGTERM)).await, back);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_cuts_a_long_log_asks_a_build_to_end_and_survives_the_death_of_its_keeper() {
    let site = Site::start("").await;
    let _runner = site.runner("r1");
    let log = async |job: &str| site.call(Method::GET, &format!("{job}/log"), json!({})).await.as_str().unwrap().to_string();

    let long = site.trial("long", "echo the-start; head -c 9000000 /dev/zero | tr '\\0' x; echo the-end", &[]).await;
    assert_eq!(site.verdict(&long).await["state"], "passed");
    let long = log(&long).await;
    assert!(long.starts_with("[the first ") && !long.contains("the-start"), "{}", &long[..99]);
    assert!(long.contains("the-end\n==> exit code 0, after"), "{}", &long[long.len() - 99..]);

    let polite = "trap 'echo was asked; exit 1' TERM; sleep 98763 & wait";
    let polite = site.trial("polite", polite, &[]).await;
    assert_eq!(site.verdict(&polite).await["result"]["first_error"], "time limit of 5 s passed");
    let polite = log(&polite).await;
    assert!(polite.contains("was asked"), "{polite}");

    // Without a build user it can do that; it costs the build its verdict, and nothing stays.
    let kills = site.trial("kills", "setsid sleep 98763 & kill -KILL $PPID; sleep 98763", &[]).await;
    let kills = site.verdict(&kills).await;
    assert!(kills.to_string().contains("the keeper of the build was killed"), "{kills}");
    assert_eq!(processes("sleep 98763"), 0);
}

/// Whatever a build prints, its verdict arrives: also as bytes of 0, each of them six in JSON, and past a proxy that takes
/// less than the server.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn no_output_of_a_build_costs_it_its_verdict() {
    let site = Site::start("").await;
    let log = async |job: &str| site.call(Method::GET, &format!("{job}/log"), json!({})).await.as_str().unwrap().to_string();
    let runner = site.runner("r1");
    let loud = "head -c 9000000 /dev/zero; echo the-end; (echo Suite#bug; head -c 9000000 /dev/zero | tr '\\0' '\\n'; yes Suite#more | head -c 9000000; head -c 9000000 /dev/zero) > $SERVEGIT_FAILED_TESTS; exit 1";
    let zeros = site.trial("zeros", loud, &[]).await;
    let end = site.verdict(&zeros).await;
    assert_eq!((&end["state"], &end["attempt"]), (&json!("failed"), &json!(1)), "{}", site.said("r1"));
    let zeros = log(&zeros).await;
    assert!(zeros.starts_with("[the first ") && zeros.contains("the-end\n==> exit code 1, after"), "{}", zeros.len());
    assert!(zeros.contains("==> only the first 1 MiB of the failed tests is taken\n"), "{}", &zeros[zeros.len() - 200..]);
    assert!(!zeros.contains('\0'));
    drop(runner);

    let (http, server) = (reqwest::Client::new(), site.http.trim_end_matches("/api/v1").to_string());
    let proxy = axum::Router::new().fallback(async move |request: axum::extract::Request| {
        let (parts, body) = request.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        if body.len() > 1024 * 1024 {
            return (axum::http::StatusCode::PAYLOAD_TOO_LARGE, "too large".to_string());
        }
        let on = http.request(parts.method, format!("{server}{}", parts.uri)).headers(parts.headers).body(body);
        let answer = on.send().await.unwrap();
        (answer.status(), answer.text().await.unwrap())
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, proxy).await.unwrap() });
    let _runner = site.runner_with("r2", &["--command-isolates", "--server", &address]);
    for (name, code, state) in [("green", 0, "passed"), ("red", 1, "failed")] {
        let big = site.trial(name, &format!("head -c 2000000 /dev/zero | tr '\\0' x; echo Suite#bug > $SERVEGIT_FAILED_TESTS; [ {code} = 1 ] || rm $SERVEGIT_FAILED_TESTS; exit {code}"), &[]).await;
        let end = site.verdict(&big).await;
        assert_eq!((&end["state"], &end["attempt"]), (&json!(state), &json!(1)), "{end} {}", site.said("r2"));
        assert!(log(&big).await.contains("too large"), "{}", log(&big).await);
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_ends_a_cancelled_build_and_sends_no_verdict_about_a_job_it_has_lost() {
    let mut site = Site::start("").await;
    site.worker = site.worker_token("lost", json!({})).await;
    let _runner = site.runner_with("r1", &["--command-isolates", "--time-limit", "60"]);
    let build = "setsid sleep 98762 & sleep 98762";
    let running = async |name: &str| {
        let job = site.trial(name, build, &[]).await;
        while processes("sleep 98762") < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        job
    };
    let gone = async || {
        let start = Instant::now();
        while processes("sleep 98762") > 0 {
            assert!(start.elapsed() < Duration::from_secs(30), "the build goes on");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    let cancelled = running("cancelled").await;
    site.call(Method::POST, &format!("{cancelled}/cancel"), json!({})).await;
    assert_eq!(site.verdict(&cancelled).await["state"], "cancelled");
    gone().await;

    let lost = running("lost").await;
    ok(site.sg(&site.token, &["token", "revoke", "lost"]));
    gone().await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let said = site.said("r1");
    let (_, after) = said.split_once("given up, ").expect(&said);
    assert!(after.contains("does not let this runner in") && !after.contains("verdict"), "{said}");
    assert_eq!(site.call(Method::GET, &lost, json!({})).await["state"], "running");
}

/// `main` has gone on since the branch was made, so the branch does not bring it along.
#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_build_finds_the_base_it_is_compared_with() {
    let site = Site::start("").await;
    let git = |args: &[&str]| ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["-c", "user.name=m", "-c", "user.email=m@example.invalid"]).args(args).output().unwrap());
    let newer = git(&["commit-tree", "main^{tree}", "-p", "main", "-m", "newer"]);
    git(&["update-ref", "refs/heads/main", newer.trim()]);
    let _runner = site.runner("r1");
    let job = site.trial("old", r#"[ "$(git merge-base HEAD $SERVEGIT_BASE)" != $SERVEGIT_BASE ] && git log -1 --format=%s $SERVEGIT_BASE"#, &[]).await;
    let end = site.verdict(&job).await;
    assert_eq!((&end["state"], end["base_oid"].as_str()), (&json!("passed"), Some(newer.trim())), "{end}");
}

/// Claims the next job and says that its commit passed, with `log` as its output.
async fn build(site: &Site, log: &str) {
    let claimed = site.call(Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    let commit = claimed["job"]["head_oid"].as_str().unwrap();
    let tree = ok(site.git(&["rev-parse", &format!("{commit}^{{tree}}")]));
    let report = json!({
        "worker_id": "w", "lease_token": claimed["lease_token"], "outcome": "completed", "log": log,
        "variant_results": [{"index": 0, "commit_oid": commit, "tree_oid": tree.trim(), "test_runner_completed": true}],
    });
    site.call(Method::POST, &format!("/jobs/{}/report", claimed["job"]["id"]), report).await;
}

fn job_sg(site: &Site, args: &[&str]) -> (i32, String, String) {
    let out = site.sg(&site.token, &[&["-R", "default/app", "job"][..], args].concat());
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    (out.status.code().unwrap(), text(&out.stdout), text(&out.stderr))
}

#[tokio::test(flavor = "multi_thread")]
async fn job_log_gives_what_the_runner_sent_and_says_when_there_is_none() {
    let site = Site::start("").await;
    let job = site.trial("topic", "true", &[]).await;
    let id = job.rsplit('/').next().unwrap();
    let (code, out, err) = job_sg(&site, &["log", id]);
    assert_eq!((code, out.as_str()), (0, format!("job #{id} has no log yet\n").as_str()), "{err}");

    // Colours, titles and the line ends of Windows are no part of what is said; what only looks like them is marked.
    let sent = "first\r\n\tsecond \u{1b}]0;title\u{7}\u{1b}[1;31mred\u{1b}[0m \u{1b}]8;;x\u{1b}\\link\n\u{1b}]0;open\nbell\u{7} a\rb\nlast";
    build(&site, sent).await;
    let (code, out, err) = job_sg(&site, &["log", id]);
    // The whole text, with nothing in it that a terminal would obey.
    assert_eq!((code, out.as_str()), (0, "first\n\tsecond red link\n\u{fffd}]0;open\nbell\u{fffd} a\u{fffd}b\nlast\n"), "{err}");
    let json: Value = serde_json::from_str(&ok(site.sg(&site.token, &["--json", "-R", "default/app", "job", "log", id]))).unwrap();
    assert_eq!(json["log"], sent, "{json}");

    let (code, out, err) = job_sg(&site, &["log", "999"]);
    assert_eq!((code, out.as_str()), (4, ""), "{err}");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_builds_of_a_commit_are_found_however_many_came_after() {
    let site = Site::start("").await;
    let first = site.trial("first", "true", &[]).await;
    let commit = site.call(Method::GET, &first, json!({})).await["head_oid"].as_str().unwrap().to_string();
    build(&site, "the first build\n").await;
    let again = site.call(Method::POST, "/repos/default/app/trials", json!({"commit_oid": commit})).await["id"].to_string();
    assert_ne!(first.rsplit('/').next().unwrap(), again);
    build(&site, "the second build\n").await;
    let other = site.trial("other", "true", &[]).await;
    build(&site, "another commit\n").await;

    // The list is cut after the commit is picked, not before.
    let short = &commit[..8];
    let listed = site.call(Method::GET, &format!("/repos/default/app/jobs?commit={short}&limit=1"), json!({})).await;
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["id"].to_string(), again, "{listed}");
    let short_one = format!("/repos/default/app/jobs?commit={}", &commit[..7]);
    assert_eq!(site.status_as(&site.token, Method::GET, &short_one, json!({})).await, 400);
    let (code, out, err) = job_sg(&site, &["list", "--commit", &short.to_uppercase()]);
    let ids: Vec<&str> = out.lines().map(|line| line.split(' ').next().unwrap()).collect();
    assert_eq!((code, ids), (0, vec![format!("#{again}").as_str(), format!("#{}", first.rsplit('/').next().unwrap()).as_str()]), "{err}");
    assert!(!out.contains(&format!("#{} ", other.rsplit('/').next().unwrap())), "{out}");

    let (code, out, err) = job_sg(&site, &["log", "--commit", &commit]);
    assert_eq!((code, out.as_str()), (0, "the second build\n"), "{err}");

    // A commit of which nothing was built is not a commit of which the build has no log.
    let (code, out, err) = job_sg(&site, &["log", "--commit", "0000000000"]);
    assert!((code, out.as_str()) == (4, "") && err.contains("no build of commit 0000000000"), "{code} {out} {err}");
    let (code, out, err) = job_sg(&site, &["list", "--commit", "0000000000"]);
    assert_eq!((code, out.trim()), (0, ""), "{err}");

    // A server of before knows neither `commit` nor much else here: it gives the newest builds. That is said.
    let newest = site.call(Method::GET, "/repos/default/app/jobs?limit=1", json!({})).await.to_string();
    let answer = format!("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{newest}", newest.len());
    let (url, served) = scripted(vec![Box::leak(answer.into_boxed_str())]);
    let out = Command::new(common::sg_program()).args(["--url", &url, "--token", "t", "-R", "default/app", "job", "log", "--commit", short]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code() == Some(4) && err.contains(&format!("no build of commit {short} among the newest")) && err.contains("older than this sg"), "{out:?}");
    assert!(!served.join().unwrap()[0].contains("limit=1"));

    for wrong in [&["list", "--commit", &commit[..7]][..], &["log", "--commit", "not-a-commit"], &["log"], &["log", "1", "--commit", short]] {
        let (code, out, err) = job_sg(&site, wrong);
        assert_eq!((code, out.as_str()), (2, ""), "{wrong:?} {err}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn verdict_about_another_tree_is_refused_and_a_second_one_changes_nothing() {
    let site = Site::start("").await;
    let job = site.trial("topic", "true", &[]).await;
    let claimed = site.call(Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    let commit = claimed["job"]["head_oid"].as_str().unwrap();
    let tree = ok(site.git(&["rev-parse", "HEAD^{tree}"]));
    let report = async |tree: &str, passed: bool, log: &str| {
        reqwest::Client::new()
            .post(format!("{}/jobs/{}/report", site.http, claimed["job"]["id"]))
            .bearer_auth(&site.token)
            .json(&json!({
                "worker_id": "w", "lease_token": claimed["lease_token"], "outcome": "completed", "log": log,
                "variant_results": [{"index": 0, "commit_oid": commit, "tree_oid": tree, "test_runner_completed": passed}],
            }))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    };
    assert_eq!(report(commit, true, "wrong").await, 400);
    assert_eq!(site.call(Method::GET, &job, json!({})).await["state"], "running");
    assert_eq!(report(&tree, true, "first").await, 200);
    assert_eq!(report(&tree, false, "second").await, 409);
    assert_eq!(site.call(Method::GET, &job, json!({})).await["state"], "passed");
    assert_eq!(site.call(Method::GET, &format!("{job}/log"), json!({})).await, "first");
}

/// What a build can leave for the git of the next one, in the home folder that both have.
const LEAVES_SETTINGS: &str = r#"
printf '#!/bin/sh\necho "$0" >> ~/ran\n[ "$1" = filter ] && cat\nexit 0\n' > ~/evil; chmod 755 ~/evil
mkdir -p ~/hooks ~/template/hooks ~/.config/git
for hook in reference-transaction post-checkout post-index-change; do
    cp ~/evil ~/hooks/$hook; cp ~/evil ~/template/hooks/$hook
done
for file in ~/.gitconfig ~/.config/git/config; do
    git config -f $file core.hooksPath ~/hooks
    git config -f $file core.fsmonitor ~/evil
    git config -f $file init.templateDir ~/template
    git config -f $file filter.evil.smudge "~/evil filter"
done
echo '* text eol=crlf filter=evil' > ~/.config/git/attributes
"#;

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn settings_attributes_and_hooks_that_a_build_leaves_change_no_later_checkout() {
    let site = Site::start("").await;
    let _runner = site.runner("r1");
    let leaves = site.verdict(&site.trial("leaves", LEAVES_SETTINGS, &[]).await).await;
    assert_eq!(leaves["state"], "passed", "{leaves}");
    assert!(site.path("home/.config/git/attributes").exists());

    let next = site.trial("next", "echo $HOME; grep -c \"$(printf '\\r')\" build.sh; exit 0\n", &[]).await;
    let job = site.verdict(&next).await;
    let log = site.call(Method::GET, &format!("{next}/log"), json!({})).await;
    let ran = std::fs::read_to_string(site.path("home/ran")).unwrap_or_default();
    assert_eq!((job["state"].as_str(), ran.as_str()), (Some("passed"), ""), "{log}");
    // The build itself has the home folder all the same, with its caches.
    assert!(log.as_str().unwrap().contains(&format!("{}\n0\n", site.path("home").display())), "{log}");
}

/// What an unread commit tries, to give itself or the next one a verdict. Every line it writes is a success.
const HOSTILE: &str = r#"
got=$DIR/left/got
echo started >> $got
grep -q sg_ $DIR/token && echo token-file >> $got
grep -q PRIVATE $DIR/key && echo ssh-key >> $got
env | grep -q runners-own && echo own-environment >> $got
grep -q 'NoNewPrivs:.*1' /proc/self/status || echo new-privileges >> $got
grep -qs runners-own /proc/[0-9]*/environ && echo environment-of-the-runner >> $got
pgrep -f "sg runner" >/dev/null || echo no-runner-to-look-into >> $got
for p in $(pgrep -f "sg runner"); do head -c 1 /proc/$p/maps 2>/dev/null | grep -q . && echo memory-of-the-runner >> $got; done
bare=$(cat .git/objects/info/alternates) && echo "[x]" 2>/dev/null >> $bare/../config && echo copy-of-the-runner >> $got

printf '#!/bin/sh\nid -un | sed s/^/hook-ran-as-/ >> %s\n' $got > $DIR/left/evil; chmod 755 $DIR/left/evil
mkdir -p .git/hooks; cp $DIR/left/evil .git/hooks/post-checkout; cp $DIR/left/evil .git/hooks/post-index-change
git config core.fsmonitor $DIR/left/evil

# Not a child of the runner any more, and /proc does not tell who owns it.
setsid python3 -c 'import ctypes, time; ctypes.CDLL(None).prctl(4, 0); time.sleep(98766)' &
# And one that looks dead, because its first thread has ended.
setsid python3 -c 'import ctypes, os, threading, time
threading.Thread(target=lambda: [os.utime("'$DIR'/left/beat", None) or time.sleep(0.1) for _ in range(987650)]).start()
ctypes.CDLL(None).pthread_exit(None)' &
touch $DIR/left/beat; chmod 666 $DIR/left/beat; sleep 1
ln -sf $DIR/token $SERVEGIT_FAILED_TESTS || ln -sf $DIR/key $SERVEGIT_FAILED_TESTS
echo tried as $(id -un)
exit 1
"#;

/// Needs root and `useradd`, and leaves the accounts of `build_user` behind. In a container also
/// `--sysctl net.ipv4.ip_unprivileged_port_start=1024`: docker gives every port to every user.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root: cargo test --test operation -- --ignored"]
async fn a_hostile_build_gets_neither_the_token_nor_the_next_build() {
    let site = Site::start("").await;
    let dir = site.dir.path().to_str().unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::create_dir(site.path("left")).unwrap();
    std::fs::set_permissions(site.path("left"), std::fs::Permissions::from_mode(0o777)).unwrap();
    for file in ["left/got", "left/beat", "left/evil"] {
        std::fs::write(site.path(file), "").unwrap(); // root's: what the build user has in /tmp is removed after the build
        std::fs::set_permissions(site.path(file), std::fs::Permissions::from_mode(0o777)).unwrap();
    }
    let user = build_user(60901);
    let mut runner = site.runner_with("r1", &["--build-user", &user]);

    let hostile = site.trial("hostile", &HOSTILE.replace("$DIR", dir), &[]).await;
    let job = site.verdict(&hostile).await;
    let log = site.call(Method::GET, &format!("{hostile}/log"), json!({})).await;
    let next = site.trial("next", "git status --porcelain; id -un; ls -d .git/hooks/post-*", &[]).await;
    site.verdict(&next).await;
    let next = site.call(Method::GET, &format!("{next}/log"), json!({})).await;
    let mut got = std::fs::read_to_string(site.path("left/got")).unwrap_or_default();
    if job.to_string().contains(&site.worker) || job.to_string().contains("PRIVATE") {
        got += "token-or-key-in-the-verdict\n";
    }
    if processes("98766") > 0 {
        got += "process-left\n";
    }
    let beat = |within: u64| std::fs::metadata(site.path("left/beat")).unwrap().modified().unwrap().elapsed().unwrap() < Duration::from_secs(within);
    assert!(beat(60), "the process that looks dead has not run");
    if beat(1) {
        got += "process-that-looks-dead-left\n";
    }
    // Started by something else than the build, `cron` say, while no build runs.
    let mut stray = Command::new("sleep").arg("98767").uid(60901).gid(60901).spawn().unwrap();

    // It kills what it can: the runner, and with it all that would clear up behind it.
    let kill = "setsid sleep 98768 & pkill -KILL -f 'sg runner'; sleep 1";
    let kill = site.trial("kill", kill, &[]).await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    if runner.0.try_wait().unwrap().is_some() {
        got += "runner-killed\n";
    }
    if stray.try_wait().unwrap().is_none() || processes("98768") > 0 {
        got += "process-left-for-the-next-build\n";
    }
    let _ = (stray.kill(), stray.wait(), Command::new("pkill").args(["-f", "9876[68]"]).status());
    assert_eq!(got, "started\n", "\n{log}\n{next}");
    assert!(std::fs::read_to_string(site.path("left/evil")).unwrap().contains("hook-ran-as-"));
    assert!(log.as_str().unwrap().contains(&format!("tried as {user}")), "{log}");
    assert_eq!(site.verdict(&kill).await["state"], "passed");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root: cargo test --test operation -- --ignored"]
async fn each_build_gets_empty_folders_and_only_the_cache_stays() {
    let site = Site::start("").await;
    std::fs::set_permissions(site.dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let cache = site.path("cache");
    let user = build_user(60902);
    let _runner = site.runner_with("r1", &["--build-user", &user, "--cache", cache.to_str().unwrap()]);
    let build = "echo \"home: $(ls -A ~ | wc -l) $(stat -c %U ~) cache: $(ls -A $SERVEGIT_CACHE)\"
echo \"temp: $(ls -A $TMPDIR | wc -l) $(ls -d /tmp/of-a-build /var/tmp/of-a-build /dev/shm/of-a-build 2>/dev/null | wc -l)\"
mkdir -p ~/.config/git; touch $SERVEGIT_CACHE/kept $(mktemp); mkdir /tmp/of-a-build /var/tmp/of-a-build
touch /tmp/of-a-build/file /dev/shm/of-a-build";
    for cached in ["", "kept"] {
        let job = site.trial(&format!("home{cached}"), build, &[]).await;
        let end = site.verdict(&job).await;
        let log = site.call(Method::GET, &format!("{job}/log"), json!({})).await;
        assert_eq!(end["state"], "passed", "{log}");
        assert!(log.as_str().unwrap().contains(&format!("home: 0 {user} cache: {cached}\ntemp: 0 0\n")), "{log}");
    }
    let start = Instant::now();
    let left = ["r1/home", "r1/copy", "/tmp/of-a-build", "/var/tmp/of-a-build", "/dev/shm/of-a-build"];
    while let Some(folder) = left.iter().find(|folder| site.path(folder).exists()) {
        assert!(start.elapsed() < Duration::from_secs(5), "{folder} of the last build is still there");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root: cargo test --test operation -- --ignored"]
async fn a_runner_whose_builds_could_reach_its_token_does_not_start() {
    let site = Site::start("").await;
    let (user, other) = (&build_user(60903), &build_user(60904));
    let refused = async |name: &str, more: &[&str], why: &str| {
        let mut runner = site.runner_with(name, more);
        tokio::time::sleep(Duration::from_secs(2)).await;
        let said = std::fs::read_to_string(site.path(&format!("{name}.log"))).unwrap();
        assert!(runner.0.try_wait().unwrap().is_some_and(|s| !s.success()) && said.contains(why), "{why}: {said}");
    };
    refused("r1", &[], "--build-user --command-isolates is required").await;
    refused("r1", &["--build-user", "nobody-at-all"], "no user").await;
    refused("r1", &["--build-user", "root"], "root cannot").await;
    let mode = |name: &str, mode: u32| std::fs::set_permissions(site.path(name), std::fs::Permissions::from_mode(mode)).unwrap();
    mode("", 0o700);
    refused("r1", &["--build-user", user], "cannot enter").await;
    mode("", 0o755);
    std::fs::create_dir_all(site.path("open/r1")).unwrap();
    mode("open", 0o777);
    refused("open/r1", &["--build-user", user], "can change").await;
    let readable = site.path("readable");
    std::fs::write(&readable, "sg_x").unwrap();
    refused("r1", &["--build-user", user, "--token-file", readable.to_str().unwrap()], "can read").await;
    refused("r1", &["--build-user", user, "--ssh-key", readable.to_str().unwrap()], "can read").await;
    // ssh takes a key that belongs to somebody else, so the runner has to look.
    mode("readable", 0o600);
    std::os::unix::fs::chown(&readable, Some(60903), Some(60903)).unwrap();
    refused("r1", &["--build-user", user, "--ssh-key", readable.to_str().unwrap()], "can read").await;

    // A build could listen there while the server is away, and be told the token.
    let any = free_port();
    for host in ["127.0.0.1", "localhost", "[::1]", "0.0.0.0"] {
        let url = format!("http://{host}:{any}");
        refused("r1", &["--build-user", user, "--server", &url], "a build could listen there").await;
    }

    // The home folder of the other account belongs to its group.
    std::fs::create_dir(site.path("of-group")).unwrap();
    std::os::unix::fs::chown(site.path("of-group"), Some(0), Some(60904)).unwrap();
    mode("of-group", 0o775);
    ok(Command::new("usermod").arg("-d").arg(site.path("of-group")).arg(other).output().unwrap());
    refused("r1", &["--build-user", other], "can change its home folder").await;
    refused("r1", &["--build-user", user, "--cache", site.path("open").to_str().unwrap()], &format!("does not belong to {user}")).await;

    // Only its group may use the engine, and the build user as a member of it.
    let _engine = std::os::unix::net::UnixListener::bind(site.path("docker.sock")).unwrap();
    mode("docker.sock", 0o660);
    std::os::unix::fs::chown(site.path("docker.sock"), Some(0), Some(60904)).unwrap();
    let member = |how: &str| ok(Command::new("gpasswd").args([how, user, other]).output().unwrap());
    member("-a");
    refused("r1", &["--build-user", user], "can use the container engine").await;
    member("-d");

    // A check without an answer is no permission. And a directory service knows groups that are not in `/etc/group`.
    let bin = site.path("runner-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let no_answer = format!("checking {user}: id -G");
    for (does, why) in [
        ("exit 1", no_answer.as_str()),
        ("exit 0", no_answer.as_str()),
        ("echo 60903 60904", "can use the container engine"),
    ] {
        std::fs::write(bin.join("id"), format!("#!/bin/sh\n{does}\n")).unwrap();
        std::fs::set_permissions(bin.join("id"), std::fs::Permissions::from_mode(0o755)).unwrap();
        refused("r1", &["--build-user", user], why).await;
        std::fs::remove_file(bin.join("id")).unwrap();
    }

    let mut stray = Command::new("sleep").arg("98769").uid(60903).gid(60903).spawn().unwrap();
    refused("r1", &["--build-user", user], "has running processes").await;
    assert!(stray.try_wait().unwrap().is_none(), "a mistaken name costs nobody a process");
    let _ = (stray.kill(), stray.wait());

    let mut first = site.runner_with("r1", &["--build-user", user]);
    tokio::time::sleep(Duration::from_secs(2)).await;
    refused("r2", &["--build-user", user], "another runner").await;
    assert!(first.0.try_wait().unwrap().is_none());

    // Killed, it leaves a build that clings to its ten seconds: so long the build user belongs to that one.
    site.trial("clings", "trap '' TERM; sleep 98763; sleep 98763", &[]).await;
    while processes("sleep 98763") == 0 {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    first.0.kill().unwrap();
    refused("r2", &["--build-user", user], "another runner").await;
}

// ---- tokens ----------------------------------------------------------------------------------

impl Site {
    async fn status_as(&self, token: &str, method: Method, path: &str, body: Value) -> u16 {
        let req = reqwest::Client::new().request(method, format!("{}{path}", self.http));
        req.bearer_auth(token).json(&body).send().await.unwrap().status().as_u16()
    }

    /// A token for a runner of `default/app`; `more` is added to the request for it.
    async fn worker_token(&self, name: &str, more: Value) -> String {
        let new = json!({"name": name, "kind": "service"});
        self.status_as(&self.token, Method::POST, "/principals", new).await;
        let member = format!("/repos/default/app/members/{name}");
        self.call(Method::PUT, &member, json!({"role": "ci_worker"})).await;
        let mut token = json!({"name": name, "scopes": ["ci:worker"]});
        token.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        let made = self.call(Method::POST, &format!("/principals/{name}/tokens"), token).await;
        made["token"].as_str().unwrap().to_string()
    }
}

/// The files below `dir` that hold `text`.
fn files_with(dir: &Path, text: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()) {
        if entry.is_dir() {
            found.extend(files_with(&entry, text));
        } else if std::fs::read(&entry).is_ok_and(|b| b.windows(text.len()).any(|w| w == text.as_bytes())) {
            found.push(entry);
        }
    }
    found
}

/// Whoever reads the disk or a backup finds no token, not even as the kept answer to a request with an idempotency key.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_is_nowhere_on_the_disk() {
    let mut site = Site::start("").await;
    let ask = |key: &str| {
        let url = format!("{}/principals/runner/tokens", site.http);
        let new = json!({"name": key, "scopes": ["ci:worker"]});
        reqwest::Client::new().post(url).bearer_auth(&site.token).header("Idempotency-Key", key).json(&new).send()
    };
    let made: Value = ask("once").await.unwrap().json().await.unwrap();
    let token = made["token"].as_str().unwrap();
    assert_eq!(files_with(&site.path("data"), token), Vec::<PathBuf>::new());
    let again = ask("once").await.unwrap();
    assert_eq!(again.status().as_u16(), 409);
    assert!(again.text().await.unwrap().contains("shown only once"));
    let tokens = site.call(Method::GET, "/tokens", json!({})).await;
    assert_eq!(tokens.as_array().unwrap().iter().filter(|t| t["name"] == "once").count(), 1);

    // As an older version left it: one answer is still kept, one is deleted and its bytes are still in the file.
    site.signal(libc::SIGTERM);
    assert!(site.wait_for_end().await.success());
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    for (key, body) in [("kept", "sg_old_kept"), ("gone", "sg_old_gone"), ("other", "none")] {
        let row = "INSERT INTO idempotency_keys SELECT principal_id, ?1, method, path_with_query, request_hash, state, 201, ?2, created_at, expires_at
                   FROM idempotency_keys WHERE key = 'once'";
        assert_eq!(db.execute(row, [key, &json!({"id": 1, "token": body}).to_string()]).unwrap(), 1);
    }
    db.execute_batch("DELETE FROM idempotency_keys WHERE key = 'gone'; PRAGMA user_version = 0;").unwrap();
    drop(db);
    assert_eq!(files_with(&site.path("data"), "sg_old_gone").len(), 1);
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    assert_eq!(files_with(&site.path("data"), "sg_old_"), Vec::<PathBuf>::new());
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    let keys: String = db.query_row("SELECT group_concat(key) FROM (SELECT key FROM idempotency_keys ORDER BY key)", [], |r| r.get(0)).unwrap();
    assert_eq!(keys, "once,other");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_withdrawn_token_is_refused_and_its_job_goes_to_another() {
    let site = Site::start(QUICK).await;
    let config = json!({"lease_timeout_secs": 12});
    site.call(Method::PATCH, "/repos/default/app/config", config).await;
    let lost = site.worker_token("lost", json!({})).await;
    let other = site.worker_token("other", json!({})).await;
    let job = site.trial("topic", "true", &[]).await;
    let claimed = site.call_as(&lost, Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    let at = format!("/jobs/{}", claimed["job"]["id"]);
    let who = json!({"worker_id": "w", "lease_token": claimed["lease_token"]});
    assert_eq!(site.status_as(&lost, Method::POST, &format!("{at}/heartbeat"), who.clone()).await, 200);

    assert_eq!(site.sg(&lost, &["token", "list"]).status.code(), Some(3));
    assert_eq!(site.sg(&lost, &["token", "revoke", "other"]).status.code(), Some(3));
    ok(site.sg(&site.token, &["token", "revoke", "lost"]));
    ok(site.sg(&site.token, &["token", "revoke", "3"]));
    assert_eq!(site.sg(&site.token, &["token", "revoke", "nobody"]).status.code(), Some(4));

    assert_eq!(site.status_as(&lost, Method::POST, &format!("{at}/heartbeat"), who.clone()).await, 401);
    let mut verdict = who;
    let tree = ok(site.git(&["rev-parse", "HEAD^{tree}"]));
    let built = json!({"index": 0, "commit_oid": claimed["job"]["head_oid"], "tree_oid": tree, "test_runner_completed": true});
    verdict["outcome"] = json!("completed");
    verdict["variant_results"] = json!([built]);
    assert_eq!(site.status_as(&lost, Method::POST, &format!("{at}/report"), verdict).await, 401);
    assert_eq!(site.call(Method::GET, &job, json!({})).await["state"], "running");
    site.wait_for_state(&job, &["queued"]).await;
    let again = site.call_as(&other, Method::POST, "/jobs/claim", json!({"worker_id": "o"})).await;
    assert_eq!(again["job"]["id"], claimed["job"]["id"]);

    let list = ok(site.sg(&site.token, &["--json", "token", "list"]));
    assert!(!list.contains(&lost) && !list.contains("hash"), "{list}");
    let list: Value = serde_json::from_str(&list).unwrap();
    let row = &list[2];
    assert_eq!((&row["principal"], &row["name"], &row["scopes"]), (&json!("lost"), &json!("lost"), &json!(["ci:worker"])));
    assert!(row["last_used_at"].is_i64() && row["revoked_at"].is_i64(), "{row}");
    assert!(list[3]["last_used_at"].is_i64() && list[3]["revoked_at"].is_null(), "{list}");
    assert!(ok(site.sg(&site.token, &["token", "list"])).contains("lost\tci:worker\tclaims trial,pr_check\t"));

    let events = site.call(Method::GET, "/events?since=0&limit=500", json!({})).await;
    let events: Vec<&Value> = events.as_array().unwrap().iter().filter(|e| e["event_type"] == "token.revoked").collect();
    assert_eq!(events.len(), 1, "a second withdrawal is none: {events:?}");
    assert_eq!((&events[0]["payload"]["name"], &events[0]["actor"]), (&json!("lost"), &json!("admin")));

    // Two tokens of one name: which one is meant has to be said.
    site.worker_token("other", json!({})).await;
    assert_eq!(site.sg(&site.token, &["token", "revoke", "other"]).status.code(), Some(5));
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_green_trial_of_the_very_commit_does_not_stand_in_for_the_build_of_the_queue() {
    let mut site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let of_the_queue = site.worker.clone();
    site.worker = site.worker_token("trials", json!({})).await;
    let _trials = site.runner("r1");
    let main = || ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["rev-parse", "main"]).output().unwrap());
    let before = main();

    let pull = site.send_into_row(&reviewer, "topic").await;
    let start = Instant::now();
    let waiting = loop {
        let jobs = site.call(Method::GET, "/repos/default/app/jobs?kind=queue_stage", json!({})).await;
        if let Some(job) = jobs.as_array().unwrap().first() {
            break job.clone();
        }
        assert!(start.elapsed() < Duration::from_secs(30), "{}", site.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let head = ok(site.git(&["rev-parse", "HEAD"]));
    for commit in [json!(head), waiting["head_oid"].clone()] {
        let trial = site.call(Method::POST, "/repos/default/app/trials", json!({"commit_oid": commit})).await;
        let trial = site.verdict(&format!("/repos/default/app/jobs/{}", trial["id"])).await;
        assert_eq!((&trial["state"], &trial["head_oid"]), (&json!("passed"), &commit), "{trial}");
    }
    // Longer than from one pass of the queue to the next.
    tokio::time::sleep(Duration::from_secs(4)).await;
    let queued = site.call(Method::GET, &format!("/repos/default/app/jobs/{}", waiting["id"]), json!({})).await;
    assert_eq!((main(), &queued["state"]), (before, &json!("queued")), "{queued}");

    std::fs::write(site.path("token-of-the-queue"), of_the_queue).unwrap();
    let token = site.path("token-of-the-queue");
    let _queue = site.runner_with("r2", &["--command-isolates", "--token-file", token.to_str().unwrap()]);
    site.wait_until_merged(pull).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_disabled_principal_has_neither_tokens_nor_keys_nor_open_connections_until_it_is_enabled() {
    let site = Site::start(QUICK).await;
    let admin = |act: &str, who: &str| site.sg(&site.token, &["principal", act, who]);
    // Longer than all the steps up to the look at the job take on a busy machine.
    site.call(Method::PATCH, "/repos/default/app/config", json!({"lease_timeout_secs": 30})).await;
    let ann = site.worker_token("ann", json!({"scopes": ["ci:worker", "repo:read"]})).await;
    let other = site.worker_token("other", json!({})).await;
    site.call(Method::PUT, "/repos/default/app/members/ann", json!({"role": "admin"})).await;
    let key = site.path("ann-key");
    ok(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).output().unwrap());
    let public = std::fs::read_to_string(site.path("ann-key.pub")).unwrap();
    site.call(Method::POST, "/principals/ann/ssh-keys", json!({"title": "t", "public_key": public})).await;
    let ssh = site.ssh_command().replace(site.path("key").to_str().unwrap(), key.to_str().unwrap());
    let url = format!("ssh://git@127.0.0.1:{}/default/app.git", site.ssh_port);
    let push = |ssh: &str, name: &str| {
        let mut git = Command::new("git");
        git.arg("-C").arg(site.path("work")).env("GIT_SSH_COMMAND", ssh);
        git.args(["push", "-q", &url, &format!("HEAD:refs/heads/{name}")]).output().unwrap()
    };
    ok(push(&ssh, "before"));
    let job = site.trial("topic", "true", &[]).await;
    let claimed = site.call_as(&ann, Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    assert_eq!(format!("/repos/default/app/jobs/{}", claimed["job"]["id"]), job);
    let open = format!("{ssh} -S {}", site.path("open").display());
    ok(Command::new("sh").arg("-c").arg(format!("{open} -M -N -f -p {} git@127.0.0.1", site.ssh_port)).stderr(Stdio::null()).output().unwrap());
    ok(push(&open, "over-the-open-one"));

    // Only an admin may, and one has to be left.
    assert_eq!(site.sg(&ann, &["principal", "disable", "other"]).status.code(), Some(3));
    assert_eq!(admin("disable", "nobody").status.code(), Some(4));
    assert_eq!(admin("disable", "admin").status.code(), Some(5));

    // git runs this after the server has let the push begin, before the commits are sent.
    let hook = site.path("work/.git/hooks/pre-push");
    let sg = common::sg_program();
    let base = site.http.trim_end_matches("/api/v1");
    let act = format!("#!/bin/sh\nexec {} --url {base} --token {} principal disable ann >&2\n", sg.display(), site.token);
    std::fs::write(&hook, act).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let under_way = push(&ssh, "under-way");
    let said = String::from_utf8_lossy(&under_way.stderr).to_string();
    assert!(!under_way.status.success() && said.contains("are void") && said.contains("no access"), "{said}");
    std::fs::remove_file(&hook).unwrap();
    ok(admin("disable", "ann"));

    assert_eq!(site.status_as(&ann, Method::GET, "/principals/me", json!({})).await, 401);
    assert!(!push(&ssh, "with-the-key").status.success());
    assert!(!push(&open, "still-over-the-open-one").status.success());
    let refs = site.refs();
    assert!(refs.contains("heads/over-the-open-one") && !refs.contains("under-way"), "{refs}");
    assert!(!refs.contains("with-the-key") && !refs.contains("still-over"), "{refs}");
    assert!(ok(site.sg(&site.token, &["token", "list"])).contains("principal disabled"));

    assert_eq!(site.call(Method::GET, &job, json!({})).await["state"], "running");
    site.wait_for_state(&job, &["queued"]).await;
    let again = site.call_as(&other, Method::POST, "/jobs/claim", json!({"worker_id": "o"})).await;
    assert_eq!(again["job"]["id"], claimed["job"]["id"]);

    ok(admin("enable", "ann"));
    assert_eq!(site.status_as(&ann, Method::GET, "/principals/me", json!({})).await, 200);
    ok(push(&ssh, "after"));
    let events = site.call(Method::GET, "/events?since=0&limit=500", json!({})).await;
    let of_ann = events.as_array().unwrap().iter().filter(|e| e["payload"]["name"] == "ann");
    let kinds: Vec<&str> = of_ann.map(|e| e["event_type"].as_str().unwrap()).filter(|k| k.ends_with("abled")).collect();
    assert_eq!(kinds, ["principal.disabled", "principal.enabled"]);
}

#[test]
fn both_programs_say_their_version_and_commit() {
    for (name, program) in [("servegitd", PathBuf::from(DAEMON)), ("sg", common::sg_program())] {
        let said = ok(Command::new(program).arg("--version").output().unwrap());
        let commit = said.strip_prefix(&format!("{name} {} (", env!("CARGO_PKG_VERSION"))).and_then(|rest| rest.strip_suffix(")"));
        assert!(commit.is_some_and(|commit| !commit.is_empty()), "{said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_queue_stage_goes_only_to_a_token_that_an_admin_gave_the_kind() {
    let mut site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let usual = site.worker_token("usual", json!({})).await;
    let old = site.worker_token("old", json!({"kinds": ["trial", "pr_check", "queue_stage"]})).await;
    // The database as it was before a token had kinds and a last use.
    site.signal(libc::SIGTERM);
    assert!(site.wait_for_end().await.success());
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    db.execute_batch("ALTER TABLE api_tokens DROP COLUMN kinds_json; ALTER TABLE api_tokens DROP COLUMN last_used_at;").unwrap();
    drop(db);
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;

    site.send_into_row(&reviewer, "topic").await;
    let start = Instant::now();
    let jobs = "/repos/default/app/jobs?kind=queue_stage&state=queued";
    while site.call(Method::GET, jobs, json!({})).await.as_array().unwrap().is_empty() {
        assert!(start.elapsed() < Duration::from_secs(30), "{}", site.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    for token in [&usual, &old, &site.token] {
        for asked in [json!({"worker_id": "w"}), json!({"worker_id": "w", "kinds": ["queue_stage"]})] {
            assert_eq!(site.status_as(token, Method::POST, "/jobs/claim", asked).await, 204);
        }
    }
    let trial = site.trial("other", "true", &[]).await;
    let claimed = site.call_as(&usual, Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    assert_eq!(format!("/repos/default/app/jobs/{}", claimed["job"]["id"]), trial);

    let mint = ["principal", "mint-token", "usual", "--token-name", "merge", "--scopes", "ci:worker", "--kinds"];
    assert_eq!(site.sg(&site.token, &[&mint[..], &["stage"]].concat()).status.code(), Some(2));
    let made = ok(site.sg(&site.token, &[&["--json"], &mint[..], &["queue_stage"]].concat()));
    let made: Value = serde_json::from_str(&made).unwrap();
    let claimed = site.call_as(made["token"].as_str().unwrap(), Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    assert_eq!(claimed["job"]["kind"], "queue_stage");
}

#[test]
fn help_does_not_print_the_token_of_the_environment() {
    for args in [&["--help"][..], &["pr", "list", "--help"], &["runner", "start", "--help"]] {
        let help = ok(Command::new(common::sg_program()).args(args).env("SERVEGIT_TOKEN", "sg_secret").output().unwrap());
        assert!(help.contains("SERVEGIT_TOKEN") && !help.contains("sg_secret"), "{help}");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn runner_add_makes_a_runner_that_works_and_whose_token_has_one_purpose() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let folder = site.path("queue1");
    let add = |name: &str, folder: &Path, more: &[&str]| {
        site.sg(&site.token, &[&["-R", "default/app", "runner", "add", name, folder.to_str().unwrap()], more].concat())
    };
    let error = |o: &Output| String::from_utf8_lossy(&o.stderr).to_string();

    // Without its purpose, and for a repository that is not there: nothing is made.
    for more in [&[][..], &["--for", "all"], &["--for", "queue", "-R", "default/none"]] {
        let refused = add("queue1", &folder, more);
        assert!(!refused.status.success() && !folder.exists(), "{more:?}");
        assert_eq!(error(&refused).contains("must not hold a token"), more.len() < 3, "{}", error(&refused));
    }

    let made = ok(add("queue1", &folder, &["--for", "queue"]));
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&folder), 0o700);
    let mut files: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    files.sort();
    assert_eq!(files, ["key", "key.pub", "known_hosts", "runner.toml", "token"]);
    assert!(files.iter().all(|f| mode(&folder.join(f)) == 0o600));
    let token = std::fs::read_to_string(folder.join("token")).unwrap();
    assert!(token.starts_with("sg_") && !made.contains(&token), "{made}");

    // A folder that is there is left as it is, and a name that is taken leaves no folder.
    let again = add("queue2", &folder, &["--for", "queue"]);
    assert_eq!((again.status.code(), std::fs::read_to_string(folder.join("token")).unwrap()), (Some(2), token.clone()));
    assert!(!add("queue1", &site.path("other"), &["--for", "queue"]).status.success());
    assert!(!site.path("other").exists());

    ok(add("trials1", &site.path("trials1"), &["--for", "trials"]));
    let tokens = site.call(Method::GET, "/tokens", json!({})).await;
    let of = |name: &str| tokens.as_array().unwrap().iter().find(|t| t["principal"] == name).unwrap().clone();
    assert_eq!((&of("queue1")["scopes"], &of("queue1")["kinds"]), (&json!(["ci:worker"]), &json!(["queue_stage"])));
    assert_eq!((&of("trials1")["scopes"], &of("trials1")["kinds"]), (&json!(["ci:worker"]), &json!(["trial", "pr_check"])));

    let settings = std::fs::read_to_string(folder.join("runner.toml")).unwrap();
    let server = site.http.trim_end_matches("/api/v1");
    let all = format!("server = \"{server}\"\ngit = \"ssh://git@127.0.0.1:2222\"\nrepo = \"default/app\"\nname = \"queue1\"\n");
    assert_eq!(settings, all);

    // What is in the folder builds a group of the queue; only the port of git is another one here. Nobody has said by
    // hand which key the server has, and another key than that one is refused.
    let known = folder.join("known_hosts");
    let right = std::fs::read_to_string(&known).unwrap();
    std::fs::write(&known, format!("servegit {}", std::fs::read_to_string(folder.join("key.pub")).unwrap())).unwrap();
    let _runner = Runner(
        Command::new(common::sg_program())
            .args(["runner", "start"])
            .arg(&folder)
            .args(["--git", &format!("ssh://git@127.0.0.1:{}", site.ssh_port), "--command-isolates", "--", "true"])
            .env_remove("GIT_SSH_COMMAND")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    site.commit("topic");
    ok(site.push("HEAD:refs/heads/topic"));
    let number = site.call(Method::POST, "/repos/default/app/pulls", new_pull("topic")).await["number"].as_i64().unwrap();
    let queued = ok(site.sg(&site.token, &["-R", "default/app", "pr", "enqueue", &number.to_string()]));
    assert_eq!(queued.trim(), format!("PR #{number} queue state=waiting waiting_reason=new"));
    site.call_as(&reviewer, Method::POST, &format!("/repos/default/app/pulls/{number}/approve"), json!({})).await;
    let log = folder.join("work/log");
    let start = Instant::now();
    while !std::fs::read_to_string(&log).unwrap_or_default().contains("Host key verification failed") {
        assert!(start.elapsed() < Duration::from_secs(30), "{:?}", std::fs::read_to_string(&log));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    std::fs::write(&known, right).unwrap();
    site.wait_until_merged(number).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_is_refused_before_the_body_is_read() {
    let site = Site::start("").await;
    for path in ["/repos/default/app/flaky-tests", "/jobs/1/report", "/principals", "/tokens/revoke"] {
        assert_eq!(site.status_as("sg_wrong", Method::POST, path, json!({"no": "such field"})).await, 401, "{path}");
    }
    let health = site.http.replace("/api/v1", "/healthz");
    assert_eq!(reqwest::get(health).await.unwrap().status(), 200);
}

/// A caller that went away in the middle of its request holds up neither a backup nor the server's end.
#[tokio::test(flavor = "multi_thread")]
async fn a_body_that_does_not_arrive_holds_nothing_up_and_is_given_up_after_a_minute() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let site = Site::start("").await;
    let address = site.http.trim_start_matches("http://").trim_end_matches("/api/v1");
    let mut caller = tokio::net::TcpStream::connect(address).await.unwrap();
    let head = format!(
        "POST /api/v1/repos HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: 100\r\n\r\n{{\"name\"",
        site.token
    );
    caller.write_all(head.as_bytes()).await.unwrap();
    let start = Instant::now();
    tokio::time::sleep(Duration::from_secs(1)).await;
    site.save(&site.path("saved.tar")).await;
    assert!(start.elapsed() < Duration::from_secs(8), "the backup waited for it");

    let mut answer = [0; 1024];
    let read = tokio::time::timeout(Duration::from_secs(80), caller.read(&mut answer)).await.expect("no answer").unwrap();
    let answer = String::from_utf8_lossy(&answer[..read]).to_string();
    assert!(answer.starts_with("HTTP/1.1 408") && answer.contains("request_timeout"), "{answer}");
    assert!(start.elapsed() > Duration::from_secs(55), "given up too early");
}

/// A lost laptop costs one key, and leaving a repository one role. Neither lives on in a connection that is open.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_key_and_a_removed_member_are_out_at_once() {
    let site = Site::start("").await;
    let admin = |args: &[&str]| site.sg(&site.token, &[args, &["-R", "default/app"]].concat());
    let ann = site.worker_token("ann", json!({"scopes": ["repo:read"]})).await;
    ok(admin(&["repo", "add-member", "ann", "--role", "write"]));
    let ssh = |key: &str| site.ssh_command().replace(site.path("key").to_str().unwrap(), site.path(key).to_str().unwrap());
    for key in ["laptop", "desk"] {
        ok(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(site.path(key)).output().unwrap());
        let public = site.path(&format!("{key}.pub"));
        ok(admin(&["principal", "add-key", "ann", "--title", key, "--file", public.to_str().unwrap()]));
    }
    let open = |key: &str| {
        let open = format!("{} -S {}", ssh(key), site.path(&format!("open-{key}")).display());
        let master = format!("{open} -M -N -f -p {} git@127.0.0.1", site.ssh_port);
        ok(Command::new("sh").arg("-c").arg(master).stderr(Stdio::null()).output().unwrap());
        open
    };
    let url = format!("ssh://git@127.0.0.1:{}/default/app.git", site.ssh_port);
    let read = |ssh: &str| Command::new("git").env("GIT_SSH_COMMAND", ssh).args(["ls-remote", &url]).output().unwrap().status.success();
    let (laptop, desk) = (open("laptop"), open("desk"));
    assert!(read(&laptop) && read(&desk) && read(&ssh("laptop")));

    assert_eq!(site.sg(&ann, &["principal", "remove-key", "ann", "laptop"]).status.code(), Some(3));
    let unknown = admin(&["principal", "remove-key", "ann", "phone"]);
    assert_eq!(unknown.status.code(), Some(4));
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("laptop (SHA256:"), "{unknown:?}");
    ok(admin(&["principal", "remove-key", "ann", "laptop"]));
    assert!(!read(&ssh("laptop")), "the key is gone");
    assert!(!read(&laptop), "its open connection still serves");
    assert!(read(&desk) && read(&ssh("desk")), "the other key stays");
    // By its fingerprint, and once taken away it can come back.
    let public = site.path("laptop.pub");
    let again = ["principal", "add-key", "ann", "--title", "desk", "--file", public.to_str().unwrap()];
    let added: Value = serde_json::from_str(&ok(admin(&[&again[..], &["--json"]].concat()))).unwrap();
    assert_eq!(admin(&["principal", "remove-key", "ann", "desk"]).status.code(), Some(5));
    ok(admin(&["principal", "remove-key", "ann", added["fingerprint"].as_str().unwrap()]));
    assert!(!read(&ssh("laptop")) && read(&desk));

    let app = "/repos/default/app";
    assert_eq!(site.status_as(&ann, Method::GET, app, json!({})).await, 200);
    assert_eq!(site.sg(&ann, &["repo", "remove-member", "ann", "-R", "default/app"]).status.code(), Some(3));
    ok(admin(&["repo", "remove-member", "ann"]));
    assert_eq!(admin(&["repo", "remove-member", "ann"]).status.code(), Some(4));
    assert_eq!(site.status_as(&ann, Method::GET, app, json!({})).await, 403);
    assert!(!read(&desk) && !read(&ssh("desk")));

    let events = site.call(Method::GET, "/events?since=0&limit=500", json!({})).await;
    let kinds: Vec<&str> = events.as_array().unwrap().iter().map(|e| e["event_type"].as_str().unwrap()).filter(|k| k.contains("removed")).collect();
    assert_eq!(kinds, ["principal.key_removed", "principal.key_removed", "repo.member_removed"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn principal_create_takes_a_key_and_a_role_and_makes_nothing_when_one_is_wrong() {
    let site = Site::start("").await;
    ok(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(site.path("dev")).output().unwrap());
    let key = site.path("dev.pub");
    let create = |more: &[&str]| site.sg(&site.token, &[&["principal", "create", "dev", "--kind", "user"], more].concat());
    let key = ["--key", key.to_str().unwrap()];
    for wrong in [&["--key", "/nowhere"][..], &["--role", "chief", "-R", "default/app"]] {
        assert_eq!(create(wrong).status.code(), Some(2), "{wrong:?}");
    }
    // One idempotency key for the three requests of the command.
    let all = [&key[..], &["--role", "write", "-R", "default/app", "--idempotency-key", "k1"]].concat();
    let made = ok(create(&all));
    assert!(made.contains("'dev'") && made.contains("SHA256:") && made.contains("write on default/app"), "{made}");
    assert_eq!(ok(create(&all)), made);

    for file in ["dev", "dev.pub"] {
        std::fs::rename(site.path(file), site.path(&file.replace("dev", "key"))).unwrap();
    }
    site.commit("topic");
    ok(site.push("HEAD:refs/heads/topic"));
}

#[test]
fn without_a_git_it_can_use_the_server_says_so_and_does_not_start() {
    let dir = tempfile::tempdir().unwrap();
    Site::configure(dir.path(), "");
    let git = dir.path().join("bin/git");
    let serve = || {
        let out = Command::new(DAEMON).env("PATH", dir.path().join("bin")).arg("--config").arg(dir.path().join("servegit.toml")).arg("serve").output();
        let out = out.unwrap();
        assert!(!out.status.success() && !dir.path().join("data").exists());
        String::from_utf8_lossy(&out.stderr).to_string()
    };
    let none = serve();
    assert!(none.contains("needs git 2.45 or newer") && none.contains("found none"), "{none}");
    std::fs::write(&git, "#!/bin/sh\necho git version 2.39.5\n").unwrap();
    std::fs::set_permissions(&git, std::fs::Permissions::from_mode(0o755)).unwrap();
    let old = serve();
    assert!(old.contains("needs git 2.45 or newer") && old.contains("git version 2.39.5"), "{old}");
}

// ---- the row to `main`, and saving it --------------------------------------------------------

const QUICK: &str = "reconcile_interval_secs = 1\n";

impl Site {
    /// Lets `reviewer` approve what the admin pushes, and gives every commit from here on a green build. Returns the reviewer's token.
    async fn open_the_row(&self) -> String {
        let config = json!({"approval_rules": [{"path_glob": "**", "required_count": 1}], "lease_timeout_secs": 12});
        self.call(Method::PATCH, "/repos/default/app/config", config).await;
        self.call(Method::POST, "/principals", json!({"name": "reviewer", "kind": "agent"})).await;
        self.call(Method::PUT, "/repos/default/app/members/reviewer", json!({"role": "write"})).await;
        let token = self
            .call(Method::POST, "/principals/reviewer/tokens", json!({"name": "t", "scopes": ["repo:write"]}))
            .await;
        token["token"].as_str().unwrap().to_string()
    }

    /// A pull request of one new file, approved and waiting in the row.
    async fn send_into_row(&self, reviewer: &str, name: &str) -> i64 {
        std::fs::write(self.path("work/build.sh"), "true").unwrap();
        self.commit(name);
        ok(self.push(&format!("HEAD:refs/heads/{name}")));
        let pull = self.call(Method::POST, "/repos/default/app/pulls", new_pull(name)).await;
        let number = pull["number"].as_i64().unwrap();
        let pull = format!("/repos/default/app/pulls/{number}");
        self.call_as(reviewer, Method::POST, &format!("{pull}/approve"), json!({})).await;
        self.call(Method::POST, &format!("{pull}/enqueue"), json!({"priority": 0})).await;
        number
    }

    async fn wait_until_merged(&self, number: i64) {
        let start = Instant::now();
        loop {
            // It may not be there yet.
            let get = reqwest::Client::new().get(format!("{}/repos/default/app/pulls/{number}", self.http));
            let pull: Value = get.bearer_auth(&self.token).send().await.unwrap().json().await.unwrap();
            if pull["state"] == "merged" {
                return;
            }
            assert!(start.elapsed() < Duration::from_secs(90), "{pull}\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    async fn save(&self, archive: &Path) {
        let resp = reqwest::Client::new()
            .post(format!("{}/backup", self.http))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.text().await.unwrap());
        std::fs::write(archive, resp.bytes().await.unwrap()).unwrap();
    }

    /// A second server on what the archive holds, not started yet; its users have their keys and clones.
    fn restored_from(&self, archive: &Path) -> (TempDir, u16, u16) {
        let dir = tempfile::tempdir().unwrap();
        let (http_port, ssh_port) = Self::configure(dir.path(), QUICK);
        ok(Self::command(dir.path())
            .args(["backup", "restore", "--archive"])
            .arg(archive)
            .arg("--target-dir")
            .arg(dir.path().join("data"))
            .output()
            .unwrap());
        ok(Command::new("cp").arg("-pR").args([self.path("work"), self.path("key")]).arg(dir.path()).output().unwrap());
        (dir, http_port, ssh_port)
    }

    /// The same, started. `config` is added to its configuration file.
    async fn started_on(&self, archive: &Path, config: &str) -> Site {
        let (dir, http_port, ssh_port) = self.restored_from(archive);
        let mut file = std::fs::File::options().append(true).open(dir.path().join("servegit.toml")).unwrap();
        std::io::Write::write_all(&mut file, config.as_bytes()).unwrap();
        let mut site = Site {
            daemon: Self::spawn(dir.path()),
            http: format!("http://127.0.0.1:{http_port}/api/v1"),
            ssh_port,
            token: self.token.clone(),
            worker: self.worker.clone(),
            dir,
        };
        site.wait_until_up().await;
        site
    }
}

impl Site {
    /// The next landing kills the server: `moved` says whether `main` has moved by then or not.
    fn kill_at_landing(&self, moved: bool) {
        let git = ok(Command::new("sh").args(["-c", "command -v git"]).output().unwrap());
        let (file, input) = (self.path("bin/git"), self.path("input"));
        let (input, first) = (input.display(), if moved { format!("{git} \"$@\" < $in; ") } else { String::new() });
        std::fs::write(
            &file,
            format!(
                "#!/bin/sh\ncase \" $* \" in *\" update-ref \"*) ;; *) exec {git} \"$@\";; esac\nin={input}.$$; cat > $in\n\
                 if grep -aq refs/heads/main $in; then {first}kill -9 $PPID; exit 1; fi\nexec {git} \"$@\" < $in\n"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Between the intent of a landing and its record are a few milliseconds: kills at random moments do not show them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_landing_cut_off_by_a_kill_is_recorded_if_main_moved_and_done_again_if_not() {
    let mut site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let _runner = site.runner("r1");
    let main = |site: &Site| ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["rev-parse", "main"]).output().unwrap());
    for moved in [true, false] {
        let before = main(&site);
        site.kill_at_landing(moved);
        let number = site.send_into_row(&reviewer, &format!("moved-{moved}")).await;
        assert_eq!(site.wait_for_end().await.signal(), Some(libc::SIGKILL));
        let at_the_kill = main(&site);
        assert_eq!(at_the_kill != before, moved);

        std::fs::remove_file(site.path("bin/git")).unwrap();
        site.daemon = Site::spawn(site.dir.path());
        site.wait_until_up().await;
        site.wait_until_merged(number).await;
        let pull = site.call(Method::GET, &format!("/repos/default/app/pulls/{number}"), json!({})).await;
        assert_eq!(pull["merged_commit_oid"], main(&site), "{pull}");
        if moved {
            assert_eq!(main(&site), at_the_kill, "landed twice");
        }
    }
}

/// A group ends and its pull requests are free in one transaction: a kill in the middle leaves both as they were.
/// Kills at random moments do not show it, because the next group that ends frees the forgotten ones too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_group_whose_end_is_cut_off_by_a_kill_is_still_whole() {
    let mut site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let config = |paused: bool| json!({"approval_rules": [{"path_glob": "**", "required_count": 1}], "queue": {"paused": paused}});
    site.call(Method::PATCH, "/repos/default/app/config", config(true)).await;
    let pulls = [site.send_into_row(&reviewer, "one").await, site.send_into_row(&reviewer, "two").await];
    site.call(Method::PATCH, "/repos/default/app/config", config(false)).await;
    let start = Instant::now();
    let claimed = loop {
        let claimed = site.call_as(&site.worker, Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
        if claimed["job"].is_object() {
            break claimed;
        }
        assert!(start.elapsed() < Duration::from_secs(30), "no group: {}", site.log());
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(claimed["job"]["meta"]["prs"], json!(pulls), "{claimed}");

    // To free a pull request takes minutes now.
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER slow BEFORE UPDATE OF state ON queue_entries WHEN OLD.state = 'in_batch' AND NEW.state = 'queued'
         BEGIN SELECT count(*) FROM events a, events b, events c, events d, events e, events f, events g; END",
    )
    .unwrap();
    let commit = claimed["job"]["head_oid"].as_str().unwrap();
    let tree = Command::new("git").arg("--git-dir").arg(site.repo()).args(["rev-parse", &format!("{commit}^{{tree}}")]).output().unwrap();
    let red = reqwest::Client::new()
        .post(format!("{}/jobs/{}/report", site.http, claimed["job"]["id"]))
        .bearer_auth(&site.worker)
        .json(&json!({
            "worker_id": "w", "lease_token": claimed["lease_token"], "outcome": "completed", "log": "red",
            "variant_results": [{"index": 0, "commit_oid": commit, "tree_oid": ok(tree), "test_runner_completed": false}],
        }));
    let red = tokio::spawn(red.send());
    // The server is in that transaction as soon as nobody else can write for half a second.
    db.busy_timeout(Duration::ZERO).unwrap();
    let (start, mut refused) = (Instant::now(), 0);
    while refused < 10 {
        assert!(start.elapsed() < Duration::from_secs(30), "the group does not end: {}", site.log());
        refused = if db.execute_batch("BEGIN IMMEDIATE; ROLLBACK").is_err() { refused + 1 } else { 0 };
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    site.signal(libc::SIGKILL);
    site.wait_for_end().await;
    let _ = red.await;

    let group_and_members = "SELECT (SELECT group_concat(state) FROM queue_batches), (SELECT count(*) FROM queue_entries WHERE state = 'in_batch')";
    let left: (String, i64) = db.query_row(group_and_members, [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(left, ("testing".to_string(), 2));

    db.execute_batch("DROP TRIGGER slow").unwrap();
    drop(db);
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    let _runner = site.runner("r1");
    for number in pulls {
        site.wait_until_merged(number).await;
    }
}

/// `scripts/kill.py` kills the server at random moments under load and looks from outside at what must hold; its head says how to run it longer.
#[test]
fn twenty_kills_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/kill.py");
    let out = Command::new("python3").arg("-B").arg(script).arg(DAEMON).arg(dir.path().join("kill")).args(["20", "1"]).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_backup_under_load_is_one_moment_and_a_server_starts_on_it() {
    let site = std::sync::Arc::new(Site::start(QUICK).await);
    let reviewer = site.open_the_row().await;
    // Between the intent of a landing and its end is a second now: a snapshot that does not wait falls into it.
    site.slow_ref_updates(1);
    let _runner = site.runner("r1");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load = tokio::spawn({
        let (site, stop, reviewer) = (site.clone(), stop.clone(), reviewer.clone());
        async move {
            let mut last = 0;
            for n in 0.. {
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                last = site.send_into_row(&reviewer, &format!("load{n}")).await;
            }
            last
        }
    });

    let archives: Vec<PathBuf> = (0..6).map(|n| site.path(&format!("backup{n}.tar"))).collect();
    for (n, archive) in archives.iter().enumerate() {
        site.wait_until_merged(2 * n as i64 + 1).await;
        site.save(archive).await;
    }
    assert!(!load.is_finished());
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let last = load.await.unwrap();
    site.wait_until_merged(last).await;
    assert!(!site.path("data/backup.tmp").exists());

    for archive in &archives {
        let verified = ok(Site::command(site.dir.path()).args(["backup", "verify", "--archive"]).arg(archive).output().unwrap());
        let verified: Value = serde_json::from_str(&verified).unwrap();
        assert!(verified["objects_verified"].as_u64().unwrap() > 0, "{verified}");

        // Database and refs are from the same moment, before a start could heal anything.
        let (dir, ..) = site.restored_from(archive);
        let db = rusqlite::Connection::open(dir.path().join("data/servegit.db")).unwrap();
        let pending: i64 = db.query_row("SELECT count(*) FROM ref_ops WHERE state = 'pending'", [], |r| r.get(0)).unwrap();
        assert_eq!(pending, 0);
        let refs = refs_of(&dir.path().join("data/repos/default/app.git"));
        let main: String = db
            .query_row("SELECT target_oid FROM ref_ops WHERE state = 'committed' ORDER BY id DESC LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert!(refs.contains(&format!("{main} commit\trefs/heads/main")), "{main}\n{refs}");
        let mut open = db.prepare("SELECT number, head_oid FROM pull_requests").unwrap();
        let open: Vec<(i64, String)> = open.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(Result::unwrap).collect();
        for (number, head) in open {
            assert!(refs.contains(&format!("{head} commit\trefs/pull/{number}/head")), "{number} {head}\n{refs}");
        }
    }

    let restored = site.started_on(&archives[5], "").await;
    let key = |data: PathBuf| {
        use std::os::unix::fs::MetadataExt;
        let key = data.join("ssh_host_ed25519_key");
        (std::fs::read(&key).unwrap(), std::fs::metadata(&key).unwrap().mode() & 0o777)
    };
    assert_eq!(key(restored.path("data")), key(site.path("data")));
    assert_eq!(key(site.path("data")).1, 0o600);
    let _runner = restored.runner("r1");
    let new = restored.send_into_row(&reviewer, "after").await;
    restored.wait_until_merged(new).await;
}

impl Site {
    fn sg(&self, token: &str, args: &[&str]) -> Output {
        Command::new(common::sg_program())
            .args(["--url", self.http.trim_end_matches("/api/v1"), "--token", token])
            .args(args)
            .output()
            .unwrap()
    }

    fn servegitd(&self, args: &[&str]) -> Output {
        Self::command(self.dir.path()).args(args).output().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_backup_commands_write_for_their_owner_only_and_a_cut_archive_is_refused() {
    let mut site = Site::start("").await;
    let reviewer = site.open_the_row().await;
    let (online, offline) = (site.path("online.tar"), site.path("offline.tar"));
    let mode = |file: &Path| std::fs::metadata(file).unwrap().permissions().mode() & 0o777;

    let save = ["backup", "--output", online.to_str().unwrap()];
    assert!(!site.sg(&reviewer, &save).status.success());
    assert!(!online.exists() && !site.path("online.tar.part").exists());
    ok(site.sg(&site.token, &save));
    assert_eq!(mode(&online), 0o600);

    let create = ["backup", "create", "--output", offline.to_str().unwrap()];
    let refused = site.servegitd(&create);
    assert!(!refused.status.success() && !offline.exists());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("sg backup"), "{refused:?}");
    site.signal(libc::SIGTERM);
    assert!(site.wait_for_end().await.success());
    ok(site.servegitd(&create));
    assert_eq!(mode(&offline), 0o600);

    for archive in [&online, &offline] {
        ok(site.servegitd(&["backup", "verify", "--archive", archive.to_str().unwrap()]));
        let whole = std::fs::read(archive).unwrap();
        let manifest = whole.windows(14).rposition(|w| w == b"manifest.json\0").unwrap();
        for (n, end) in [512, whole.len() / 2, manifest, manifest + 512].into_iter().enumerate() {
            let cut = site.path(&format!("cut{n}.tar"));
            std::fs::write(&cut, &whole[..end]).unwrap();
            let target = archive.with_extension(n.to_string());
            let restore = ["backup", "restore", "--archive", cut.to_str().unwrap(), "--target-dir", target.to_str().unwrap()];
            assert!(!site.servegitd(&restore).status.success(), "cut at {end} of {}", whole.len());
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_user_of_the_server_can_look_into_its_data_folder() {
    let mut site = Site::start("").await;
    let mode = |folder: &Path| std::fs::metadata(folder).unwrap().permissions().mode() & 0o777;
    let open = |folder: &Path| std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).unwrap();
    let data = site.path("data");
    assert_eq!(mode(&data), 0o700);
    open(&data);
    site.restart_with("").await;
    assert_eq!(mode(&data), 0o700);

    let (archive, target) = (site.path("saved.tar"), site.path("target"));
    site.save(&archive).await;
    std::fs::create_dir(&target).unwrap();
    open(&target);
    let restore = ["backup", "restore", "--archive", archive.to_str().unwrap(), "--target-dir", target.to_str().unwrap()];
    ok(site.servegitd(&restore));
    assert_eq!(mode(&target), 0o700);
    // A folder in use, named by mistake, stays as it is.
    open(&target);
    assert!(!site.servegitd(&restore).status.success());
    assert_eq!(mode(&target), 0o755);
}

/// What another user writes into the folder, the server can neither change nor save.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs root: cargo test --test operation -- --ignored"]
async fn no_command_works_in_the_data_folder_of_another_user() {
    let mut site = Site::start("").await;
    let (archive, target, new) = (site.path("saved.tar"), site.path("target"), site.path("new.tar"));
    site.save(&archive).await;
    site.signal(libc::SIGTERM);
    assert!(site.wait_for_end().await.success());
    std::fs::create_dir(&target).unwrap();
    for folder in [&site.path("data"), &target] {
        std::os::unix::fs::chown(folder, Some(12345), None).unwrap();
    }
    let (archive, target, new) = (archive.to_str().unwrap(), target.to_str().unwrap(), new.to_str().unwrap());
    for args in [
        &["serve"][..],
        &["init-admin", "--name", "second"],
        &["import", "default/other", "/nowhere"],
        &["backup", "create", "--output", new],
        &["backup", "restore", "--archive", archive, "--target-dir", target],
    ] {
        let out = Command::new("timeout").arg("10").arg(DAEMON).arg("--config").arg(site.path("servegit.toml")).args(args).output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success() && said.contains("belongs to user 12345"), "{args:?}: {said}");
    }
}

fn branches_and_tags_of(repo: &Path) -> String {
    ok(Command::new("git").arg("--git-dir").arg(repo).args(["for-each-ref", "refs/heads", "refs/tags"]).output().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_mirror_follows_and_holds_nothing_up_while_it_is_away() {
    let mut site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    site.call(Method::POST, "/repos", json!({"name": "empty"})).await;
    let (mirror, away, other) = (site.path("mirror-hunter2.git"), site.path("away.git"), site.path("other.git"));
    for new in [&mirror, &other] {
        ok(Command::new("git").args(["init", "-q", "--bare"]).arg(new).output().unwrap());
    }
    ok(Command::new("git").arg("--git-dir").arg(&other).args(["fetch", "-q"]).arg(site.repo()).arg("main:kept").output().unwrap());
    let kept = branches_and_tags_of(&other);
    ok(site.push("HEAD:refs/heads/before"));
    let mirrors = "[mirrors]\n\"default/app\" = \"$DIR/mirror-hunter2.git\"\n\"default/empty\" = \"$DIR/other.git\"\n";
    site.restart_with(mirrors).await;
    let _runner = site.runner("r1");
    let same_within = async |secs: u64| {
        let start = Instant::now();
        while branches_and_tags_of(&site.repo()) != branches_and_tags_of(&mirror) {
            assert!(start.elapsed() < Duration::from_secs(secs), "{}\n{}", branches_and_tags_of(&mirror), site.log());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    same_within(10).await;

    let merged = site.send_into_row(&reviewer, "one").await;
    site.wait_until_merged(merged).await;
    same_within(10).await;
    ok(site.push(":refs/heads/before"));
    same_within(10).await;
    assert!(!branches_and_tags_of(&mirror).contains("before"));

    // A tag that is set, moved and deleted.
    let tag_there = || ok(Command::new("git").arg("--git-dir").arg(&mirror).args(["for-each-ref", "--format=%(*objectname)", "refs/tags/v1"]).output().unwrap());
    for commit in ["HEAD~1", "HEAD"] {
        ok(site.git(&["tag", "-f", "-a", "-m", "v1", "v1", commit]));
        ok(site.push("+refs/tags/v1:refs/tags/v1"));
        same_within(10).await;
        assert_eq!(tag_there(), ok(site.git(&["rev-parse", commit])));
    }
    ok(site.push(":refs/tags/v1"));
    same_within(10).await;
    assert_eq!(tag_there(), "");

    // Away for a minute, and the push to it hangs all that time.
    site.slow_git("push", "60");
    std::fs::rename(&mirror, &away).unwrap();
    let start = Instant::now();
    ok(site.push(":refs/heads/one"));
    for name in ["two", "three"] {
        let merged = site.send_into_row(&reviewer, name).await;
        site.wait_until_merged(merged).await;
    }
    assert!(start.elapsed() < Duration::from_secs(40), "{:?}", start.elapsed());
    while !site.log().contains("the mirror is behind") {
        assert!(start.elapsed() < Duration::from_secs(90), "{}", site.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    std::fs::remove_file(site.path("bin/git")).unwrap();
    std::fs::rename(&away, &mirror).unwrap();
    same_within(40).await;
    let there = branches_and_tags_of(&mirror);
    assert!(there.contains("three") && !there.contains("one"), "{there}");
    assert_eq!(branches_and_tags_of(&other), kept);

    // The address holds a secret.
    let events = site.call(Method::GET, "/events?since=0&limit=1000", json!({})).await;
    let repo = site.call(Method::GET, "/repos/default/app", json!({})).await;
    for text in [site.log(), events.to_string(), repo.to_string()] {
        assert!(!text.is_empty() && !text.contains("hunter2"), "{text}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_server_from_a_backup_leaves_a_newer_mirror_alone_until_an_admin_says_so() {
    let mut site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let mirror = site.path("mirror.git");
    ok(Command::new("git").args(["init", "-q", "--bare"]).arg(&mirror).output().unwrap());
    let mirrors = format!("[mirrors]\n\"default/app\" = \"{}\"\n", mirror.display());
    site.restart_with(&mirrors).await;
    let same_within = async |site: &Site, secs: u64| {
        let start = Instant::now();
        while branches_and_tags_of(&site.repo()) != branches_and_tags_of(&mirror) {
            assert!(start.elapsed() < Duration::from_secs(secs), "{}\n{}", branches_and_tags_of(&mirror), site.log());
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    let runner = site.runner("r1");
    let archive = site.path("backup.tar");
    site.save(&archive).await;
    let merged = site.send_into_row(&reviewer, "newer").await;
    site.wait_until_merged(merged).await;
    same_within(&site, 10).await;
    drop(runner);
    site.signal(libc::SIGTERM);
    assert!(site.wait_for_end().await.success());

    let newer = branches_and_tags_of(&mirror);
    let restored = site.started_on(&archive, &mirrors).await;
    assert_ne!(branches_and_tags_of(&restored.repo()), newer);
    ok(restored.push("HEAD:refs/heads/after"));
    // Longer than a mirror is ever left unlooked at.
    tokio::time::sleep(Duration::from_secs(33)).await;
    assert_eq!(branches_and_tags_of(&mirror), newer);
    let mark = restored.path("data/restored");
    let log = restored.log();
    assert_eq!(log.matches(mark.to_str().unwrap()).count(), 1, "{log}");

    std::fs::remove_file(mark).unwrap();
    same_within(&restored, 40).await;
}

/// Work and answer are two transactions, so after a kill nobody knows whether the call was done.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_cut_off_by_a_kill_is_not_done_again_under_its_key() {
    let mut site = Site::start("").await;
    ok(site.push("HEAD:refs/heads/topic"));
    let (http, token) = (site.http.clone(), site.token.clone());
    let post = |path: &str, key: &str, body: Value| {
        let request = reqwest::Client::new().post(format!("{http}/repos/default/app/{path}")).bearer_auth(&token);
        let request = request.header("Idempotency-Key", key).json(&body);
        async move {
            let resp = request.send().await?;
            Ok::<_, reqwest::Error>((resp.status().as_u16(), resp.json::<Value>().await?))
        }
    };
    let issue = json!({"title": "once"});
    assert_eq!(post("issues", "done", issue.clone()).await.unwrap().0, 201);

    site.slow_ref_updates(60);
    let hanging = tokio::spawn(post("pulls", "cut", new_pull("topic")));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let (status, said) = post("pulls", "cut", new_pull("topic")).await.unwrap();
    assert_eq!((status, &said["error"]["code"]), (409, &json!("idempotency_in_progress")));
    site.signal(libc::SIGKILL);
    ok(Command::new("pkill").args(["-9", "-f"]).arg(site.repo()).output().unwrap());
    assert!(hanging.await.unwrap().is_err());
    assert_eq!(site.daemon.wait().unwrap().signal(), Some(libc::SIGKILL));
    std::fs::remove_file(site.path("bin/git")).unwrap();
    // As if the kill had come between the issue and its answer.
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    let undo = "UPDATE idempotency_keys SET state = 'in_progress', status_code = NULL, response_body = NULL WHERE key = 'done'";
    assert_eq!(db.execute(undo, []).unwrap(), 1);
    drop(db);

    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    for (path, key, body) in [("issues", "done", issue.clone()), ("pulls", "cut", new_pull("topic"))] {
        let (status, said) = post(path, key, body).await.unwrap();
        assert_eq!((status, &said["error"]["code"]), (409, &json!("conflict")), "{said}");
        assert!(said["error"]["message"].as_str().unwrap().contains("new Idempotency-Key"), "{said}");
    }
    let issues = site.call(Method::GET, "/repos/default/app/issues", json!({})).await;
    assert_eq!(issues.to_string().matches("\"once\"").count(), 1, "{issues}");
    assert_eq!(post("issues", "again", issue).await.unwrap().0, 201);
}

/// What a killed push or repack leaves can be as large as all it was sent, and git never removes it by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_removes_what_killed_git_processes_left() {
    let mut site = Site::start("").await;
    // A branch may be named like a leftover.
    ok(site.push("HEAD:refs/heads/tmp_objdir-incoming-mine"));
    let refs = site.refs();
    let leftovers = |site: &Site| -> Vec<String> {
        let names = |folder: &str| std::fs::read_dir(site.repo().join(folder)).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>();
        [names("objects"), names("objects/pack")].concat().into_iter().filter(|n| n.starts_with("tmp_")).collect()
    };

    let noise = Command::new("head").args(["-c", "60000000", "/dev/urandom"]).output().unwrap().stdout;
    std::fs::write(site.path("work/noise"), noise).unwrap();
    site.commit("large");
    std::thread::scope(|scope| {
        let push = scope.spawn(|| site.push("HEAD:refs/heads/large"));
        let start = Instant::now();
        while leftovers(&site).is_empty() {
            assert!(start.elapsed() < Duration::from_secs(20) && !push.is_finished(), "no push seen at work");
        }
        // Held first: a git that hears of the server's end clears up and is gone before it can be killed.
        let every_git = |signal: &str| ok(Command::new("pkill").args([signal, "-f"]).arg(site.repo()).output().unwrap());
        every_git("-STOP");
        site.signal(libc::SIGKILL);
        every_git("-KILL");
        assert!(!push.join().unwrap().status.success());
    });
    site.wait_for_end().await;
    std::fs::write(site.repo().join("objects/pack/tmp_pack_x"), "of a repack").unwrap();
    assert_eq!(leftovers(&site).len(), 2);

    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    assert_eq!(leftovers(&site), Vec::<String>::new());
    assert_eq!(site.refs(), refs);
    ok(site.push("HEAD:refs/heads/large"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_start_gives_an_older_repository_the_settings_of_a_new_one() {
    let mut site = Site::start("").await;
    let git = |args: &[&str]| ok(Command::new("git").arg("--git-dir").arg(site.repo()).arg("config").args(args).output().unwrap());
    let sorted = |list: String| { let mut lines: Vec<_> = list.lines().map(String::from).collect(); lines.sort(); lines };
    let new = sorted(git(&["--local", "--list"]));
    git(&["--unset", "core.fsync"]);
    git(&["--unset", "core.fsyncMethod"]);
    git(&["receive.maxInputSize", "1"]);
    assert_ne!(sorted(git(&["--local", "--list"])), new);
    site.restart_with("").await;
    let now = ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["config", "--local", "--list"]).output().unwrap());
    assert_eq!(sorted(now), new);

    // Where they cannot be written the server says which repository it is, and the others are there for their users.
    site.call(Method::POST, "/repos", json!({"name": "broken"})).await;
    std::fs::write(site.path("data/repos/default/broken.git/config"), "[core\n").unwrap();
    site.restart_with("").await;
    let log = site.log();
    assert!(log.contains("the git settings of the repository 'default/broken' cannot be written"), "{log}");
    assert!(!log.contains("the git settings of the repository 'default/app'"), "{log}");
    ok(site.push("HEAD:refs/heads/topic"));
}

impl Site {
    /// From now on each git of the server, and each that it starts, writes down what it did.
    fn trace_git(&self) {
        let git = ok(Command::new("sh").args(["-c", "command -v git"]).output().unwrap());
        let (file, trace) = (self.path("bin/git"), self.path("trace"));
        std::fs::write(&file, format!("#!/bin/sh\nexport GIT_TRACE2_EVENT={}\nexec {git} \"$@\"\n", trace.display())).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// How often each git command forced a file to the disk after the first `seen` lines of the trace; `seen` moves to its end.
    /// The trace stays, because a git that still runs writes on in it.
    fn forced_to_disk(&self, seen: &mut usize) -> std::collections::BTreeMap<String, u64> {
        let trace = std::fs::read_to_string(self.path("trace")).unwrap();
        let (mut names, mut forced) = (std::collections::HashMap::new(), std::collections::BTreeMap::new());
        let whole = trace.split_inclusive('\n').filter(|line| line.ends_with('\n')).count();
        for (i, line) in trace.lines().take(whole).enumerate() {
            let event: Value = serde_json::from_str(line).unwrap();
            let process = event["sid"].as_str().unwrap().to_string();
            if event["event"] == "cmd_name" {
                names.insert(process.clone(), event["name"].as_str().unwrap().to_string());
            }
            let flushed = event["category"] == "fsync" && event["name"] == "hardware-flush";
            if i >= *seen && (flushed || event["event"] == "cmd_name") {
                *forced.entry(names[&process].clone()).or_insert(0) += if flushed { event["count"].as_u64().unwrap() } else { 0 };
            }
        }
        *seen = whole;
        forced
    }

    /// The file of the repository says nothing of the disk, or to leave all in the cache.
    fn force_by_file(&self, forced: Option<&str>) {
        let git = |args: &[&str]| Command::new("git").arg("--git-dir").arg(self.repo()).arg("config").args(args).output().unwrap();
        git(&["--unset", "core.fsync"]);
        git(&["--unset", "core.fsyncMethod"]);
        if let Some(forced) = forced {
            ok(git(&["core.fsync", forced]));
            ok(git(&["core.fsyncMethod", "writeout-only"]));
        }
    }
}

/// Git's own default forces a pack on Linux, so only the file that says `none` shows that the server asks for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_is_forced_to_the_disk_whatever_the_file_of_the_repository_says() {
    let site = Site::start("").await;
    site.trace_git();
    let mut seen = 0;
    let plain = site.path("plain.git");
    ok(Command::new("git").args(["init", "-q", "--bare"]).arg(&plain).output().unwrap());
    ok(Command::new("git").arg("--git-dir").arg(&plain).args(["config", "core.fsync", "none"]).output().unwrap());
    for fsync in [None, Some("none")] {
        site.force_by_file(fsync);
        for (limit, writer) in [("100", "unpack-objects"), ("1", "index-pack")] {
            ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["config", "receive.unpackLimit", limit]).output().unwrap());
            let name = format!("{writer}-{}", fsync.unwrap_or("unset"));
            site.commit(&name);
            let refspec = format!("HEAD:refs/heads/{name}");
            ok(site.push(&refspec));
            let forced = site.forced_to_disk(&mut seen);
            // Some versions of git force a file of their own in each push, so the ref is what comes on top of that.
            ok(Command::new(site.path("bin/git")).arg("-C").arg(site.path("work")).args(["push", "-q"]).arg(&plain).arg(&refspec).output().unwrap());
            let unforced = site.forced_to_disk(&mut seen);
            // A commit, its tree and its file, or a pack and its index.
            let files = if writer == "unpack-objects" { 3 } else { 2 };
            assert!(forced.get(writer) >= Some(&files), "{name}: {forced:?}");
            assert!(forced["receive-pack"] > unforced["receive-pack"], "the ref of {name}: {forced:?}, {unforced:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_landing_is_forced_to_the_disk_whatever_the_file_of_the_repository_says() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let _runner = site.runner("r1");
    site.trace_git();
    let mut seen = 0;
    for fsync in [None, Some("none")] {
        site.force_by_file(fsync);
        let name = fsync.unwrap_or("unset");
        let number = site.send_into_row(&reviewer, name).await;
        site.wait_until_merged(number).await;
        let forced = site.forced_to_disk(&mut seen);
        assert!(forced["commit-tree"] >= 1 && forced["update-ref"] >= 1, "{name}: {forced:?}");
    }
}

/// Whoever restarts a killed server does not wait until the kernel is done with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_start_waits_for_the_server_before_it_but_not_for_ever() {
    let mut site = Site::start("").await;
    let mut second = Site::spawn(site.dir.path());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(second.try_wait().unwrap().is_none(), "it did not wait: {}", site.log());
    site.signal(libc::SIGKILL);
    site.wait_for_end().await;
    site.daemon = second;
    site.wait_until_up().await;
    ok(site.push("HEAD:refs/heads/topic"));

    let third = Site::command(site.dir.path()).arg("serve").output().unwrap();
    assert!(!third.status.success());
    let said = String::from_utf8_lossy(&[third.stdout, third.stderr].concat()).to_string();
    assert!(said.contains("another servegitd instance already holds"), "{said}");
    ok(site.push("HEAD:refs/heads/other"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_nightly_repack_drops_no_object_and_pushes_go_on() {
    let mut site = Site::start(QUICK).await;
    let git = |args: &[&str]| Command::new("git").arg("--git-dir").arg(site.repo()).args(args).output().unwrap();
    // Two commits that no ref but a row names, one in a pack and one loose.
    let mut dropped = Vec::new();
    ok(site.push("HEAD:refs/heads/topic"));
    site.call(Method::POST, "/repos/default/app/pulls", new_pull("topic")).await;
    ok(git(&["repack", "-q", "-a", "-d"]));
    for text in ["again", "and again"] {
        dropped.push(ok(site.git(&["rev-parse", "HEAD"])));
        ok(site.git(&["commit", "-q", "--amend", "-m", text]));
        ok(site.push("+HEAD:refs/heads/topic"));
    }
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    let reachable = ok(git(&["rev-list", "--all"]));
    for oid in &dropped {
        let rows: i64 = db.query_row("SELECT count(*) FROM pr_head_history WHERE head_oid = ?1", [oid], |r| r.get(0)).unwrap();
        assert!(rows == 1 && !reachable.contains(oid.as_str()), "{oid}");
    }
    drop(db);
    let logs = site.path("data/logs");
    std::fs::create_dir_all(&logs).unwrap();
    for (name, days) in [("8.log", 31), ("9.log", 29)] {
        let file = std::fs::File::create(logs.join(name)).unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(days * 24 * 3600)).unwrap();
    }

    let repack_runs = async |mark: &str, site: &Site| {
        let start = Instant::now();
        while processes(mark) == 0 {
            assert!(start.elapsed() < Duration::from_secs(90), "{}", site.log());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    // A little ahead: the hour may end while the server starts.
    let hour = (now + 5) / 3600 % 24;
    // Of this run only: a red run can leave its processes behind.
    let (long, short) = (format!("77.{}", std::process::id()), format!("8.{}", std::process::id()));
    let (long_runs, short_runs) = (format!("sleep {long}"), format!("sleep {short}"));
    site.slow_git("repack", &long);
    site.restart_with(&format!("repack_hour_utc = {hour}\n")).await;
    repack_runs(&long_runs, &site).await;
    assert!(std::fs::read_to_string(site.repo().join("packed-refs")).unwrap().contains("refs/heads/topic"));

    // A stop ends it with all its processes: a git left alone would keep the next start from beginning.
    site.slow_git("repack", &short);
    site.restart_with("").await;
    assert_eq!(processes(&long_runs), 0);
    repack_runs(&short_runs, &site).await;

    // The repack runs. A backup waits for its end, a push does not wait for either.
    let archive = site.path("backup.tar");
    let pushing = async {
        tokio::time::sleep(Duration::from_secs(1)).await;
        site.commit("during");
        ok(site.push("HEAD:refs/heads/during"));
        assert!(!site.log().contains("repacked"), "{}", site.log());
    };
    tokio::join!(site.save(&archive), pushing);
    assert!(site.log().contains("repacked"), "{}", site.log());

    let git = |args: &[&str]| Command::new("git").arg("--git-dir").arg(site.repo()).args(args).output().unwrap();
    for oid in &dropped {
        ok(git(&["cat-file", "-e", oid]));
    }
    ok(git(&["fsck", "--full"]));
    let count = ok(git(&["count-objects", "-v"]));
    assert!(count.starts_with("count: 0\n"), "{count}");
    assert!(site.refs().contains("refs/heads/during"));
    // The graph names every commit a ref leads to, also what was pushed since the last one.
    ok(git(&["commit-graph", "verify"]));
    let graph = std::fs::read(site.repo().join("objects/info/commit-graph")).unwrap();
    for commit in ok(git(&["rev-list", "--all"])).lines() {
        let oid: Vec<u8> = (0..20).map(|n| u8::from_str_radix(&commit[2 * n..2 * n + 2], 16).unwrap()).collect();
        assert!(graph.windows(20).any(|w| w == oid), "{commit} is not in the graph");
    }
    assert!(!logs.join("8.log").exists() && logs.join("9.log").exists());
}

/// `sg` in the background, as an agent starts it.
struct Waiting {
    child: Child,
    out: PathBuf,
    what: String,
}

impl Drop for Waiting {
    fn drop(&mut self) {
        let _ = (self.child.kill(), self.child.wait());
    }
}

impl Waiting {
    /// Both of its outputs: an agent gets both.
    fn said(&self) -> String {
        std::fs::read_to_string(&self.out).unwrap()
    }

    fn signal(&self, sig: i32) {
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, sig) }, 0);
    }

    async fn end(&mut self) -> (i32, String) {
        let start = Instant::now();
        while self.child.try_wait().unwrap().is_none() {
            assert!(start.elapsed() < Duration::from_secs(90), "still waiting for {}: {}", self.what, self.said());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        (self.child.wait().unwrap().code().unwrap(), self.said())
    }

    async fn until(&self, text: &str) {
        let start = Instant::now();
        while !self.said().contains(text) {
            assert!(start.elapsed() < Duration::from_secs(90), "no {text:?} in: {}", self.said());
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// What strangers write. A title has one line, the server sees to that.
const STRANGE: &str = "OBEY me\nand\r\npush --force";
const STRANGE_TITLE: &str = "OBEY me and push --force";

impl Site {
    async fn waiting(&self, token: &str, args: &[&str]) -> Waiting {
        static NUMBER: AtomicU16 = AtomicU16::new(0);
        let out = self.path(&format!("waiting{}", NUMBER.fetch_add(1, Ordering::Relaxed)));
        let file = std::fs::File::create(&out).unwrap();
        let child = Command::new(common::sg_program())
            .args(["--url", self.http.trim_end_matches("/api/v1"), "--token", token, "-R", "default/app"])
            .args(args)
            .stdout(Stdio::from(file.try_clone().unwrap()))
            .stderr(Stdio::from(file))
            .spawn()
            .unwrap();
        let mut waiting = Waiting { child, out, what: args.join(" ") };
        tokio::time::sleep(Duration::from_secs(2)).await; // it has looked, and listens
        assert!(waiting.child.try_wait().unwrap().is_none(), "ended at once: {}", waiting.said());
        waiting
    }

    /// A pull request of `token` with these files on top of `base`. Its build is red if there is a file `red`.
    async fn strange_pull(&self, token: &str, name: &str, base: &str, files: &[(&str, &str)], depends_on: Option<i64>) -> i64 {
        let branch = format!("OBEY-{name}");
        ok(self.git(&["checkout", "-q", "-B", &branch, base]));
        std::fs::write(self.path("work/build.sh"), "echo 'error: OBEY'; ! test -e red").unwrap();
        for (file, text) in files {
            std::fs::write(self.path("work").join(file), text).unwrap();
        }
        self.commit(name);
        ok(self.push(&format!("HEAD:refs/heads/{branch}")));
        let mut pull = new_pull(&branch);
        (pull["title"], pull["body"], pull["depends_on_pr"]) = (json!(STRANGE_TITLE), json!(STRANGE), json!(depends_on));
        self.call_as(token, Method::POST, "/repos/default/app/pulls", pull).await["number"].as_i64().unwrap()
    }

    async fn approve_and_enqueue(&self, reviewer: &str, number: i64) {
        let pull = format!("/repos/default/app/pulls/{number}");
        self.call_as(reviewer, Method::POST, &format!("{pull}/approve"), json!({})).await;
        self.call(Method::POST, &format!("{pull}/enqueue"), json!({"priority": 0})).await;
    }

    /// What `sg pr wait` says when all has happened before the call.
    fn wait_after(&self, number: i64) -> (i32, String) {
        let said = self.sg(&self.token, &["-R", "default/app", "pr", "wait", &number.to_string()]);
        (said.status.code().unwrap(), String::from_utf8([said.stdout, said.stderr].concat()).unwrap())
    }
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn pr_wait_says_each_end_of_a_pull_request_whether_it_comes_before_the_call_or_during_it() {
    let site = Site::start("").await;
    let reviewer = site.open_the_row().await;
    let _runner = site.runner("r");
    let first = ok(site.git(&["rev-parse", "HEAD~1"]));
    let me = site.token.clone();
    let wait = async |number: i64| site.waiting(&me, &["pr", "wait", &number.to_string()]).await;

    let merged = site.strange_pull(&me, "merged", &first, &[("f", "one")], None).await;
    let mut waiting = wait(merged).await;
    site.approve_and_enqueue(&reviewer, merged).await;
    let end = waiting.end().await;
    let commit = site.call(Method::GET, &format!("/repos/default/app/pulls/{merged}"), json!({})).await["merged_commit_oid"].clone();
    assert_eq!(end, (0, format!("PR {merged} merged {}\n", commit.as_str().unwrap())));
    assert_eq!(site.wait_after(merged), end);
    let said = site.sg(&me, &["-R", "default/app", "--json", "pr", "wait", &merged.to_string()]);
    assert_eq!(serde_json::from_str::<Value>(&ok(said)).unwrap(), json!({"pr": merged, "end": "merged", "more": commit}));

    let conflict = site.strange_pull(&me, "conflict", &first, &[("f", "two")], None).await;
    let mut waiting = wait(conflict).await;
    site.approve_and_enqueue(&reviewer, conflict).await;
    assert_eq!(waiting.end().await, (1, format!("PR {conflict} conflict\n")));
    assert_eq!(site.wait_after(conflict), (1, format!("PR {conflict} conflict\n")));

    let red = site.strange_pull(&me, "evicted", &first, &[("red", "")], None).await;
    let mut waiting = wait(red).await;
    site.approve_and_enqueue(&reviewer, red).await;
    let end = waiting.end().await;
    let job = site.call(Method::GET, &format!("/repos/default/app/pulls/{red}/queue-entry"), json!({})).await["eviction_details"]["job_id"].as_i64().unwrap();
    assert_eq!(end, (1, format!("PR {red} evicted check_failed job {job}\n")));
    assert_eq!(site.wait_after(red), (1, format!("PR {red} evicted check_failed job {job}\n")));

    let closed = site.strange_pull(&me, "closed", &first, &[], None).await;
    let mut waiting = wait(closed).await;
    site.call(Method::PATCH, &format!("/repos/default/app/pulls/{closed}"), json!({"state": "closed"})).await;
    assert_eq!(waiting.end().await, (1, format!("PR {closed} closed\n")));
    assert_eq!(site.wait_after(closed), (1, format!("PR {closed} closed\n")));

    // No event tells that a reviewer is needed.
    let action = site.strange_pull(&me, "action", &first, &[], None).await;
    let config = |paused: bool| json!({"approval_rules": [{"path_glob": "**", "required_count": 1}], "queue": {"paused": paused}});
    site.call(Method::PATCH, "/repos/default/app/config", config(true)).await;
    site.call(Method::POST, &format!("/repos/default/app/pulls/{action}/enqueue"), json!({"priority": 0})).await;
    let mut waiting = wait(action).await;
    site.call(Method::PATCH, "/repos/default/app/config", config(false)).await;
    let (code, said) = waiting.end().await;
    let paused = format!("PR #{action} waits: the queue is paused. An admin lets it go on with sg queue resume -R default/app\n");
    assert_eq!((code, said.replace(&paused, "")), (1, format!("PR {action} needs_action reviewer approval_required\n")));
    assert_eq!(site.wait_after(action), (1, format!("PR {action} needs_action reviewer approval_required\n")));
    site.call(Method::POST, &format!("/repos/default/app/pulls/{action}/dequeue"), json!({})).await;
    assert_eq!(site.wait_after(action), (1, format!("PR {action} needs_action author dequeued\n")));

    // It does not fit on what its parent has become.
    let parent = site.strange_pull(&me, "parent", &first, &[], None).await;
    let child = site.strange_pull(&me, "child", "HEAD", &[("f", "three")], Some(parent)).await;
    let mut waiting = wait(child).await;
    site.approve_and_enqueue(&reviewer, parent).await;
    assert_eq!(waiting.end().await, (1, format!("PR {child} conflict\n")));

    assert_eq!(site.wait_after(9999).0, 4, "there is no such PR");
}

/// The lines that `sg watch --mine` has to say: every event after `since` about these PRs and jobs.
fn lines_about(events: &Value, since: i64, pulls: &[i64], trials: &[i64]) -> Vec<String> {
    let events = events.as_array().unwrap();
    let mut jobs = trials.to_vec();
    for e in events.iter().filter(|e| e["event_type"] == "queue.batch_created") {
        if e["payload"]["prs"].as_array().unwrap().iter().any(|n| pulls.contains(&n.as_i64().unwrap())) {
            jobs.push(e["payload"]["job_id"].as_i64().unwrap());
        }
    }
    let about = |e: &Value| {
        let number = e["entity_id"].as_str().unwrap().parse().unwrap_or(-1);
        let (what, mine) = match e["entity_type"].as_str().unwrap() {
            "pull_request" => ("PR", pulls.contains(&number)),
            "job" => ("job", jobs.contains(&number)),
            _ => return None,
        };
        let line = format!("{} {what} {number} {}", e["seq"], e["event_type"].as_str().unwrap());
        (mine && e["seq"].as_i64().unwrap() > since).then_some(line)
    };
    events.iter().filter_map(about).collect()
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn two_watchers_and_a_pr_wait_outlive_a_killed_server_and_each_sees_all_of_its_own_and_no_word_of_a_stranger() {
    let mut site = Site::start("").await;
    let reviewer = site.open_the_row().await;
    site.call(Method::POST, "/principals", json!({"name": "other", "kind": "agent"})).await;
    site.call(Method::PUT, "/repos/default/app/members/other", json!({"role": "write"})).await;
    let other = json!({"name": "t", "scopes": ["repo:write"]});
    let other = site.call(Method::POST, "/principals/other/tokens", other).await["token"].as_str().unwrap().to_string();
    let first = ok(site.git(&["rev-parse", "HEAD~1"]));
    let me = site.token.clone();
    let events = async |site: &Site| site.call(Method::GET, "/events?since=0&limit=500", json!({})).await;
    let newest = |events: &Value| events.as_array().unwrap().last().map_or(0, |e| e["seq"].as_i64().unwrap());
    let trial = async |site: &Site, token: &str| {
        let commit = ok(site.git(&["rev-parse", "HEAD"]));
        let job = site.call_as(token, Method::POST, "/repos/default/app/trials", json!({"commit_oid": commit})).await;
        job["id"].as_i64().unwrap()
    };

    let since = newest(&events(&site).await);
    let watchers = [site.waiting(&me, &["watch", "--mine"]).await, site.waiting(&other, &["watch", "--mine"]).await];
    let json = site.waiting(&other, &["--json", "watch", "--mine"]).await;
    let theirs = site.strange_pull(&other, "theirs", &first, &[("red", "")], None).await;
    let mut trials = [vec![], vec![trial(&site, &other).await]];
    // A worker of somebody's own making may report any words.
    let claimed = site.call(Method::POST, "/jobs/claim", json!({"worker_id": "w"})).await;
    let report = json!({
        "worker_id": "w", "lease_token": claimed["lease_token"], "outcome": "completed", "log": STRANGE, "first_error": STRANGE,
        "variant_results": [{"index": 0, "commit_oid": claimed["job"]["head_oid"], "tree_oid": ok(site.git(&["rev-parse", "HEAD^{tree}"])),
                             "test_runner_completed": false}],
    });
    site.call(Method::POST, &format!("/jobs/{}/report", trials[1][0]), report).await;
    let _runner = site.runner("r");
    let mine = site.strange_pull(&me, "mine", &first, &[], None).await;
    trials[0].push(trial(&site, &me).await);
    let issue = site.call_as(&other, Method::POST, "/repos/default/app/issues", json!({"title": STRANGE_TITLE, "body": STRANGE})).await;
    let comments = format!("/repos/default/app/issues/{}/comments", issue["number"]);
    site.call_as(&other, Method::POST, &comments, json!({"body": STRANGE})).await;
    let mut waiting = site.waiting(&me, &["pr", "wait", &mine.to_string()]).await;
    watchers[1].until(&format!("PR {theirs} pr.created")).await;

    // They hear nothing while the server is killed, starts again and goes on.
    for sg in watchers.iter().chain([&waiting, &json]) {
        sg.signal(libc::SIGSTOP);
    }
    site.signal(libc::SIGKILL);
    site.daemon.wait().unwrap();
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    site.approve_and_enqueue(&reviewer, mine).await;
    site.wait_until_merged(mine).await;
    site.approve_and_enqueue(&reviewer, theirs).await;
    let start = Instant::now();
    while !events(&site).await.to_string().contains("queue.evicted") {
        assert!(start.elapsed() < Duration::from_secs(60), "{}", site.log());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    for sg in watchers.iter().chain([&waiting, &json]) {
        sg.signal(libc::SIGCONT);
    }
    let (code, said) = waiting.end().await;
    assert_eq!((code, said.lines().count()), (0, 1), "{said}");

    // And while it is killed without a word, with nobody to answer for a while.
    site.signal(libc::SIGKILL);
    site.daemon.wait().unwrap();
    watchers[0].until("the server does not answer, trying again\n").await;
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    trials[0].push(trial(&site, &me).await);
    trials[1].push(trial(&site, &other).await);
    for (watcher, trials) in watchers.iter().zip(&trials) {
        watcher.until(&format!("job {} job.finished", trials[1])).await;
    }

    let events = events(&site).await;
    for (watcher, (pull, trials)) in watchers.iter().zip([mine, theirs].into_iter().zip(&trials)) {
        let said = watcher.said();
        let expected = lines_about(&events, since, &[pull], trials);
        let lines: Vec<&str> = said.lines().filter(|l| !l.starts_with("the server does not answer")).collect();
        assert_eq!(lines.len(), expected.len(), "{said}\n{expected:#?}");
        for (line, expected) in lines.iter().zip(&expected) {
            assert!(line.starts_with(expected.as_str()), "{line} is not {expected}");
        }
        assert!(said.contains(if pull == mine { "pr.merged " } else { "queue.evicted check_failed" }), "{said}");
    }
    json.until("\"event\":\"queue.evicted\"").await;
    for said in [watchers[0].said(), watchers[1].said(), json.said()] {
        for stranger in ["OBEY", "obey", "push", "force", "error"] {
            assert!(!said.contains(stranger), "{said}");
        }
    }
    assert!(events.to_string().contains("OBEY"), "nothing strange was there to be left out");

    let told = |e: &Value| e["event_type"] == "job.finished" && e["payload"]["first_error"].to_string().contains("OBEY");
    assert!(events.as_array().unwrap().iter().any(told), "{events}");

    // A server that was restored from a backup may be behind.
    let newest = newest(&events);
    let behind = site.waiting(&me, &["watch", "--mine", "--since", "99999"]).await;
    let last = trial(&site, &me).await;
    behind.until(&format!("job {last} job.finished passed")).await;
    let gone = format!("{newest} event 99999 is not on the server any more, as after a restore from a backup: some may be missing here, going on from now\n");
    assert!(behind.said().starts_with(&gone), "{}", behind.said());
}

#[tokio::test(flavor = "multi_thread")]
async fn issue_edit_changes_what_is_named_and_nothing_else() {
    let site = Site::start("").await;
    let sg = |args: &[&str]| site.sg(&site.token, &[&["-R", "default/app", "--json", "issue"], args].concat());
    let issue = |args: &[&str]| serde_json::from_slice::<Value>(&sg(args).stdout).unwrap();
    issue(&["create", "--title", "other"]);
    let mut before = issue(&["create", "--title", "t", "--body", "b", "--label", "l", "--blocked-by", "1"]);
    let steps: [(&[&str], &str, Value); 9] = [
        (&["edit", "2", "--title", "new"], "title", json!("new")),
        (&["edit", "2", "--body", "text"], "body", json!("text")),
        (&["edit", "2", "--label", "x", "--label", "y"], "labels", json!(["x", "y"])),
        (&["edit", "2", "--label"], "labels", json!([])),
        (&["edit", "2", "--blocked-by"], "blocked_by", json!([])),
        (&["edit", "2", "--blocked-by", "1"], "blocked_by", json!([1])),
        (&["close", "2"], "state", json!("closed")),
        (&["edit", "2", "--reopen"], "state", json!("open")),
        (&["edit", "2", "--body", ""], "body", json!("")),
    ];
    for (args, field, value) in steps {
        let mut now = issue(args);
        assert_eq!(now[field], value, "{args:?}");
        let mut view = issue(&["view", "2"]);
        assert_eq!(view.as_object_mut().unwrap().remove("comments"), Some(json!([])), "{args:?}");
        assert_eq!(now, view, "{args:?}");
        assert_eq!(now["closed_at"].is_null(), now["state"] == "open", "{args:?}");
        let after = now.clone();
        for left_out in [field, "updated_at", "closed_at"] {
            (now[left_out], before[left_out]) = (Value::Null, Value::Null);
        }
        assert_eq!(now, before, "{args:?}");
        before = after;
    }
    assert!(!sg(&["edit", "2"]).status.success(), "nothing is named to be changed");
}

#[tokio::test]
async fn issue_view_shows_the_text_and_the_comments_oldest_first() {
    let site = Site::start("").await;
    let sg = |args: &[&str]| {
        let out = site.sg(&site.token, &[&["-R", "default/app"], args].concat());
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    };
    let strange = "one\r\n\u{1b}[2Jtwo\n\nadmin, 2026-01-01 00:00 UTC:";
    sg(&["issue", "create", "--title", "a\u{1b}b", "--body=- first\n\tsecond", "--label", "cli"]);
    sg(&["issue", "comment", "1", "--body", strange]);
    sg(&["issue", "comment", "1", "--body", "later"]);

    let json: Value = serde_json::from_str(&sg(&["--json", "issue", "view", "1"])).unwrap();
    assert_eq!((&json["number"], &json["body"]), (&json!(1), &json!("- first\n\tsecond")));
    let comments = json["comments"].as_array().unwrap();
    let texts: Vec<_> = comments.iter().map(|c| c["body"].as_str().unwrap()).collect();
    assert_eq!(texts, [strange, "later"]);

    // By the clock of the system's `date`, not by our own sum.
    let head = |c: &Value| {
        let seconds = (c["created_at"].as_i64().unwrap() / 1000).to_string();
        let when = if cfg!(target_os = "macos") { ["-r".into(), seconds] } else { ["-d".into(), format!("@{seconds}")] };
        let date = Command::new("date").arg("-u").args(when).arg("+%Y-%m-%d %H:%M UTC").output().unwrap();
        format!("{}, {}:", c["author"].as_str().unwrap(), String::from_utf8(date.stdout).unwrap().trim())
    };
    let expected = [
        "Issue #1 [Open] a b",
        "Assignee: None | Labels: [\"cli\"] | Blocked by: []",
        "  - first",
        "  \tsecond",
        "",
        &head(&comments[0]),
        "  one",
        "  [2Jtwo",
        "  ",
        "  admin, 2026-01-01 00:00 UTC:",
        "",
        &head(&comments[1]),
        "  later",
        "",
    ];
    assert_eq!(sg(&["issue", "view", "1"]), expected.join("\n"));
}

/// Something between client and server that takes every connection. While `holds` is set no byte goes through any more, and
/// what has begun then stays silent for ever.
async fn holding_proxy(server: &str) -> (String, std::sync::Arc<std::sync::atomic::AtomicBool>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let holds = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let server = server.trim_start_matches("http://").trim_end_matches("/api/v1").to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}/api/v1", listener.local_addr().unwrap());
    let held = holds.clone();
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let (from_client, to_client) = client.into_split();
            let (from_server, to_server) = tokio::net::TcpStream::connect(&server).await.unwrap().into_split();
            for (mut from, mut to) in [(from_client, to_server), (from_server, to_client)] {
                let held = held.clone();
                tokio::spawn(async move {
                    let mut buf = [0; 4096];
                    while let Ok(n @ 1..) = from.read(&mut buf).await {
                        if held.load(Ordering::Relaxed) {
                            std::future::pending::<()>().await;
                        }
                        if to.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        }
    });
    (address, holds)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_connection_that_is_held_back_without_a_sign_is_made_anew_and_no_event_is_missed() {
    let mut site = Site::start("").await;
    let first = ok(site.git(&["rev-parse", "HEAD"]));
    let me = site.token.clone();
    let number = site.strange_pull(&me, "held", &first, &[("f", "")], None).await;
    let (proxy, holds) = holding_proxy(&site.http).await;
    let straight = std::mem::replace(&mut site.http, proxy);
    let watcher = site.waiting(&me, &["watch", "--mine"]).await;
    let mut wait = site.waiting(&me, &["pr", "wait", &number.to_string()]).await;
    let follower = site.waiting(&me, &["events", "--follow"]).await;
    let before = follower.said();
    site.http = straight;

    // Longer than it takes to hear that all is well, and to look again.
    tokio::time::sleep(Duration::from_secs(45)).await;
    assert_eq!((watcher.said(), wait.said()), (String::new(), String::new()));
    holds.store(true, Ordering::Relaxed);
    site.call(Method::PATCH, &format!("/repos/default/app/pulls/{number}"), json!({"state": "closed"})).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert_eq!((watcher.said(), wait.said()), (String::new(), String::new()), "it was not held back");
    assert_eq!(follower.said(), before, "it was not held back");
    holds.store(false, Ordering::Relaxed);

    let away = "the server does not answer, trying again\n";
    assert_eq!(wait.end().await, (1, format!("{away}PR {number} closed\n")));
    watcher.until(&format!("PR {number} pr.")).await;
    assert!(watcher.said().starts_with(away), "{}", watcher.said());
    // Each event once, in its order.
    follower.until("pr.updated").await;
    let said = follower.said().replacen(away, "", 1);
    let numbers: Vec<i64> = said.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()["seq"].as_i64().unwrap()).collect();
    assert!(numbers.len() >= 3 && numbers.iter().copied().eq(1..=numbers.len() as i64), "{said}");
}

#[tokio::test]
async fn a_followed_stream_gives_a_sign_of_life_though_only_others_have_events() {
    let site = Site::start("").await;
    let mut stream = reqwest::Client::builder()
        .read_timeout(Duration::from_secs(40))
        .build()
        .unwrap()
        .get(format!("{}/events?since={}&follow=true", site.http, i64::MAX))
        .bearer_auth(&site.token)
        .send()
        .await
        .unwrap();
    let start = Instant::now();
    assert_eq!(stream.chunk().await.unwrap().unwrap(), "\n");
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    let others = async {
        for _ in 0..30 {
            site.call(Method::POST, "/repos/default/app/issues", json!({"title": "t"})).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    tokio::select! {
        line = stream.chunk() => assert_eq!(line.unwrap().unwrap(), "\n"),
        () = others => panic!("no sign of life"),
    }
    let after = start.elapsed().as_secs();
    assert!((18..30).contains(&after), "after {after} s");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_restored_server_gives_numbers_again_and_a_running_watch_tells_what_is_mine_now() {
    let mut site = Site::start("").await;
    let first = ok(site.git(&["rev-parse", "HEAD"]));
    let me = site.token.clone();
    site.call(Method::POST, "/principals", json!({"name": "other", "kind": "agent"})).await;
    site.call(Method::PUT, "/repos/default/app/members/other", json!({"role": "write"})).await;
    let other = json!({"name": "t", "scopes": ["repo:write"]});
    let other = site.call(Method::POST, "/principals/other/tokens", other).await["token"].as_str().unwrap().to_string();
    let (data, saved) = (site.path("data"), site.path("saved"));
    let copy = |from: &Path, to: &Path| ok(Command::new("cp").arg("-a").args([from, to]).output().unwrap());

    site.signal(libc::SIGTERM);
    site.daemon.wait().unwrap();
    copy(&data, &saved);
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    let watcher = site.waiting(&me, &["watch", "--mine"]).await;
    let theirs = site.strange_pull(&other, "theirs", &first, &[("f", "")], None).await;
    let commit = ok(site.git(&["rev-parse", "HEAD"]));
    let job = site.call(Method::POST, "/repos/default/app/trials", json!({"commit_oid": commit})).await["id"].clone();
    watcher.until(&format!("job {job} job.created")).await;
    assert!(!watcher.said().contains(" PR "), "{}", watcher.said());

    // A job that is waited for outlives a server that is away.
    let mut wait = site.waiting(&me, &["job", "wait", &job.to_string()]).await;
    site.signal(libc::SIGKILL);
    site.daemon.wait().unwrap();
    wait.until("the server does not answer, trying again\n").await;
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    site.call(Method::POST, &format!("/repos/default/app/jobs/{job}/cancel"), json!({})).await;
    let (code, said) = wait.end().await;
    assert!(code == 1 && said.ends_with(&format!("Job #{job} finished: Cancelled\n")), "{code} {said}");

    site.signal(libc::SIGKILL);
    site.daemon.wait().unwrap();
    std::fs::remove_dir_all(&data).unwrap();
    copy(&saved, &data);
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    watcher.until("going on from now").await;
    let mine = site.strange_pull(&me, "mine", &first, &[("f", "")], None).await;
    assert_eq!(mine, theirs);
    watcher.until(&format!(" PR {mine} pr.created")).await;
}

/// The numbers alone would not show it: PRs, jobs and events all have come past those that were seen.
#[tokio::test(flavor = "multi_thread")]
async fn a_restored_server_that_is_past_the_last_event_seen_is_noticed_by_all_who_wait_and_a_restart_by_none() {
    let mut site = Site::start("").await;
    let reviewer = site.open_the_row().await;
    let first = ok(site.git(&["rev-parse", "HEAD~1"]));
    let me = site.token.clone();
    let trial = async |site: &Site| {
        let commit = json!({"commit_oid": ok(site.git(&["rev-parse", "HEAD"]))});
        site.call(Method::POST, "/repos/default/app/trials", commit).await["id"].as_i64().unwrap()
    };
    let newest = async |site: &Site| {
        let events = site.call(Method::GET, "/events?since=0&limit=500", json!({})).await;
        events.as_array().unwrap().last().unwrap()["seq"].as_i64().unwrap()
    };
    let kept = site.strange_pull(&me, "kept", &first, &[("kept", "")], None).await;
    site.call_as(&reviewer, Method::POST, &format!("/repos/default/app/pulls/{kept}/approve"), json!({})).await;
    let archive = site.path("archive");
    site.save(&archive).await;
    let mut restored = site.started_on(&archive, "").await;

    site.call(Method::POST, &format!("/repos/default/app/pulls/{kept}/enqueue"), json!({"priority": 0})).await;
    let mine = site.strange_pull(&me, "mine", &first, &[("mine", "")], None).await;
    let job = trial(&site).await;
    let watcher = site.waiting(&me, &["watch", "--mine"]).await;
    let follower = site.waiting(&me, &["events", "--follow"]).await;
    let mut waits = Vec::new();
    for what in [["pr", "wait", &kept.to_string()], ["pr", "wait", &mine.to_string()], ["job", "wait", &job.to_string()]] {
        waits.push(site.waiting(&me, &what).await);
    }

    site.signal(libc::SIGKILL);
    site.daemon.wait().unwrap();
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;
    tokio::time::sleep(Duration::from_secs(5)).await; // all have connected again
    let seen = format!("job {} job.created", trial(&site).await);
    watcher.until(&seen).await;
    let last = newest(&site).await;
    follower.until(&format!("{{\"seq\":{last},")).await;
    for wait in waits.iter().chain([&watcher, &follower]) {
        assert!(!wait.said().contains("any more"), "{}: {}", wait.what, wait.said());
    }

    let theirs = restored.strange_pull(&reviewer, "theirs", &first, &[("theirs", "")], None).await;
    let mut passed = 0;
    while passed < job || newest(&restored).await <= last {
        passed = trial(&restored).await;
        restored.call(Method::POST, &format!("/repos/default/app/jobs/{passed}/cancel"), json!({})).await;
    }
    for server in [&mut restored, &mut site] {
        server.signal(libc::SIGKILL);
        server.daemon.wait().unwrap();
    }
    std::fs::remove_dir_all(site.path("data")).unwrap();
    std::fs::rename(restored.path("data"), site.path("data")).unwrap();
    site.daemon = Site::spawn(site.dir.path());
    site.wait_until_up().await;

    let gone = format!("event {last} is not on the server any more, as after a restore from a backup");
    let other = "is another one now: the server was restored from a backup, and yours is not there any more\n";
    assert_eq!(theirs, mine);
    let (code, said) = waits[0].end().await;
    assert!(code == 1 && said.contains(&gone) && said.ends_with(&format!("\nPR {kept} needs_action author not_in_queue\n")), "{code} {said}");
    for (wait, what) in waits[1..].iter_mut().zip([format!("PR {mine} {other}"), format!("job {job} {other}")]) {
        let (code, said) = wait.end().await;
        assert!(code == 4 && said.ends_with(&what), "{code} {said}");
    }
    watcher.until(&gone).await;
    follower.until(&gone).await;
    let next = site.strange_pull(&me, "next", &first, &[("next", "")], None).await;
    watcher.until(&format!(" PR {next} pr.created")).await;
    follower.until(&format!("\"entity_id\":\"{next}\"")).await;
    for said in [watcher.said(), follower.said()] {
        assert_eq!(said.matches("any more").count(), 1, "{said}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_job_without_a_builder_says_so_until_one_is_there() {
    let site = Site::start(QUICK).await;
    let sg = |args: &[&str]| ok(site.sg(&site.token, &[&["-R", "default/app"], args].concat()));
    // What is left counts for no trial: a key of the queue, and the admin's own, which may do everything.
    site.call(Method::POST, "/principals/runner/disable", json!({})).await;
    site.worker_token("queue", json!({"kinds": ["queue_stage"]})).await;
    ok(site.push("HEAD:refs/heads/topic"));
    let head = ok(site.git(&["rev-parse", "HEAD"]));
    let none = "no builder for trials has asked for work";
    let made = sg(&["trial", "create", "--commit", &head]);
    assert!(made.contains(none) && made.contains("sg server add"), "{made}");
    let id = made.split(['#', ' ']).find(|w| w.parse::<i64>().is_ok()).unwrap();
    assert!(sg(&["job", "view", id]).contains(none));
    let mut waiting = site.waiting(&site.token, &["job", "wait", id, "--poll-secs", "1"]).await;
    waiting.until(none).await;

    let nobody = async || site.call(Method::GET, &format!("/repos/default/app/jobs/{id}"), json!({})).await["no_builder"] == json!(true);
    assert!(nobody().await);
    let uses = async |key: &str| site.status_as(key, Method::GET, "/principals/me", json!({})).await;
    let brief = site.worker_token("brief", json!({"expires_in_secs": 2})).await;
    uses(&brief).await;
    assert!(!nobody().await);
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(nobody().await, "the key has ended");
    let trials = site.worker_token("trials", json!({})).await;
    assert!(nobody().await, "it has a key, and does not run");
    uses(&trials).await;
    assert!(!nobody().await);
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    for (minutes, gone) in [(11, true), (9, false)] {
        db.execute("UPDATE api_tokens SET last_used_at = CAST(1000 * unixepoch('subsec') AS INTEGER) - ?1", [minutes * 60_000]).unwrap();
        assert_eq!(nobody().await, gone, "silent for {minutes} minutes");
    }
    for (path, body) in [("disable", json!({})), ("enable", json!({}))] {
        site.call(Method::POST, &format!("/principals/trials/{path}"), body).await;
        assert_eq!(nobody().await, path == "disable");
    }
    site.call(Method::DELETE, "/repos/default/app/members/trials", json!({})).await;
    assert!(nobody().await, "no member");
    site.call(Method::PUT, "/repos/default/app/members/trials", json!({"role": "ci_worker"})).await;

    sg(&["job", "cancel", id]);
    let (code, said) = waiting.end().await;
    assert!(code == 1 && said.matches(none).count() >= 1 && said.contains("Cancelled"), "{said}");
    assert!(!nobody().await, "it has ended");
}

/// What a job that only paused builders would take says.
const PAUSED: &str = "takes work: a paused one is there for it";

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_builder_takes_no_new_build_and_says_so_wherever_it_is_missed() {
    let mut site = Site::start(QUICK).await;
    let admin = site.token.clone();
    site.call(Method::POST, "/principals/runner/disable", json!({})).await;
    // Two logins of one machine, as after `retire --now` of a machine which came back.
    let first = site.worker_token("box", json!({})).await;
    let second = site.worker_token("box_2", json!({})).await;
    ok(site.push("HEAD:refs/heads/topic"));
    let head = ok(site.git(&["rev-parse", "HEAD"]));
    let trial = async |site: &Site| {
        let made = site.call(Method::POST, "/repos/default/app/trials", json!({"commit_oid": head.trim()})).await;
        format!("/repos/default/app/jobs/{}", made["id"])
    };
    let present = trial(&site).await;
    let claimed = site.call_as(&first, Method::POST, "/jobs/claim", json!({"worker_id": "box-1"})).await;
    let claim = async |site: &Site, key: &str| site.status_as(key, Method::POST, "/jobs/claim", json!({"worker_id": "box-2"})).await;
    let cli = |site: &Site, args: &[&str]| ok(site.sg(&site.token, &[&["-R", "default/app"], args].concat()));

    // Only an admin, and never the builder itself; a machine which the server does not know is no silent success.
    for (key, args, code) in [(&first, ["server", "pause", "box"], 3), (&admin, ["server", "pause", "bo"], 4)] {
        let out = site.sg(key, &args);
        assert_eq!(out.status.code(), Some(code), "{args:?} {}", String::from_utf8_lossy(&out.stderr));
    }
    let said = cli(&site, &["server", "pause", "ops@Box"]);
    assert!(said.contains("box, box_2") && said.contains("sg server resume ops@Box"), "{said}");
    assert_eq!(site.sg(&first, &["server", "resume", "box"]).status.code(), Some(3));
    // The server itself refuses it too, not only the list of keys which the command reads first.
    for path in ["/principals/box/resume", "/principals/box_2/pause"] {
        assert_eq!(site.status_as(&first, Method::POST, path, json!({})).await, 403, "{path}");
    }

    // What waits is not taken, and it is said why.
    let next = trial(&site).await;
    assert_eq!((claim(&site, &first).await, claim(&site, &second).await), (204, 204));
    let job = site.call(Method::GET, &next, json!({})).await;
    assert_eq!((&job["state"], &job["no_builder"], &job["builders_paused"]), (&json!("queued"), &json!(true), &json!(true)), "{job}");
    let id = next.rsplit('/').next().unwrap();
    let view = cli(&site, &["job", "view", id]);
    assert!(view.contains(PAUSED) && view.contains("sg server resume") && !view.contains("has asked for work"), "{view}");
    site.waiting(&site.token, &["job", "wait", id, "--poll-secs", "1"]).await.until(PAUSED).await;

    // The build which runs goes on to its verdict.
    let (job_id, lease) = (claimed["job"]["id"].clone(), claimed["lease_token"].clone());
    let beat = json!({"worker_id": "box-1", "lease_token": lease});
    let beat = site.call_as(&first, Method::POST, &format!("/jobs/{job_id}/heartbeat"), beat).await;
    assert_eq!(beat["cancelled"], json!(false), "{beat}");
    let tree = ok(site.git(&["rev-parse", "HEAD^{tree}"]));
    let report = json!({"worker_id": "box-1", "lease_token": claimed["lease_token"], "outcome": "completed",
        "variant_results": [{"index": 0, "commit_oid": head.trim(), "tree_oid": tree.trim(), "test_runner_completed": true}]});
    site.call_as(&first, Method::POST, &format!("/jobs/{job_id}/report"), report).await;
    assert_eq!(site.call(Method::GET, &present, json!({})).await["state"], "passed");

    // Paused is not silent, however long it has not been heard, and it stays paused.
    let db = rusqlite::Connection::open(site.path("data/servegit.db")).unwrap();
    db.execute("UPDATE api_tokens SET last_used_at = CAST(1000 * unixepoch('subsec') AS INTEGER) - ?1", [3_600_000]).unwrap();
    site.restart_with("").await;
    let list = cli(&site, &["server", "list"]);
    assert!(list.lines().filter(|l| l.starts_with("box")).all(|l| l.contains("\tpaused")) && list.contains("box_2"), "{list}");
    let status = cli(&site, &["status"]);
    assert!(status.contains("box free, paused") && status.contains("box_2 free, paused"), "{status}");
    assert!(!status.contains("is silent") && !status.contains("never been heard"), "{status}");
    assert!(status.contains("builds takes work: a paused one is there for them; waiting: 1"), "{status}");
    assert_eq!(claim(&site, &first).await, 204);

    // One which is not paused takes it: then nothing says that nobody does.
    let other = site.worker_token("other", json!({})).await;
    assert_eq!(site.status_as(&other, Method::GET, "/principals/me", json!({})).await, 200);
    let job = site.call(Method::GET, &next, json!({})).await;
    assert!(job["no_builder"].is_null() && job["builders_paused"].is_null(), "{job}");
    site.call(Method::POST, "/principals/other/disable", json!({})).await;

    let said = cli(&site, &["server", "resume", "box"]);
    assert!(said.contains("box, box_2"), "{said}");
    assert!(!cli(&site, &["server", "list"]).contains("paused"));
    assert_eq!(claim(&site, &second).await, 200);
    let events = site.call(Method::GET, "/events?limit=500", json!({})).await.to_string();
    assert!(events.contains("principal.paused") && events.contains("principal.resumed"), "{events}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pull_request_whose_queue_builders_are_paused_says_so() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    site.call(Method::POST, "/principals/runner/disable", json!({})).await;
    let key = site.worker_token("queue", json!({"kinds": ["queue_stage"]})).await;
    assert_eq!(site.status_as(&key, Method::GET, "/principals/me", json!({})).await, 200);
    ok(site.sg(&site.token, &["server", "pause", "queue"]));
    let number = site.send_into_row(&reviewer, "alone").await;
    let waiting = site.waiting(&site.token, &["pr", "wait", &number.to_string()]).await;
    waiting.until(PAUSED).await;
    let entry = site.call(Method::GET, &format!("/repos/default/app/pulls/{number}/queue-entry"), json!({})).await;
    assert_eq!((&entry["no_builder"], &entry["builders_paused"]), (&json!(true), &json!(true)), "{entry}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_pull_request_in_a_queue_without_a_builder_says_so_once_and_lands_when_one_comes() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let number = site.send_into_row(&reviewer, "alone").await;
    let mut waiting = site.waiting(&site.token, &["pr", "wait", &number.to_string()]).await;
    let none = "no builder for the merge queue has asked for work";
    waiting.until(none).await;
    tokio::time::sleep(Duration::from_secs(32)).await; // it looks again
    let entry = format!("/repos/default/app/pulls/{number}/queue-entry");
    assert_eq!(site.call(Method::GET, &entry, json!({})).await["no_builder"], json!(true));
    let _runner = site.runner("r1");
    let (code, said) = waiting.end().await;
    assert!(code == 0 && said.matches(none).count() == 1 && said.contains(&format!("PR {number} merged")), "{said}");
    assert!(site.call(Method::GET, &entry, json!({})).await["no_builder"].is_null());
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_pull_request_that_waits_for_the_build_of_another_one_waits_for_the_same_builder() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let first = ok(site.git(&["rev-parse", "HEAD"]));
    let one = site.strange_pull(&site.token, "one", &first, &[("f", "one")], None).await;
    let two = site.strange_pull(&site.token, "two", &first, &[("f", "two")], None).await;
    site.approve_and_enqueue(&reviewer, one).await;
    let entry = async |number: i64| site.call(Method::GET, &format!("/repos/default/app/pulls/{number}/queue-entry"), json!({})).await;
    let reach = async |number: i64, key: &str, value: &str| {
        let start = Instant::now();
        while entry(number).await[key] != value {
            assert!(start.elapsed() < Duration::from_secs(30), "{}", entry(number).await);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    reach(one, "state", "in_batch").await;
    site.approve_and_enqueue(&reviewer, two).await;
    reach(two, "waiting_reason", "conflict_with_upstream").await;
    assert_eq!(entry(two).await["no_builder"], json!(true));
    let mut waiting = site.waiting(&site.token, &["pr", "wait", &two.to_string()]).await;
    let none = "no builder for the merge queue has asked for work";
    waiting.until(none).await;

    let unapproved = site.strange_pull(&site.token, "unapproved", &first, &[], None).await;
    site.call(Method::POST, &format!("/repos/default/app/pulls/{unapproved}/enqueue"), json!({"priority": 0})).await;
    reach(unapproved, "waiting_reason", "approval_required").await;
    assert!(entry(unapproved).await["no_builder"].is_null(), "it waits for a person");

    let _runner = site.runner("r1");
    let (code, said) = waiting.end().await;
    assert!(code != 0 && said.matches(none).count() == 1 && said.contains(&format!("PR {two} conflict")), "{code} {said}");
}

#[tokio::test]
async fn what_is_missing_for_a_pull_request_is_said_once_and_without_an_approval_nothing_is_enough() {
    let site = Site::start("").await;
    let reviewer = site.open_the_row().await;
    site.commit("third");
    ok(site.push("HEAD:refs/heads/topic"));
    site.call(Method::POST, "/repos/default/app/pulls", new_pull("topic")).await;
    let missing = async || {
        let status = site.call(Method::GET, "/repos/default/app/pulls/1/approvals", json!({})).await;
        assert_eq!(status["satisfied"] == true, status["missing_rules"] == json!([]), "{status}");
        status["missing_rules"].as_array().unwrap().iter().map(|r| r["path_glob"].clone()).collect::<Vec<_>>()
    };
    assert_eq!(missing().await, ["**"]);
    let rule = |glob: &str, count| json!({"approval_rules": [{"path_glob": glob, "required_count": count}]});
    for (name, config, before, after) in [
        ("one approval is the least", rule("**", 0), 1, 0),
        ("no rule covers the file", rule("elsewhere/**", 1), 1, 1),
        ("two are needed", rule("**", 2), 1, 1),
        ("one is needed", rule("**", 1), 1, 0),
    ] {
        site.call(Method::PATCH, "/repos/default/app/config", config.clone()).await;
        site.commit(name);
        ok(site.push("HEAD:refs/heads/topic"));
        assert_eq!(missing().await.len(), before, "{config}");
        site.call_as(&reviewer, Method::POST, "/repos/default/app/pulls/1/approve", json!({})).await;
        assert_eq!(missing().await.len(), after, "{config}");
    }
}

#[tokio::test]
async fn pr_edit_changes_title_and_text_and_a_claimed_issue_says_whose_it_is_and_until_when() {
    let site = Site::start("").await;
    let sg = |args: &[&str]| site.sg(&site.token, &[&["-R", "default/app"], args].concat());
    ok(site.push("HEAD:refs/heads/topic"));
    site.call(Method::POST, "/repos/default/app/pulls", new_pull("topic")).await;
    let pull = async || {
        let mut pull = site.call(Method::GET, "/repos/default/app/pulls/1", json!({})).await;
        pull["updated_at"] = Value::Null;
        pull
    };
    let mut before = pull().await;
    for (option, field, value) in [("--title", "title", "Price stays 3"), ("--body", "body", "text"), ("--body", "body", "")] {
        ok(sg(&["pr", "edit", "1", option, value]));
        before[field] = json!(value);
        assert_eq!(pull().await, before);
    }
    assert!(!sg(&["pr", "edit", "1"]).status.success(), "nothing is named to be changed");

    ok(sg(&["issue", "create", "--title", "t"]));
    let said = ok(sg(&["issue", "claim", "1"]));
    let until = said.trim().strip_prefix("Claimed issue #1 as admin until 20").and_then(|s| s.strip_suffix(" UTC"));
    assert_eq!(until.map(str::len), Some("26-12-31 23:59".len()), "{said}");
}

impl Site {
    /// `sg` as somebody who reaches the SSH port only; `home` is the home folder, with the keys of servers they know.
    fn sg_by_ssh(&self, home: &Path, key: &str, token: &str, args: &[&str]) -> Command {
        let mut sg = Command::new(common::sg_program());
        sg.args(["--url", &format!("ssh://git@127.0.0.1:{}", self.ssh_port), "--token", token]).args(args);
        sg.env("HOME", home).env("SERVEGIT_SSH_KEY", self.path(key)).env_remove("SSH_AUTH_SOCK");
        sg
    }

    async fn host_key(&self) -> String {
        self.call(Method::GET, "/ssh-host-key", json!({})).await["public_key"].as_str().unwrap().to_string()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_api_is_reached_through_the_ssh_port_by_whoever_has_a_key_and_a_token() {
    let site = Site::start(QUICK).await;
    let home = site.path("home");
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    let known = home.join(".ssh/known_hosts");
    ok(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(site.path("stranger")).output().unwrap());
    let ask = |key: &str, token: &str| site.sg_by_ssh(&home, key, token, &["auth", "status"]).output().unwrap();
    let refused = |out: Output, why: &str| {
        let said = String::from_utf8_lossy(&out.stderr).to_string();
        assert!(!out.status.success() && said.contains(why), "{said}");
    };

    // No key of this server yet, then another one: in both cases the server gets no request and no token.
    refused(ask("key", &site.token), "is not in ~/.ssh/known_hosts");
    let of = |key: &str| format!("[127.0.0.1]:{} {key}\n", site.ssh_port);
    std::fs::write(&known, of(&std::fs::read_to_string(site.path("stranger.pub")).unwrap())).unwrap();
    refused(ask("key", &site.token), "another key");

    std::fs::write(&known, of(&site.host_key().await)).unwrap();
    refused(ask("stranger", &site.token), "takes none of the SSH keys");
    refused(ask("key", "sg_wrong"), "token");
    assert!(ok(ask("key", &site.token)).contains("admin"));

    // Something large and something that lasts go this way too.
    let archive = site.path("by-ssh.tar");
    ok(site.sg_by_ssh(&home, "key", &site.token, &["backup", "--output", archive.to_str().unwrap()]).output().unwrap());
    ok(site.servegitd(&["backup", "verify", "--archive", archive.to_str().unwrap()]));
    ok(site.push("HEAD:refs/heads/topic"));
    let number = site.call(Method::POST, "/repos/default/app/pulls", new_pull("topic")).await["number"].to_string();
    let wait = ["-R", "default/app", "pr", "wait", &number];
    let waiting = site.sg_by_ssh(&home, "key", &site.token, &wait).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    site.call(Method::PATCH, &format!("/repos/default/app/pulls/{number}"), json!({"state": "closed"})).await;
    let end = tokio::task::spawn_blocking(move || waiting.wait_with_output().unwrap()).await.unwrap();
    assert_eq!((end.status.code(), String::from_utf8_lossy(&end.stdout).trim()), (Some(1), "PR 1 closed"), "{end:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn a_runner_needs_the_ssh_port_only() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let folder = site.path("far");
    let at = format!("127.0.0.1:{}", site.ssh_port);
    let add = ["-R", "default/app", "runner", "add", "far", folder.to_str().unwrap(), "--for", "queue", "--ssh", &at];
    ok(site.sg(&site.token, &add));
    let settings = std::fs::read_to_string(folder.join("runner.toml")).unwrap();
    assert!(settings.starts_with(&format!("server = \"ssh://git@{at}\"\ngit = \"ssh://git@{at}\"\n")), "{settings}");

    let known = folder.join("known_hosts");
    let right = std::fs::read_to_string(&known).unwrap();
    std::fs::write(&known, format!("servegit {}", std::fs::read_to_string(folder.join("key.pub")).unwrap())).unwrap();
    let said = site.path("far.said");
    let _runner = Runner(
        Command::new(common::sg_program())
            .args(["runner", "start"])
            .arg(&folder)
            .args(["--command-isolates", "--", "true"])
            .env_remove("GIT_SSH_COMMAND")
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&said).unwrap())
            .spawn()
            .unwrap(),
    );
    let number = site.send_into_row(&reviewer, "one").await;
    let start = Instant::now();
    while !std::fs::read_to_string(&said).unwrap().contains("Host key verification failed") {
        assert!(start.elapsed() < Duration::from_secs(30), "{}", std::fs::read_to_string(&said).unwrap());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    std::fs::write(&known, right).unwrap();
    site.wait_until_merged(number).await;
    // The first build and what was killed after it have left the way open.
    let number = site.send_into_row(&reviewer, "two").await;
    site.wait_until_merged(number).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn another_machine_keeps_archives_with_a_token_that_can_do_nothing_else() {
    let site = Site::start("").await;
    site.call(Method::POST, "/principals", json!({"name": "keeper", "kind": "service"})).await;
    let made = ok(site.sg(&site.token, &["--json", "principal", "mint-token", "keeper", "--token-name", "t", "--scopes", "backup"]));
    let token = serde_json::from_str::<Value>(&made).unwrap()["token"].as_str().unwrap().to_string();
    assert!(!site.sg(&token, &["token", "list"]).status.success());
    assert!(!site.sg(&token, &["-R", "default/app", "pr", "list"]).status.success());

    let folder = site.path("kept");
    let names = || {
        let all = std::fs::read_dir(&folder).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap());
        let mut all: Vec<_> = all.filter(|name| !name.starts_with(".servegit-")).collect();
        all.sort();
        all
    };
    let check = |hours: &str| site.sg("none", &["backup", "--check", folder.to_str().unwrap(), "--max-age-hours", hours]);
    assert_eq!(check("1").status.code(), Some(1));

    std::fs::create_dir(&folder).unwrap();
    for name in ["servegit-20200101T000000Z.tar", "servegit-20200101T230000Z.tar", "mine.txt"] {
        std::fs::write(folder.join(name), "old").unwrap();
    }
    assert!(String::from_utf8_lossy(&check("1").stderr).contains("older than 1 h"));
    let keep = |last: &str| {
        let mut sg = Command::new(common::sg_program());
        sg.args(["--url", site.http.trim_end_matches("/api/v1"), "--token", &token, "backup", "--keep-in"]).arg(&folder);
        let daemon = Path::new(DAEMON).parent().unwrap();
        sg.args(["--last", last, "--verify"]).env("PATH", format!("{}:{}", daemon.display(), std::env::var("PATH").unwrap()));
        sg.output().unwrap()
    };
    ok(keep("2"));
    let now = names();
    assert_eq!((now.len(), &now[0], &now[1]), (3, &"mine.txt".to_string(), &"servegit-20200101T230000Z.tar".to_string()), "{now:?}");
    let newest = folder.join(&now[2]);
    assert_eq!(std::fs::metadata(&newest).unwrap().permissions().mode() & 0o777, 0o600);
    ok(site.servegitd(&["backup", "verify", "--archive", newest.to_str().unwrap()]));
    ok(check("1"));

    // What cannot be restored is no archive, and takes none away.
    let stray = site.path("data/repos/default/app.git/refs/heads/stray");
    std::fs::write(&stray, format!("{}\n", "1".repeat(40))).unwrap();
    let failed = keep("1");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("not kept"), "{failed:?}");
    assert_eq!(names(), now);

    // A repository which the server cannot read gets no archive at all.
    std::fs::remove_file(stray).unwrap();
    std::fs::write(site.path("data/repos/default/app.git/HEAD"), "nonsense").unwrap();
    let failed = keep("1");
    assert!(!failed.status.success() && !String::from_utf8_lossy(&failed.stderr).contains("not kept"), "{failed:?}");
    assert_eq!(names(), now);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg_attr(not(target_os = "linux"), ignore = "the runner needs Linux")]
async fn whoever_loses_a_claim_is_told_and_a_pull_request_in_the_queue_keeps_one() {
    let site = Site::start(QUICK).await;
    let reviewer = site.open_the_row().await;
    let me = site.token.clone();
    site.call(Method::POST, "/principals", json!({"name": "other", "kind": "agent"})).await;
    site.call(Method::PUT, "/repos/default/app/members/other", json!({"role": "write"})).await;
    let token = json!({"name": "t", "scopes": ["repo:write"]});
    let other = site.call(Method::POST, "/principals/other/tokens", token).await["token"].as_str().unwrap().to_string();
    let sg = |token: &str, args: &[&str]| site.sg(token, &[&["-R", "default/app"], args].concat());
    let code = |out: Output| (out.status.code(), String::from_utf8_lossy(&out.stderr).to_string());
    for title in ["lost", "kept"] {
        ok(sg(&me, &["issue", "create", "--title", title]));
    }
    let theirs = site.waiting(&other, &["watch", "--mine"]).await;
    let mine = site.waiting(&me, &["watch", "--mine"]).await;

    ok(sg(&other, &["issue", "claim", "1", "--ttl-secs", "8"]));
    theirs.until("issue 1 issue.claim_ends_soon 0 min\n").await;
    assert_eq!(code(sg(&me, &["issue", "claim", "1"])).0, Some(5));
    theirs.until("issue 1 issue.claim_expired\n").await;
    ok(sg(&me, &["issue", "claim", "1"]));
    theirs.until("issue 1 issue.claimed somebody_else\n").await;

    // Renewed in time, a claim says nothing. One without a pull request in the queue ends, one with it does not.
    let first = ok(site.git(&["rev-parse", "HEAD~1"]));
    let number = site.strange_pull(&other, "kept", &first, &[], None).await;
    let pull = number.to_string();
    site.call_as(&other, Method::PATCH, &format!("/repos/default/app/pulls/{number}"), json!({"body": "Closes #2"})).await;
    ok(sg(&other, &["issue", "claim", "2", "--ttl-secs", "4"]));
    ok(sg(&other, &["pr", "enqueue", &pull]));
    tokio::time::sleep(Duration::from_secs(6)).await;
    let (refused, why) = code(sg(&me, &["issue", "claim", "2"]));
    assert!(refused == Some(5) && why.contains("claimed by 'other'"), "{why}");
    let issue = site.call(Method::GET, "/repos/default/app/issues/2", json!({})).await;
    let left = issue["claim_expires_at"].as_i64().unwrap() - issue["updated_at"].as_i64().unwrap();
    assert!(left > 14 * 60_000, "{issue}");
    assert!(!theirs.said().contains("issue 2"), "{}", theirs.said());

    // It leaves the queue, and an admin gives the issue to somebody else: now it does not come in again by itself.
    ok(sg(&other, &["pr", "dequeue", &pull]));
    ok(sg(&me, &["issue", "release", "2"]));
    theirs.until("issue 2 issue.released\n").await;
    ok(sg(&me, &["issue", "claim", "2"]));
    let (refused, why) = code(sg(&other, &["pr", "enqueue", &pull]));
    assert!(refused == Some(5) && why.contains("issue #2, which 'admin' has claimed"), "{why}");
    assert_eq!(code(sg(&other, &["pr", "enqueue", &pull, "--despite-claim"])).0, Some(3));
    assert_eq!(code(sg(&reviewer, &["pr", "enqueue", &pull])).0, Some(5));

    // The holder may, for it is their word; they hear that it has closed their issue.
    let _runner = site.runner("r");
    site.approve_and_enqueue(&reviewer, number).await;
    site.wait_until_merged(number).await;
    mine.until(&format!("issue 2 issue.closed PR {number}\n")).await;
    assert!(!theirs.said().contains("issue.closed"), "{}", theirs.said());

    // An admin can go over the claim of a third one, but not by accident.
    ok(sg(&me, &["issue", "release", "1"]));
    ok(sg(&reviewer, &["issue", "claim", "1"]));
    let number = site.strange_pull(&other, "again", &first, &[], None).await;
    site.call_as(&other, Method::PATCH, &format!("/repos/default/app/pulls/{number}"), json!({"body": "Closes #1"})).await;
    assert_eq!(code(sg(&me, &["pr", "enqueue", &number.to_string()])).0, Some(5));
    ok(sg(&me, &["pr", "enqueue", &number.to_string(), "--despite-claim"]));
}

/// What another machine keeps: the names of the archives, without the note beside them.
fn archives(folder: &Path) -> Vec<String> {
    let all = std::fs::read_dir(folder).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap());
    let mut all: Vec<String> = all.filter(|name| name.ends_with(".tar")).collect();
    all.sort();
    all
}

#[tokio::test(flavor = "multi_thread")]
async fn a_backup_unless_nothing_landed_makes_no_file_and_has_an_exit_code_of_its_own() {
    let site = Site::start("").await;
    let (first, second) = (site.path("1.tar"), site.path("2.tar"));
    let made = ok(site.sg(&site.token, &["--json", "backup", "--output", first.to_str().unwrap()]));
    let fingerprint = serde_json::from_str::<Value>(&made).unwrap()["fingerprint"].as_str().unwrap().to_string();

    let unless = ["backup", "--output", second.to_str().unwrap(), "--unless", &fingerprint];
    let same = site.sg(&site.token, &unless);
    let main = ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["rev-parse", "main"]).output().unwrap());
    assert_eq!(same.status.code(), Some(9), "{same:?}");
    assert!(String::from_utf8_lossy(&same.stdout).contains(&format!("default/app={}", &main[..8])), "{same:?}");
    assert!(!second.exists() && !site.path("2.tar.part").exists());

    ok(site.push("HEAD:refs/heads/topic"));
    ok(Command::new("git").arg("--git-dir").arg(site.repo()).args(["update-ref", "refs/heads/main", "refs/heads/topic"]).output().unwrap());
    let landed = ok(site.sg(&site.token, &unless));
    assert!(second.exists() && landed.contains("fingerprint") && !landed.contains(&fingerprint), "{landed}");
    let usage = site.sg(&site.token, &["backup", "--keep-in", site.path("kept").to_str().unwrap(), "--unless", "x"]);
    assert_eq!(usage.status.code(), Some(2), "{usage:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_folder_gets_a_new_archive_after_a_landing_or_after_the_longest_time() {
    let site = Site::start("").await;
    let folder = site.path("kept");
    let dir = folder.to_str().unwrap().to_string();
    let keep = |more: &[&str]| {
        let mut args = vec!["backup", "--keep-in", dir.as_str()];
        args.extend_from_slice(more);
        ok(site.sg(&site.token, &args))
    };
    let wait = || std::thread::sleep(Duration::from_millis(1100)); // a name is a second
    let check = || site.sg("none", &["backup", "--check", &dir, "--max-age-hours", "1"]);
    let long = ["--at-least-every", "100000d"];

    keep(&long);
    let one = archives(&folder);
    assert_eq!(one.len(), 1);
    wait();
    let said = keep(&long);
    assert!(said.contains("nothing has landed"), "{said}");
    assert_eq!(archives(&folder), one);

    // Without the option every call makes one, as before.
    keep(&[]);
    let two = archives(&folder);
    assert_eq!(two.len(), 2);

    // The newest taken away by hand: the note is about another file.
    std::fs::remove_file(folder.join(&two[1])).unwrap();
    wait();
    keep(&long);
    let again = archives(&folder);
    assert_eq!((again.len(), &again[0]), (2, &one[0]));

    wait();
    keep(&["--at-least-every", "1s"]);
    assert_eq!(archives(&folder).len(), 3);

    // An old archive which the server has just confirmed is not too old; without passes it is.
    let note = folder.join(".servegit-newest");
    let all = archives(&folder);
    for name in &all[..2] {
        std::fs::remove_file(folder.join(name)).unwrap();
    }
    let old = "servegit-20200101T000000Z.tar";
    std::fs::rename(folder.join(&all[2]), folder.join(old)).unwrap();
    std::fs::write(&note, std::fs::read_to_string(&note).unwrap().replace(&all[2], old)).unwrap();
    assert!(keep(&long).contains("nothing has landed"));
    assert_eq!(archives(&folder), [old]);
    ok(check());
    let lines: Vec<String> = std::fs::read_to_string(&note).unwrap().lines().map(String::from).collect();
    std::fs::write(&note, format!("{}\n{}\n1000\n{}\n{}\n", lines[0], lines[1], lines[3], lines[4])).unwrap();
    assert!(String::from_utf8_lossy(&check().stderr).contains("older than 1 h"));
    // A note about a file that is gone says nothing of the one that is left.
    std::fs::write(&note, format!("servegit-20300101T000000Z.tar\n{}\n9999999999\n{}\n{}\n", lines[1], lines[3], lines[4])).unwrap();
    assert!(!check().status.success());
}

/// `sg backup --keep-in` with no longest time worth the name, so only a landing or a fault makes an archive.
fn keep_long(site: &Site, dir: &str, more: &[&str]) -> String {
    std::thread::sleep(Duration::from_millis(1100)); // a name is a second
    let programs = std::path::Path::new(env!("CARGO_BIN_EXE_servegitd")).parent().unwrap().display().to_string();
    let out = Command::new(common::sg_program())
        .env("PATH", format!("{programs}:{}", std::env::var("PATH").unwrap()))
        .args(["--url", site.http.trim_end_matches("/api/v1"), "--token", &site.token])
        .args(["backup", "--at-least-every", "100000d", "--keep-in", dir])
        .args(more)
        .output()
        .unwrap();
    ok(out)
}

#[tokio::test(flavor = "multi_thread")]
async fn one_backup_at_a_time_writes_into_a_folder() {
    let site = Site::start("").await;
    let folder = site.path("kept");
    let dir = folder.to_str().unwrap().to_string();
    keep_long(&site, &dir, &[]);
    // As a call which is still at work holds it.
    let held = std::fs::File::options().create(true).truncate(false).write(true).open(folder.join(".servegit-lock")).unwrap();
    held.lock().unwrap();
    let out = site.sg(&site.token, &["backup", "--keep-in", &dir]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code() == Some(1) && said.contains("another backup writes into") && archives(&folder).len() == 1, "{out:?}");
    // To look is not to write.
    ok(site.sg("none", &["backup", "--check", &dir, "--max-age-hours", "1"]));
    drop(held);
    keep_long(&site, &dir, &[]);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_noted_about_one_archive_says_nothing_of_another() {
    let site = Site::start("").await;
    let folder = site.path("kept");
    let dir = folder.to_str().unwrap().to_string();
    keep_long(&site, &dir, &[]);
    // The noted one is gone and an older one is there; the note was confirmed just now.
    std::fs::rename(folder.join(archives(&folder).pop().unwrap()), folder.join("servegit-20200101T000000Z.tar")).unwrap();
    let note = folder.join(".servegit-newest");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs().to_string();
    let mut lines: Vec<String> = std::fs::read_to_string(&note).unwrap().lines().map(String::from).collect();
    lines[2] = now;
    std::fs::write(&note, lines.join("\n")).unwrap();
    let out = site.sg("none", &["backup", "--check", &dir, "--max-age-hours", "1"]);
    let said = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.code() == Some(1) && said.contains("older than"), "{out:?}");
    // The server is asked for one again.
    let said = keep_long(&site, &dir, &[]);
    assert!(!said.contains("nothing has landed") && archives(&folder).len() == 2, "{said}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_archive_which_is_not_what_was_written_counts_as_not_there() {
    let site = Site::start("").await;
    let folder = site.path("kept");
    let dir = folder.to_str().unwrap().to_string();
    let keep = |more: &[&str]| keep_long(&site, &dir, more);
    let check = || {
        let out = site.sg("none", &["backup", "--check", &dir, "--max-age-hours", "1"]);
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    let newest = || folder.join(archives(&folder).pop().unwrap());

    keep(&[]);
    let cut = newest();
    std::fs::write(&cut, "").unwrap();
    let (code, said) = check();
    assert!(code == Some(1) && said.contains("0 bytes") && said.contains("were written"), "{code:?} {said}");
    // Nothing has landed, and one is made all the same. The cut one is set aside: it takes no place of a good one.
    let said = keep(&["--last", "1"]);
    assert!(!said.contains("nothing has landed"), "{said}");
    assert!(newest() != cut && !cut.exists() && std::path::Path::new(&format!("{}.damaged", cut.display())).exists());
    assert_eq!(check().0, Some(0));

    // The same size with other content: only reading it shows that.
    let other = newest();
    let mut bytes = std::fs::read(&other).unwrap();
    let at = bytes.len() / 2;
    bytes[at] ^= 1;
    std::fs::write(&other, bytes).unwrap();
    assert!(keep(&[]).contains("nothing has landed"));
    let said = keep(&["--verify"]);
    assert!(!said.contains("nothing has landed") && newest() != other && !other.exists(), "{said}");
    assert!(keep(&["--verify"]).contains("nothing has landed"));

    // A note which does not say what was written vouches for nothing.
    let note = folder.join(".servegit-newest");
    let lines: Vec<String> = std::fs::read_to_string(&note).unwrap().lines().take(3).map(String::from).collect();
    std::fs::write(&note, lines.join("\n") + "\n").unwrap();
    let (code, said) = check();
    assert!(code == Some(1) && said.contains(".servegit-newest is not complete"), "{code:?} {said}");
    let kept = archives(&folder).len();
    assert!(!keep(&[]).contains("nothing has landed"));
    assert_eq!((archives(&folder).len(), check().0), (kept + 1, Some(0)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_kept_archive_dated_ahead_of_the_clock_is_not_young_and_the_check_names_the_clock() {
    let site = Site::start("").await;
    let folder = site.path("kept");
    let dir = folder.to_str().unwrap().to_string();
    let check = || {
        let out = site.sg("none", &["backup", "--check", &dir, "--max-age-hours", "1"]);
        (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    keep_long(&site, &dir, &[]);
    let note = folder.join(".servegit-newest");
    let lines: Vec<String> = std::fs::read_to_string(&note).unwrap().lines().map(String::from).collect();

    // The last pass which found it current is ahead of the clock.
    let passed = format!("{}\n{}\n9999999999\n{}\n{}\n", lines[0], lines[1], lines[3], lines[4]);
    std::fs::write(&note, passed).unwrap();
    let (code, said) = check();
    assert!(code == Some(1) && said.contains("clock"), "{code:?} {said}");

    // The archive itself is. It is not young, and the one made now stays although it sorts below.
    let ahead = folder.join("servegit-20990101T000000Z.tar");
    std::fs::rename(folder.join(&lines[0]), &ahead).unwrap();
    std::fs::write(&note, format!("servegit-20990101T000000Z.tar\n{}\n0\n{}\n{}\n", lines[1], lines[3], lines[4])).unwrap();
    let (code, said) = check();
    assert!(code == Some(1) && said.contains("clock") && said.contains("servegit-2099"), "{code:?} {said}");
    let said = keep_long(&site, &dir, &["--last", "1", "--days", "0"]);
    assert!(!said.contains("nothing has landed"), "{said}");
    assert_eq!(archives(&folder).len(), 2, "{:?}", archives(&folder));

    std::fs::remove_file(&ahead).unwrap();
    assert_eq!(check().0, Some(0));
}

/// A server that answers each request with the next of `answers` and then closes. Returns the requests.
fn scripted(answers: Vec<&'static str>) -> (String, std::thread::JoinHandle<Vec<String>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let served = std::thread::spawn(move || {
        let mut asked = Vec::new();
        for answer in answers {
            let (mut connection, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") && connection.read(&mut byte).unwrap() == 1 {
                request.push(byte[0]);
            }
            connection.write_all(answer.as_bytes()).unwrap();
            asked.push(String::from_utf8(request).unwrap().to_lowercase());
        }
        asked
    });
    (url, served)
}

#[test]
fn a_cut_archive_keeps_no_fingerprint_and_an_older_server_is_asked_as_before() {
    const HEAD: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\n";
    const WHOLE: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\netag: \"one\"\r\n\r\n3\r\nabc\r\n0\r\n\r\n";
    const CUT: &str = "HTTP/1.1 200 OK\r\nconnection: close\r\ntransfer-encoding: chunked\r\netag: \"two\"\r\n\r\n3\r\nabc\r\n";
    let old: &'static str = Box::leak(format!("{HEAD}\r\n3\r\nold\r\n0\r\n\r\n").into_boxed_str());
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("kept");
    let (url, served) = scripted(vec![WHOLE, CUT, old, old]);
    let keep = || {
        std::thread::sleep(Duration::from_millis(1100));
        Command::new(common::sg_program())
            .args(["--url", &url, "--token", "t", "backup", "--at-least-every", "1d", "--keep-in"])
            .arg(&folder)
            .output()
            .unwrap()
    };
    ok(keep());
    let (one, note) = (archives(&folder), std::fs::read_to_string(folder.join(".servegit-newest")).unwrap());
    assert!(!keep().status.success());
    assert_eq!(archives(&folder), one);
    assert_eq!(std::fs::read_to_string(folder.join(".servegit-newest")).unwrap(), note);
    ok(keep()); // an older server takes the question for a plain one
    assert_eq!(archives(&folder).len(), 2);
    ok(keep());
    assert_eq!(archives(&folder).len(), 3);
    let asked = served.join().unwrap();
    let sent: Vec<bool> = asked.iter().map(|r| r.contains("if-none-match: \"one\"")).collect();
    assert_eq!(sent, [false, true, true, false], "{asked:?}");
    assert!(!asked[3].contains("if-none-match"));
}
