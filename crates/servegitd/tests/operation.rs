//! The daemon as an operator meets it: the real program, started and stopped by signals.

use reqwest::Method;
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DAEMON: &str = env!("CARGO_BIN_EXE_servegitd");

struct Site {
    dir: TempDir,
    daemon: Child,
    http: String,
    ssh_port: u16,
    token: String,
}

fn free_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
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
        let config = config.replace("$DIR", d.to_str().unwrap());
        let (http_port, ssh_port) = (free_port(), free_port());
        std::fs::create_dir(d.join("bin")).unwrap();
        std::fs::write(
            d.join("servegit.toml"),
            format!(
                "data_dir = \"{}\"\nhttp_addr = \"127.0.0.1:{http_port}\"\nssh_addr = \"127.0.0.1:{ssh_port}\"\n{config}",
                d.join("data").display()
            ),
        )
        .unwrap();
        let admin = ok(Self::command(d).args(["init-admin"]).output().unwrap());
        let admin: Value = serde_json::from_str(&admin).unwrap();
        let site = Site {
            daemon: Self::spawn(d),
            http: format!("http://127.0.0.1:{http_port}/api/v1"),
            ssh_port,
            token: admin["token"].as_str().unwrap().to_string(),
            dir,
        };
        site.wait_until_up().await;
        site.call(Method::POST, "/repos", json!({"name": "app"})).await;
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

    async fn wait_until_up(&self) {
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(("127.0.0.1", self.ssh_port)).await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("not up: {}", self.log());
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
        let resp = reqwest::Client::new()
            .request(method, format!("{}{path}", self.http))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::String(text))
    }

    fn git(&self, args: &[&str]) -> Output {
        Command::new("git")
            .arg("-C")
            .arg(self.path("work"))
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
            .args(args)
            .env(
                "GIT_SSH_COMMAND",
                format!(
                    "ssh -i {} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null",
                    self.path("key").display()
                ),
            )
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
        let git = ok(Command::new("sh").args(["-c", "command -v git"]).output().unwrap());
        let file = self.path("bin/git");
        std::fs::write(
            &file,
            format!("#!/bin/sh\ncase \"$*\" in *update-ref*) sleep {secs};; esac\nexec {git} \"$@\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Drop for Site {
    fn drop(&mut self) {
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
