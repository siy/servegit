mod common;
#[path = "backup_cases/mod.rs"]
mod backup_cases;
#[path = "status_cases/mod.rs"]
mod status_cases;

use reqwest::{Client, StatusCode};
use serde_json::json;
use servegit_core::*;
use servegitd::config::ServerConfig;
use servegitd::{RunningServer, start_server};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;
use tempfile::TempDir;

struct TestHarness {
    _tmp: TempDir,
    server: RunningServer,
    http: Client,
    base_url: String,
    admin_token: String,
}

impl TestHarness {
    async fn start() -> Self {
        Self::start_with(ServerConfig::default()).await
    }

    async fn start_with(wanted: ServerConfig) -> Self {
        let tmp = TempDir::new().unwrap();
        let cfg = ServerConfig {
            data_dir: tmp.path().join("data"),
            http_addr: "127.0.0.1:0".into(),
            ssh_addr: "127.0.0.1:0".into(),
            default_org: "default".into(),
            reconcile_interval_secs: 60,
            hook_binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_servegitd"))),
            ..wanted
        };
        let server = start_server(cfg).await.expect("start_server failed");
        let admin = server
            .state
            .create_principal(
                None,
                CreatePrincipalRequest {
                    name: "admin".into(),
                    kind: PrincipalKind::User,
                    is_admin: true,
                },
            )
            .unwrap();
        let tok = server
            .state
            .create_api_token(
                Some(admin.id),
                "admin",
                CreateTokenRequest {
                    name: "root".into(),
                    scopes: vec![TokenScope::Admin],
                    expires_in_secs: None,
                    kinds: None,
                },
            )
            .unwrap();
        let base_url = format!("http://{}", server.http_addr);
        Self {
            _tmp: tmp,
            server,
            http: Client::new(),
            base_url,
            admin_token: tok.token,
        }
    }

    fn ssh_url(&self, org: &str, repo: &str) -> String {
        format!(
            "ssh://git@127.0.0.1:{}/{}/{}.git",
            self.server.ssh_addr.port(),
            org,
            repo
        )
    }

    async fn create_principal_with_token(
        &self,
        name: &str,
        kind: PrincipalKind,
        scopes: Vec<TokenScope>,
    ) -> String {
        let r = self
            .http
            .post(format!("{}/api/v1/principals", self.base_url))
            .bearer_auth(&self.admin_token)
            .json(&CreatePrincipalRequest {
                name: name.into(),
                kind,
                is_admin: false,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);

        let r = self
            .http
            .post(format!("{}/api/v1/principals/{name}/tokens", self.base_url))
            .bearer_auth(&self.admin_token)
            .json(&CreateTokenRequest {
                name: "test".into(),
                scopes,
                expires_in_secs: None,
                kinds: Some(vec![JobKind::Trial, JobKind::PrCheck, JobKind::QueueStage]),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let tok: CreatedToken = r.json().await.unwrap();
        tok.token
    }

    fn tree_of(&self, job: &Job) -> String {
        let repo = self.server.state.repo_path("default", job.repo.split('/').next_back().unwrap());
        let out = Command::new("git")
            .arg("--git-dir")
            .arg(repo)
            .args(["rev-parse", &format!("{}^{{tree}}", job.variants[0].commit_oid)])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    async fn create_repo(&self, name: &str, config: Option<RepoConfig>) -> Repo {
        let r = self
            .http
            .post(format!("{}/api/v1/repos", self.base_url))
            .bearer_auth(&self.admin_token)
            .json(&CreateRepoRequest {
                org: Some("default".into()),
                name: name.into(),
                default_branch: Some("main".into()),
                config,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        r.json().await.unwrap()
    }

    async fn add_member(&self, repo: &str, principal: &str, role: RepoRole) {
        let r = self
            .http
            .put(format!(
                "{}/api/v1/repos/default/{repo}/members/{principal}",
                self.base_url
            ))
            .bearer_auth(&self.admin_token)
            .json(&SetMemberRequest { role })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
    }

    async fn add_ssh_key(&self, principal: &str, pubkey: &str) {
        let r = self
            .http
            .post(format!(
                "{}/api/v1/principals/{principal}/ssh-keys",
                self.base_url
            ))
            .bearer_auth(&self.admin_token)
            .json(&AddSshKeyRequest {
                title: "test-key".into(),
                public_key: pubkey.into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }

    /// The first branches of an empty repository, the way `servegitd import` brings them.
    async fn import(&self, repo: &str, source: &Path) {
        self.server.state.import_repo("default", repo, source, None, None).await.unwrap();
    }

    /// What a start does to what a crash left. A start runs it before the server's own tasks do; here they run already,
    /// and it refuses to clean beside their git, so they are held off.
    async fn start_again(&self) {
        let _quiet = self.server.state.gate.write().await;
        self.server.state.startup_recovery().await.unwrap();
    }

    async fn call(&self, method: &str, path: &str, token: &str, body: serde_json::Value) -> (StatusCode, serde_json::Value) {
        let r = self
            .http
            .request(method.parse().unwrap(), format!("{}/api/v1/{path}", self.base_url))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = r.status();
        (status, serde_json::from_slice(&r.bytes().await.unwrap()).unwrap_or_default())
    }

    async fn ok(&self, method: &str, path: &str, token: &str, body: serde_json::Value) -> serde_json::Value {
        let (status, body) = self.call(method, path, token, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body
    }

    /// The pass the queue's own task makes after every change; asked for here so that a test need not wait for it.
    async fn queue_pass(&self, repo: &str) -> QueueStatusResponse {
        let r = self.server.state.get_repo("default", repo).unwrap();
        self.server.state.advance_queue(&r, &r.default_branch).await.unwrap();
        self.server.state.get_queue_status(&r, &r.default_branch).unwrap()
    }

    /// A runner takes the next build of the queue and reports `compiler_errors` and `failed_tests`; none of both is green.
    async fn build(&self, repo: &str, worker: &str, compiler_errors: &[&str], failed_tests: &[&str]) -> Job {
        let claimed = self.claim(repo, worker).await;
        self.report(repo, worker, claimed, compiler_errors, failed_tests).await
    }

    async fn claim(&self, repo: &str, worker: &str) -> ClaimedJob {
        self.queue_pass(repo).await;
        let claimed = self
            .ok("POST", "jobs/claim", worker, json!({ "worker_id": "w1", "repo": format!("default/{repo}"), "kinds": ["queue_stage"] }))
            .await;
        serde_json::from_value(claimed).expect("a build to claim")
    }

    async fn report(&self, repo: &str, worker: &str, claimed: ClaimedJob, compiler_errors: &[&str], failed_tests: &[&str]) -> Job {
        self.ok(
            "POST",
            &format!("jobs/{}/report", claimed.job.id),
            worker,
            json!({ "worker_id": "w1", "lease_token": claimed.lease_token, "outcome": "completed", "variant_results": [{
                "index": 0, "commit_oid": claimed.job.variants[0].commit_oid, "tree_oid": self.tree_of(&claimed.job), "compiler_errors": compiler_errors, "test_runner_completed": compiler_errors.is_empty(), "failed_tests": failed_tests }] }),
        )
        .await;
        self.queue_pass(repo).await;
        claimed.job
    }
}

fn rev(dir: &Path, spec: &str) -> String {
    let out = git_in(dir, &["rev-parse", "--verify", spec], None);
    assert!(out.status.success(), "{spec}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn one_approval() -> RepoConfig {
    RepoConfig {
        approval_rules: vec![PathApprovalRule { path_glob: "**".into(), required_count: 1, required_approvers: vec![], hand_edits_allowed: vec![] }],
        ..RepoConfig::default()
    }
}

fn generate_ssh_keypair(dir: &Path) -> (PathBuf, String) {
    let key_path = dir.join("id_ed25519");
    let st = Command::new("ssh-keygen")
        .args(["-t", "ed25519", "-N", "", "-f"])
        .arg(&key_path)
        .output()
        .expect("ssh-keygen failed");
    assert!(st.status.success(), "ssh-keygen stderr: {}", String::from_utf8_lossy(&st.stderr));
    let pub_key = std::fs::read_to_string(dir.join("id_ed25519.pub")).unwrap();
    (key_path, pub_key)
}

fn git_in(dir: &Path, args: &[&str], ssh_key: Option<&Path>) -> std::process::Output {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Agent")
        .env("GIT_AUTHOR_EMAIL", "agent@servegit.local")
        .env("GIT_COMMITTER_NAME", "Agent")
        .env("GIT_COMMITTER_EMAIL", "agent@servegit.local")
        .env("GIT_TERMINAL_PROMPT", "0");
    if let Some(k) = ssh_key {
        cmd.env(
            "GIT_SSH_COMMAND",
            format!(
                "ssh -i {} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o IdentitiesOnly=yes -o BatchMode=yes",
                k.display()
            ),
        );
    }
    cmd.output().expect("failed running git")
}

fn init_local_repo_with_commit(dir: &Path) -> String {
    assert!(git_in(dir, &["init", "-b", "main"], None).status.success());
    std::fs::write(dir.join("README.md"), "hello\n").unwrap();
    std::fs::write(dir.join("old.txt"), "rename me\n").unwrap();
    assert!(git_in(dir, &["add", "."], None).status.success());
    assert!(git_in(dir, &["commit", "-m", "initial"], None).status.success());
    let out = git_in(dir, &["rev-parse", "HEAD"], None);
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A commit whose file no compression makes smaller, on a branch of its own, and the key and address to push it with.
async fn repo_with_a_large_commit(h: &TestHarness, work: &Path, bytes: usize) -> (PathBuf, PathBuf) {
    h.create_principal_with_token("agent-1", PrincipalKind::Agent, vec![TokenScope::RepoWrite]).await;
    h.create_repo("demo", None).await;
    h.add_member("demo", "agent-1", RepoRole::Write).await;
    let (key, public) = generate_ssh_keypair(work);
    h.add_ssh_key("agent-1", &public).await;
    let local = work.join("repo");
    std::fs::create_dir_all(&local).unwrap();
    init_local_repo_with_commit(&local);
    h.import("demo", &local).await;
    let mut x = 0x9e37_79b9_7f4a_7c15_u64;
    let noise: Vec<u8> = std::iter::repeat_with(|| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x.to_le_bytes()
    })
    .take(bytes / 8)
    .flatten()
    .collect();
    std::fs::write(local.join("large.bin"), noise).unwrap();
    for args in [&["checkout", "-q", "-b", "large"][..], &["add", "."], &["commit", "-q", "-m", "large"]] {
        assert!(git_in(&local, args, None).status.success());
    }
    (local, key)
}

/// A sender faster than git has to wait. 0.3.3 closed the channel on it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_push_over_ssh_arrives_whole() {
    let h = TestHarness::start().await;
    let work = TempDir::new().unwrap();
    let (local, key) = repo_with_a_large_commit(&h, work.path(), 80 << 20).await;
    let url = h.ssh_url("default", "demo");
    let push = git_in(&local, &["push", &url, "large"], Some(&key));
    assert!(push.status.success(), "{}", String::from_utf8_lossy(&push.stderr));
    let there = git_in(&local, &["ls-remote", &url, "refs/heads/large"], Some(&key));
    assert!(String::from_utf8_lossy(&there.stdout).starts_with(&rev(&local, "HEAD")));
}

/// The same without a race: git is stopped, so only the server decides what becomes of a sender that goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_sender_waits_while_git_does_not_read() {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let h = TestHarness::start().await;
    let work = TempDir::new().unwrap();
    let (_, key) = repo_with_a_large_commit(&h, work.path(), 8).await;
    let mut ssh = Command::new("ssh")
        .args(["-F", "none", "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes", "-i"])
        .arg(&key)
        .args(["-p", &h.server.ssh_addr.port().to_string(), "git@127.0.0.1", "git-receive-pack 'default/demo'"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Its first words say that git runs.
    ssh.stdout.as_mut().unwrap().read_exact(&mut [0; 4]).unwrap();
    let git = |signal: &str| Command::new("pkill").args([signal, "-f"]).arg(h._tmp.path()).status().unwrap().success();
    assert!(git("-STOP"));
    let sent = std::sync::Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let mut to = ssh.stdin.take().unwrap();
    let sender = std::thread::spawn(move || {
        while count.load(Ordering::Relaxed) < 80 << 20 && to.write_all(&[0; 1 << 16]).is_ok() {
            count.fetch_add(1 << 16, Ordering::Relaxed);
        }
    });
    // Until nothing moves for a second.
    let mut before = usize::MAX;
    while before != sent.load(Ordering::Relaxed) {
        before = sent.load(Ordering::Relaxed);
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    let ended = ssh.try_wait().unwrap();
    git("-KILL");
    let _ = ssh.kill();
    let _ = ssh.wait();
    sender.join().unwrap();
    assert_eq!(ended, None, "the connection was closed after {before} bytes");
    assert!(before < 16 << 20, "{before} bytes were taken from a sender nobody reads");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_push_above_the_limit_is_told_why() {
    let h = TestHarness::start_with(ServerConfig { max_push_bytes: 8 << 20, ..ServerConfig::default() }).await;
    let work = TempDir::new().unwrap();
    let (local, key) = repo_with_a_large_commit(&h, work.path(), 80 << 20).await;
    let push = git_in(&local, &["push", &h.ssh_url("default", "demo"), "large"], Some(&key));
    let said = String::from_utf8_lossy(&push.stderr);
    assert!(!push.status.success() && said.contains("pack exceeds maximum allowed size"), "{said}");
}

/// The limit of channels is one of open channels, not of all that a long connection ever had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_ssh_connection_serves_more_commands_than_it_may_have_channels() {
    let h = TestHarness::start().await;
    let work = TempDir::new().unwrap();
    let (_, key) = repo_with_a_large_commit(&h, work.path(), 8).await;
    let port = h.server.ssh_addr.port().to_string();
    let socket = work.path().join("m");
    let ssh = |args: &[&str]| {
        let mut cmd = Command::new("ssh");
        cmd.args(["-F", "none", "-o", "StrictHostKeyChecking=no", "-o", "UserKnownHostsFile=/dev/null", "-o", "IdentitiesOnly=yes", "-o", "BatchMode=yes"])
            .arg("-i")
            .arg(&key)
            .arg("-S")
            .arg(&socket)
            .args(["-p", &port])
            .args(args)
            .stdin(std::process::Stdio::null());
        cmd
    };
    let mut master = ssh(&["-M", "-N", "git@127.0.0.1"]).stderr(std::process::Stdio::null()).spawn().unwrap();
    for _ in 0..100 {
        if socket.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(socket.exists(), "no connection to share");
    let mut refused = None;
    for n in 1..=70 {
        // Without the shared connection this fails: it must not open one of its own.
        let out = ssh(&["-o", "ControlMaster=no", "-o", "ProxyCommand=false", "git@127.0.0.1", "git-upload-pack 'default/demo'"]).output().unwrap();
        if !String::from_utf8_lossy(&out.stdout).contains("refs/heads/main") {
            refused = Some((n, String::from_utf8_lossy(&out.stderr).to_string()));
            break;
        }
    }
    let _ = master.kill();
    let _ = master.wait();
    assert_eq!(refused, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ssh_push_pr_queue_isolation_and_events() {
    let h = TestHarness::start().await;
    let agent_tok = h
        .create_principal_with_token("agent-1", PrincipalKind::Agent, vec![TokenScope::RepoWrite])
        .await;
    let reviewer_tok = h
        .create_principal_with_token("reviewer", PrincipalKind::User, vec![TokenScope::RepoWrite])
        .await;
    let worker_tok = h
        .create_principal_with_token("ci-1", PrincipalKind::Service, vec![TokenScope::CiWorker])
        .await;
    let outsider_tok = h
        .create_principal_with_token("outsider", PrincipalKind::Agent, vec![TokenScope::RepoRead])
        .await;

    h.create_repo("demo", Some(one_approval())).await;
    h.add_member("demo", "agent-1", RepoRole::Write).await;
    h.add_member("demo", "reviewer", RepoRole::Write).await;
    h.add_member("demo", "ci-1", RepoRole::CiWorker).await;

    let work = TempDir::new().unwrap();
    let (key_path, pub_key) = generate_ssh_keypair(work.path());
    h.add_ssh_key("agent-1", &pub_key).await;

    let local = work.path().join("repo");
    std::fs::create_dir_all(&local).unwrap();
    init_local_repo_with_commit(&local);
    h.import("demo", &local).await;
    let url = h.ssh_url("default", "demo");
    assert!(git_in(&local, &["remote", "add", "origin", &url], None).status.success());

    // 1. Direct SSH push to protected `main` AND case-variant `MAIN` MUST be rejected.
    assert!(git_in(&local, &["commit", "--allow-empty", "-m", "not through the queue"], None).status.success());
    let push_main = git_in(&local, &["push", "origin", "HEAD:refs/heads/main"], Some(&key_path));
    assert!(!push_main.status.success(), "push to protected main should fail");
    let push_upper = git_in(&local, &["push", "origin", "HEAD:refs/heads/MAIN"], Some(&key_path));
    assert!(!push_upper.status.success(), "case-folded push to MAIN should fail");
    let push_pull = git_in(&local, &["push", "origin", "HEAD:refs/pull/1/head"], Some(&key_path));
    assert!(!push_pull.status.success(), "push to refs/pull/* should fail");

    assert!(git_in(&local, &["reset", "--hard", "HEAD^"], None).status.success());

    // 2. No role moves `main` over HTTP: the operation does not exist.
    let (land, _) = h
        .call("POST", "repos/default/demo/land", &h.admin_token, json!({ "branch": "main", "expected_old_oid": ZERO_OID, "target_oid": rev(&local, "HEAD") }))
        .await;
    assert_eq!(land, StatusCode::NOT_FOUND);

    // 3. Create feature branch with a rename + new file, push over SSH, open PR #1.
    assert!(git_in(&local, &["checkout", "-b", "feat/work"], None).status.success());
    std::fs::rename(local.join("old.txt"), local.join("renamed.txt")).unwrap();
    std::fs::write(local.join("added.txt"), "new file\n").unwrap();
    assert!(git_in(&local, &["add", "-A"], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "feat commit 1"], None).status.success());
    let c1 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();
    let push_feat = git_in(&local, &["push", "origin", "feat/work"], Some(&key_path));
    assert!(push_feat.status.success());

    let pr_resp = h
        .http
        .post(format!("{}/api/v1/repos/default/demo/pulls", h.base_url))
        .bearer_auth(&agent_tok)
        .json(&CreatePullRequest {
            title: "Add feature".into(),
            body: "details".into(),
            head_branch: "feat/work".into(),
            base_branch: Some("main".into()),
            merge_strategy: MergeStrategy::Squash,
            depends_on_pr: None,
            meta: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(pr_resp.status(), StatusCode::CREATED);
    let pr: PullRequest = pr_resp.json().await.unwrap();
    assert_eq!(pr.number, 1);
    assert_eq!(pr.head_oid, c1);

    // Inspect PR #1 -> verify on-demand `changed_files` with rename old_path.
    let pr_view: PullRequest = h
        .http
        .get(format!("{}/api/v1/repos/default/demo/pulls/1", h.base_url))
        .bearer_auth(&agent_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cf = pr_view.changed_files.expect("changed_files present");
    assert!(!cf.truncated);
    assert!(cf.files.iter().any(|f| f.path == "added.txt" && f.status == "A"));
    assert!(cf.files.iter().any(|f| f.path == "renamed.txt" && f.old_path.as_deref() == Some("old.txt")));

    // 4. Push second commit to `feat/work` -> PR #1 head_oid must update automatically.
    std::fs::write(local.join("added.txt"), "updated\n").unwrap();
    assert!(git_in(&local, &["add", "-A"], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "feat commit 2"], None).status.success());
    let c2 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();
    assert!(git_in(&local, &["push", "origin", "feat/work"], Some(&key_path)).status.success());

    let pr_after: PullRequest = h
        .http
        .get(format!("{}/api/v1/repos/default/demo/pulls/1", h.base_url))
        .bearer_auth(&agent_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pr_after.head_oid, c2);

    // 5. An approval for a STALE head is refused; one for the live head and a green build bring the PR into `main`.
    let approve = "repos/default/demo/pulls/1/approve";
    let (stale, _) = h.call("POST", approve, &reviewer_tok, json!({ "expected_head_oid": c1 })).await;
    assert_eq!(stale, StatusCode::CONFLICT);
    h.ok("POST", approve, &reviewer_tok, json!({ "expected_head_oid": c2 })).await;
    h.ok("POST", "repos/default/demo/pulls/1/enqueue", &agent_tok, json!({ "priority": 0 })).await;
    let job = h.build("demo", &worker_tok, &[], &[]).await;

    // 6. `main` is exactly the commit that was built, and PR #1 is merged as it.
    let bare = h.server.state.repo_path("default", "demo");
    assert_eq!(rev(&bare, "refs/heads/main"), job.head_oid);
    let pr_merged: PullRequest = serde_json::from_value(h.ok("GET", "repos/default/demo/pulls/1", &agent_tok, json!(null)).await).unwrap();
    assert_eq!(pr_merged.state, PrState::Merged);
    assert_eq!(pr_merged.merged_commit_oid.as_deref(), Some(job.head_oid.as_str()));

    // 7. Events catch-up has monotonic seq & strict tenant isolation.
    let events: Vec<Event> = h
        .http
        .get(format!("{}/api/v1/events?since=0", h.base_url))
        .bearer_auth(&agent_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    assert!(events.iter().any(|e| e.event_type == "pr.merged"));
    assert!(events.iter().any(|e| e.event_type == "branch.landed"));

    let outsider_events: Vec<Event> = h
        .http
        .get(format!("{}/api/v1/events?since=0", h.base_url))
        .bearer_auth(&outsider_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(outsider_events.is_empty(), "outsider must see zero events from private repo");

    // 8. Verify `sg` CLI binary works against this server.
    let sg_bin = common::sg_program();
    let sg_out = Command::new(&sg_bin)
        .args([
            "--url",
            &h.base_url,
            "--token",
            &agent_tok,
            "--repo",
            "default/demo",
            "--json",
            "pr",
            "list",
        ])
        .output()
        .expect("failed executing sg");
    assert!(
        sg_out.status.success(),
        "sg stderr: {}",
        String::from_utf8_lossy(&sg_out.stderr)
    );
    let cli_prs: Vec<PullRequest> = serde_json::from_slice(&sg_out.stdout).unwrap();
    assert_eq!(cli_prs.len(), 1);
    assert_eq!(cli_prs[0].state, PrState::Merged);

    h.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn trials_multivariant_expect_fail_quotas_capacity_supersede_and_idempotency() {
    let h = TestHarness::start().await;
    let agent_tok = h
        .create_principal_with_token("agent-1", PrincipalKind::Agent, vec![TokenScope::RepoWrite])
        .await;
    let worker_tok = h
        .create_principal_with_token("worker-1", PrincipalKind::Service, vec![TokenScope::CiWorker])
        .await;

    let mut cfg = RepoConfig::default();
    cfg.max_active_trials_per_agent = 2;
    cfg.max_concurrent_trials = 1;
    cfg.default_max_attempts = 2;
    h.create_repo("trials", Some(cfg)).await;
    h.add_member("trials", "agent-1", RepoRole::Write).await;
    h.add_member("trials", "worker-1", RepoRole::CiWorker).await;

    // Seed commits directly into bare repo for fast test setup.
    let work = TempDir::new().unwrap();
    let local = work.path().join("r");
    std::fs::create_dir_all(&local).unwrap();
    let c0 = init_local_repo_with_commit(&local);
    std::fs::write(local.join("f1.txt"), "v1\n").unwrap();
    assert!(git_in(&local, &["add", "."], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "v1"], None).status.success());
    let c1 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();
    std::fs::write(local.join("f2.txt"), "v2\n").unwrap();
    assert!(git_in(&local, &["add", "."], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "v2"], None).status.success());
    let c2 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    let bare_path = h.server.state.repo_path("default", "trials");
    assert!(
        git_in(
            &local,
            &["push", bare_path.to_str().unwrap(), "HEAD:refs/heads/main"],
            None
        )
        .status
        .success()
    );

    // 1. Strict idempotency: same key + same body replays; different body -> 409.
    let trial_body = CreateTrialRequest {
        base_ref: Some("main".into()),
        commit_oid: None,
        expect_fail: vec![],
        variants: Some(vec![
            TrialVariantInput {
                name: "clean".into(),
                commit_oid: c1.clone(),
                expect_fail: vec![],
            },
            TrialVariantInput {
                name: "planted-fault".into(),
                commit_oid: c2.clone(),
                expect_fail: vec!["Suite#testBug".into()],
            },
        ]),
        profile: "quick".into(),
        priority: 100, // clamped for non-admin!
        supersede_key: Some("task-1".into()),
        meta: None,
    };

    let t1_a: Job = h
        .http
        .post(format!("{}/api/v1/repos/default/trials/trials", h.base_url))
        .bearer_auth(&agent_tok)
        .header("Idempotency-Key", "idem-1")
        .json(&trial_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t1_a.variants.len(), 2);
    assert_eq!(t1_a.variants[0].target_ref, format!("refs/trials/{}/v0", t1_a.id));
    assert_eq!(t1_a.variants[1].target_ref, format!("refs/trials/{}/v1", t1_a.id));
    assert_eq!(t1_a.priority, 20, "non-admin priority must be clamped");

    // Exact replay returns same job id.
    let t1_b: Job = h
        .http
        .post(format!("{}/api/v1/repos/default/trials/trials", h.base_url))
        .bearer_auth(&agent_tok)
        .header("Idempotency-Key", "idem-1")
        .json(&trial_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(t1_a.id, t1_b.id);

    // Same key + different body -> 409 IdempotencyKeyConflict.
    let mismatch = h
        .http
        .post(format!("{}/api/v1/repos/default/trials/trials", h.base_url))
        .bearer_auth(&agent_tok)
        .header("Idempotency-Key", "idem-1")
        .json(&CreateTrialRequest {
            base_ref: Some("main".into()),
            commit_oid: Some(c0.clone()),
            expect_fail: vec![],
            variants: None,
            profile: "quick".into(),
            priority: 10,
            supersede_key: None,
            meta: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status(), StatusCode::CONFLICT);
    let env: ApiErrorEnvelope = mismatch.json().await.unwrap();
    assert_eq!(env.error.code, ErrorCode::IdempotencyKeyConflict);

    // 2. Worker claims job #1 -> capacity cap (max_concurrent_trials=1) blocks claiming job #2.
    let claimed1: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w1".into(),
            repo: Some("default/trials".into()),
            kinds: None,
            profiles: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claimed1.job.id, t1_a.id);

    // Submit trial #2 with same supersede_key -> job #1 enters `cancelling` (STILL holds the 1 trial slot!).
    let t2: Job = h
        .http
        .post(format!("{}/api/v1/repos/default/trials/trials", h.base_url))
        .bearer_auth(&agent_tok)
        .json(&CreateTrialRequest {
            base_ref: Some("main".into()),
            commit_oid: Some(c2.clone()),
            expect_fail: vec!["Suite#testBug".into()],
            variants: None,
            profile: "quick".into(),
            priority: 10,
            supersede_key: Some("task-1".into()),
            meta: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Per-agent quota (max_active=2): job #1 (cancelling) + job #2 (queued) = 2 -> job #3 MUST get 429!
    let quota_hit = h
        .http
        .post(format!("{}/api/v1/repos/default/trials/trials", h.base_url))
        .bearer_auth(&agent_tok)
        .json(&CreateTrialRequest {
            base_ref: Some("main".into()),
            commit_oid: Some(c1.clone()),
            expect_fail: vec![],
            variants: None,
            profile: "quick".into(),
            priority: 10,
            supersede_key: None,
            meta: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(quota_hit.status(), StatusCode::TOO_MANY_REQUESTS);

    // Worker 2 tries to claim job #2 while job #1 is `cancelling` -> MUST get 204 (slot still occupied!).
    let blocked_claim = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w2".into(),
            repo: Some("default/trials".into()),
            kinds: None,
            profiles: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_claim.status(), StatusCode::NO_CONTENT);

    // Heartbeat for job #1 tells worker `cancelled: true`.
    let hb: HeartbeatResponse = h
        .http
        .post(format!("{}/api/v1/jobs/{}/heartbeat", h.base_url, t1_a.id))
        .bearer_auth(&worker_tok)
        .json(&HeartbeatRequest {
            worker_id: "w1".into(),
            lease_token: claimed1.lease_token.clone(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hb.cancelled);

    // Worker reports job #1 cancelled -> frees the slot!
    let rep1: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, t1_a.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: claimed1.lease_token.clone(),
            outcome: WorkerOutcome::Cancelled,
            summary: None,
            first_error: None,
            variant_results: vec![],
            log: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rep1.state, JobState::Cancelled);

    // Now worker claims job #2, reports infra_error -> requeued, and the try does not count.
    let claimed2a: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w1".into(),
            repo: Some("default/trials".into()),
            kinds: None,
            profiles: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claimed2a.job.id, t2.id);
    assert_eq!(claimed2a.job.attempt, 1);

    let requeued: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, t2.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: claimed2a.lease_token.clone(),
            outcome: WorkerOutcome::InfraError,
            summary: Some("runner OOM".into()),
            first_error: Some("OOM".into()),
            variant_results: vec![],
            log: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(requeued.state, JobState::Queued);

    // Reclaim job #2 (attempt 1 again), verify stale lease_token fails, then pass exact expect_fail.
    let claimed2b: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w2".into(),
            repo: Some("default/trials".into()),
            kinds: None,
            profiles: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claimed2b.job.attempt, 1);

    let stale_rep = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, t2.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: claimed2a.lease_token,
            outcome: WorkerOutcome::Completed,
            summary: None,
            first_error: None,
            variant_results: vec![],
            log: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(stale_rep.status(), StatusCode::CONFLICT);

    let passed: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, t2.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w2".into(),
            lease_token: claimed2b.lease_token,
            outcome: WorkerOutcome::Completed,
            summary: Some("expect_fail matched".into()),
            first_error: None,
            variant_results: vec![VariantReportInput {
                index: 0,
                commit_oid: claimed2b.job.variants[0].commit_oid.clone(),
                tree_oid: h.tree_of(&claimed2b.job),
                compiler_errors: vec![],
                test_runner_completed: true,
                failed_tests: vec!["Suite#testBug".into()],
                infra_error: false,
                first_error: None,
                summary: None,
                log_url: None,
            }],
            log: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(passed.state, JobState::Passed);

    h.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crash_recovery_heals_pending_ref_ops_stale_locks_and_drifted_prs() {
    let h = TestHarness::start().await;
    let admin = h.server.state.get_principal_by_name("admin").unwrap();
    let repo = h.create_repo("crash", None).await;

    let work = TempDir::new().unwrap();
    let local = work.path().join("r");
    std::fs::create_dir_all(&local).unwrap();
    let c0 = init_local_repo_with_commit(&local);
    std::fs::write(local.join("a.txt"), "1\n").unwrap();
    assert!(git_in(&local, &["add", "."], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "c1"], None).status.success());
    let c1 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();
    std::fs::write(local.join("b.txt"), "2\n").unwrap();
    assert!(git_in(&local, &["add", "."], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "c2"], None).status.success());
    let c2 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    let bare_path = h.server.state.repo_path("default", "crash");
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c0}:refs/heads/main")], None).status.success());
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c1}:refs/heads/feat1")], None).status.success());
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c1}:refs/heads/feat2")], None).status.success());

    let pr1 = h
        .server
        .state
        .create_pr(
            &admin,
            &repo,
            CreatePullRequest {
                title: "PR1".into(),
                body: "".into(),
                head_branch: "feat1".into(),
                base_branch: Some("main".into()),
                merge_strategy: MergeStrategy::Squash,
                depends_on_pr: None,
                meta: None,
            },
        )
        .await
        .unwrap();
    let pr2 = h
        .server
        .state
        .create_pr(
            &admin,
            &repo,
            CreatePullRequest {
                title: "PR2".into(),
                body: "".into(),
                head_branch: "feat2".into(),
                base_branch: Some("main".into()),
                merge_strategy: MergeStrategy::Squash,
                depends_on_pr: None,
                meta: None,
            },
        )
        .await
        .unwrap();

    // Simulate crash state:
    // (a) Stale packed-refs.lock left behind by a crashed process
    let stale_lock = bare_path.join("packed-refs.lock");
    std::fs::write(&stale_lock, b"stale").unwrap();
    assert!(stale_lock.exists());

    // (b) `feat2` moved to `c2` in Git, while SQLite still shows `c1` (the row is behind)
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c2}:refs/heads/feat2")], None).status.success());

    // (c) `main` already updated to `c1` in Git, with `ref_ops` stuck in `pending` before DB Tx 2!
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c1}:refs/heads/main")], None).status.success());
    let payload = json!({ "batch_id": 0, "merged_prs": [{ "number": pr1.number, "expected_head_oid": c1, "commit_oid": c1 }] });
    h.server
        .state
        .db
        .with_immediate_tx(|tx| {
            tx.execute(
                "INSERT INTO ref_ops (repo_id, branch, expected_old_oid, target_oid, domain_payload_json, state, created_at)
                 VALUES (?1, 'main', ?2, ?3, ?4, 'pending', 1)",
                rusqlite::params![repo.id, c0, c1, payload.to_string()],
            )?;
            // (d) Orphan pending_ref job
            tx.execute(
                "INSERT INTO jobs (repo_id, kind, requested_by, priority, profile, base_oid, head_oid, variants_json, state, created_at)
                 VALUES (?1, 'trial', ?2, 10, 'quick', ?3, ?4, '[]', 'pending_ref', 1)",
                rusqlite::params![repo.id, admin.id, c0, c1],
            )?;
            Ok(())
        })
        .unwrap();

    // Run startup recovery!
    h.start_again().await;

    // Verify all 4 simulated crash artifacts healed cleanly!
    assert!(!stale_lock.exists(), "stale packed-refs.lock must be reaped");
    let pr1_after = h.server.state.get_pr_row(repo.id, pr1.number).unwrap();
    assert_eq!(pr1_after.state, PrState::Merged);
    assert_eq!(pr1_after.merged_commit_oid.as_deref(), Some(c1.as_str()));

    let pr2_after = h.server.state.get_pr_row(repo.id, pr2.number).unwrap();
    assert_eq!(pr2_after.head_oid, c2, "drifted PR #2 head must reconcile to live Git ref");

    let jobs = h.server.state.list_jobs(repo.id, None, None, None, 10).unwrap();
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].state, JobState::Cancelled);

    let pending_ops: i64 = h
        .server
        .state
        .db
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM ref_ops WHERE state = 'pending'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(pending_ops, 0);

    h.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m2_stacks_survive_squash_after_main_merge_approvals_drivers_and_backup() {
    let h = TestHarness::start().await;
    let author_tok = h
        .create_principal_with_token("author", PrincipalKind::Agent, vec![TokenScope::RepoWrite])
        .await;
    let reviewer_tok = h
        .create_principal_with_token("reviewer", PrincipalKind::User, vec![TokenScope::RepoWrite])
        .await;
    let sec_tok = h
        .create_principal_with_token("sec-lead", PrincipalKind::User, vec![TokenScope::RepoWrite])
        .await;
    let worker_tok = h
        .create_principal_with_token("ci-1", PrincipalKind::Service, vec![TokenScope::CiWorker])
        .await;

    let mut cfg = RepoConfig::default();
    cfg.approval_rules = vec![
        PathApprovalRule {
            path_glob: "**".into(),
            required_count: 1,
            required_approvers: vec![],
            hand_edits_allowed: vec![],
        },
        PathApprovalRule {
            path_glob: "security/**".into(),
            required_count: 2,
            required_approvers: vec!["sec-lead".into()],
            hand_edits_allowed: vec![],
        },
    ];
    cfg.merge_drivers = vec![
        MergeDriverRule {
            path_glob: "**/pom.xml".into(),
            driver: MergeDriverKind::PomXml,
        },
        MergeDriverRule {
            path_glob: "pom.xml".into(),
            driver: MergeDriverKind::PomXml,
        },
    ];
    let repo = h.create_repo("stackrepo", Some(cfg)).await;
    h.add_member("stackrepo", "author", RepoRole::Write).await;
    h.add_member("stackrepo", "reviewer", RepoRole::Write).await;
    h.add_member("stackrepo", "sec-lead", RepoRole::Write).await;
    h.add_member("stackrepo", "ci-1", RepoRole::CiWorker).await;

    let work = TempDir::new().unwrap();
    let local = work.path().join("r");
    std::fs::create_dir_all(&local).unwrap();
    assert!(git_in(&local, &["init", "-b", "main"], None).status.success());
    std::fs::write(local.join("shared.txt"), "line1\nline2\nline3\nline4\nline5\n").unwrap();
    std::fs::write(local.join("main_only.txt"), "m0\n").unwrap();
    std::fs::write(
        local.join("pom.xml"),
        "<project>\n  <modules>\n    <module>core</module>\n    <module>legacy</module>\n  </modules>\n</project>\n",
    )
    .unwrap();
    assert!(git_in(&local, &["add", "."], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "m0"], None).status.success());
    let m0 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    // Branch A modifies shared.txt top lines (2 commits to be squashed!)
    assert!(git_in(&local, &["checkout", "-b", "feat-a"], None).status.success());
    std::fs::write(local.join("shared.txt"), "line1-A1\nline2\nline3\nline4\nline5\n").unwrap();
    assert!(git_in(&local, &["commit", "-am", "a1"], None).status.success());
    std::fs::write(local.join("shared.txt"), "line1-A2\nline2-A2\nline3\nline4\nline5\n").unwrap();
    assert!(git_in(&local, &["commit", "-am", "a2"], None).status.success());
    let a_head = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    // Branch B stacks on A, edits shared.txt line 5 + adds security/policy.txt
    assert!(git_in(&local, &["checkout", "-b", "feat-b"], None).status.success());
    std::fs::create_dir_all(local.join("security")).unwrap();
    std::fs::write(local.join("security/policy.txt"), "allow=strict\n").unwrap();
    std::fs::write(local.join("shared.txt"), "line1-A2\nline2-A2\nline3\nline4\nline5-B\n").unwrap();
    assert!(git_in(&local, &["add", "."], None).status.success());
    assert!(git_in(&local, &["commit", "-m", "b1"], None).status.success());

    // Advance main to M1 (independent change + pom.xml deletion & addition!)
    assert!(git_in(&local, &["checkout", "main"], None).status.success());
    std::fs::write(local.join("main_only.txt"), "m1\n").unwrap();
    std::fs::write(
        local.join("pom.xml"),
        "<project>\n  <modules>\n    <module>core</module>\n    <module>mod-main</module>\n  </modules>\n</project>\n",
    )
    .unwrap();
    assert!(git_in(&local, &["commit", "-am", "m1"], None).status.success());
    let m1 = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    // Now B merges M1.
    assert!(git_in(&local, &["checkout", "feat-b"], None).status.success());
    assert!(git_in(&local, &["merge", "--no-edit", "main"], None).status.success());
    let b_head = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();

    // Push main (m1), feat-a, feat-b into bare repo.
    let bare = h.server.state.repo_path("default", "stackrepo");
    let bare_s = bare.to_str().unwrap();
    assert!(git_in(&local, &["push", bare_s, "main:refs/heads/main"], None).status.success());
    assert!(git_in(&local, &["push", bare_s, "feat-a:refs/heads/feat-a"], None).status.success());
    assert!(git_in(&local, &["push", bare_s, "feat-b:refs/heads/feat-b"], None).status.success());

    // Create PR #1 (feat-a) and stacked PR #2 (feat-b depends_on 1).
    let pr1: PullRequest = h
        .http
        .post(format!("{}/api/v1/repos/default/stackrepo/pulls", h.base_url))
        .bearer_auth(&author_tok)
        .json(&CreatePullRequest {
            title: "PR A".into(),
            body: "".into(),
            head_branch: "feat-a".into(),
            base_branch: Some("main".into()),
            merge_strategy: MergeStrategy::Squash,
            depends_on_pr: None,
            meta: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pr1.number, 1);

    let pr2: PullRequest = h
        .http
        .post(format!("{}/api/v1/repos/default/stackrepo/pulls", h.base_url))
        .bearer_auth(&author_tok)
        .json(&CreatePullRequest {
            title: "PR B (stacked on A)".into(),
            body: "".into(),
            head_branch: "feat-b".into(),
            base_branch: Some("main".into()),
            merge_strategy: MergeStrategy::Squash,
            depends_on_pr: Some(1),
            meta: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pr2.number, 2);
    assert_eq!(pr2.depends_on_pr, Some(1));
    assert_eq!(pr2.parent_base_oid.as_deref(), Some(a_head.as_str()));

    // Verify GET /pulls/2 shows ONLY B's changes (not main_only.txt from M1!).
    let pr2_view: PullRequest = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let files2 = &pr2_view.changed_files.unwrap().files;
    assert!(files2.iter().any(|f| f.path == "security/policy.txt"));
    assert!(
        !files2.iter().any(|f| f.path == "main_only.txt"),
        "stacked PR diff must not include merged main_only.txt!"
    );

    // Self-approval MUST be rejected (403).
    let self_app = h
        .http
        .post(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approve", h.base_url))
        .bearer_auth(&author_tok)
        .json(&ApprovePrRequest { expected_head_oid: None })
        .send()
        .await
        .unwrap();
    assert_eq!(self_app.status(), StatusCode::FORBIDDEN);

    // Reviewer approves PR #2 -> security/** rule still needs sec-lead (2 total).
    let app1 = h
        .http
        .post(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approve", h.base_url))
        .bearer_auth(&reviewer_tok)
        .json(&ApprovePrRequest {
            expected_head_oid: Some(b_head.clone()),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(app1.status(), StatusCode::OK);
    let st1: ApprovalStatus = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approvals", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!st1.satisfied);
    assert_eq!(st1.missing_rules[0].missing_approvers, vec!["sec-lead"]);

    // sec-lead approves PR #2 -> now satisfied!
    let app2 = h
        .http
        .post(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approve", h.base_url))
        .bearer_auth(&sec_tok)
        .json(&ApprovePrRequest { expected_head_oid: None })
        .send()
        .await
        .unwrap();
    assert_eq!(app2.status(), StatusCode::OK);

    // PR #1 goes through the queue: approved, built, squashed onto M1.
    h.ok("POST", "repos/default/stackrepo/pulls/1/approve", &reviewer_tok, json!({})).await;
    h.ok("POST", "repos/default/stackrepo/pulls/1/enqueue", &author_tok, json!({ "priority": 0 })).await;
    let s_a = h.build("stackrepo", &worker_tok, &[], &[]).await.head_oid;
    assert_eq!(rev(&bare, "refs/heads/main"), s_a);
    assert_eq!(rev(&bare, "refs/heads/main^"), m1);

    // Verify PR #2 was AUTOMATICALLY restacked onto S_A with ZERO conflict,
    // `refs/heads/feat-b` was NOT touched, `refs/pull/2/restacked` exists, AND BOTH approvals CARRIED OVER!
    let pr2_after: PullRequest = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pr2_after.depends_on_pr, None, "PR #2 must be promoted onto main");
    assert_eq!(pr2_after.head_oid, b_head, "author head_oid must remain untouched");
    let restacked_oid = pr2_after.restacked_oid.expect("PR #2 must have restacked_oid");
    let restacked_ref = servegitd::git::resolve_ref(&bare, "refs/pull/2/restacked", 10)
        .await
        .unwrap();
    assert_eq!(restacked_ref.as_deref(), Some(restacked_oid.as_str()));

    let st_after: ApprovalStatus = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approvals", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(st_after.satisfied, "approvals MUST survive squash-restack of parent A!");
    assert!(
        st_after
            .approvals
            .iter()
            .filter(|a| a.state == ApprovalState::CarriedOver)
            .count()
            == 2
    );

    // Sync local branch to `refs/pull/2/restacked`, push an empty commit -> approval survives!
    assert!(git_in(&local, &["checkout", "feat-b"], None).status.success());
    assert!(git_in(&local, &["fetch", bare_s, "refs/pull/2/restacked"], None).status.success());
    assert!(git_in(&local, &["reset", "--hard", "FETCH_HEAD"], None).status.success());
    assert!(git_in(&local, &["commit", "--allow-empty", "-m", "empty after sync"], None).status.success());
    assert!(git_in(&local, &["push", "--force", bare_s, "feat-b:refs/heads/feat-b"], None).status.success());
    h.server.state.reconcile_repo_prs(&repo, None).await.unwrap();
    // Stale `refs/pull/2/restacked` MUST be cleaned up once author pushes directly!
    assert!(
        servegitd::git::resolve_ref(&bare, "refs/pull/2/restacked", 10)
            .await
            .unwrap()
            .is_none()
    );
    let st_after_empty: ApprovalStatus = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approvals", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(st_after_empty.satisfied, "approvals MUST survive empty commit after sync!");

    // Verify Close -> Push unreviewed edit -> Reopen CANNOT bypass content-tied approvals (C1)!
    let close_r = h
        .http
        .patch(format!("{}/api/v1/repos/default/stackrepo/pulls/2", h.base_url))
        .bearer_auth(&author_tok)
        .json(&UpdatePullRequest {
            title: None,
            body: None,
            state: Some(PrState::Closed),
            merge_strategy: None,
            meta: None,
            depends_on_pr: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(close_r.status(), StatusCode::OK);
    std::fs::write(local.join("security/policy.txt"), "allow=relaxed\n").unwrap();
    assert!(git_in(&local, &["commit", "-am", "sneaky 1-line edit while closed"], None).status.success());
    assert!(git_in(&local, &["push", bare_s, "feat-b:refs/heads/feat-b"], None).status.success());
    let reopen_r = h
        .http
        .patch(format!("{}/api/v1/repos/default/stackrepo/pulls/2", h.base_url))
        .bearer_auth(&author_tok)
        .json(&UpdatePullRequest {
            title: None,
            body: None,
            state: Some(PrState::Open),
            merge_strategy: None,
            meta: None,
            depends_on_pr: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(reopen_r.status(), StatusCode::OK);

    let st_cancelled: ApprovalStatus = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2/approvals", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!st_cancelled.satisfied, "Close -> Push 1-line edit -> Reopen MUST cancel approval!");

    let res_diff: ResolutionDiffResponse = h
        .http
        .get(format!("{}/api/v1/repos/default/stackrepo/pulls/2/resolution-diff", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(res_diff.has_resolution_delta);
    assert!(res_diff.diff.contains("allow=relaxed"));

    // Verify pom.xml server merge driver resolves real Git 3-way conflict respecting deletions!
    assert!(git_in(&local, &["checkout", "-b", "feat-pom", &m0], None).status.success());
    std::fs::write(
        local.join("pom.xml"),
        "<project>\n  <modules>\n    <module>core</module>\n    <module>legacy</module>\n    <module>mod-pr</module>\n  </modules>\n</project>\n",
    )
    .unwrap();
    assert!(git_in(&local, &["commit", "-am", "add mod-pr"], None).status.success());
    let pom_pr_oid = String::from_utf8_lossy(&git_in(&local, &["rev-parse", "HEAD"], None).stdout)
        .trim()
        .to_string();
    assert!(git_in(&local, &["push", bare_s, "feat-pom:refs/heads/feat-pom"], None).status.success());

    let pom_merge = servegitd::merge::merge_tree_3way(
        &bare,
        &m0,
        &m1,
        &pom_pr_oid,
        &repo.config.merge_drivers,
        30,
    )
    .await
    .unwrap();
    let merged_pom_tree = match pom_merge {
        servegitd::merge::MergeOutcome::Clean { tree_oid } => tree_oid,
        other => panic!("pom.xml driver should resolve cleanly: {other:?}"),
    };
    let pom_cat = servegitd::git::run_git_output(
        Some(&bare),
        &["show", &format!("{merged_pom_tree}:pom.xml")],
        None,
        10,
    )
    .await
    .unwrap();
    let pom_text = String::from_utf8_lossy(&pom_cat.stdout);
    assert!(pom_text.contains("<module>mod-main</module>"));
    assert!(pom_text.contains("<module>mod-pr</module>"));
    assert!(!pom_text.contains("<module>legacy</module>"), "deleted module must stay deleted!");

    // Backup + automated restore verification test!
    let backup_file = work.path().join("backup.tar");
    let manifest = servegitd::backup::create_backup(&h.server.state, &backup_file)
        .await
        .expect("backup failed");
    assert_eq!(manifest.repos.len(), 1);
    let verify = servegitd::backup::verify_backup_restore_test(&backup_file, 30)
        .await
        .expect("verify failed");
    assert!(verify.ok, "backup verify errors: {:?}", verify.errors);
    assert_eq!(verify.repos_verified, 1);
    assert!(verify.objects_verified > 0);

    h.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m3_and_m4_speculative_queue_flaky_compile_suspect_and_issues() {
    let h = TestHarness::start().await;
    let author_tok = h
        .create_principal_with_token("agent-a", PrincipalKind::Agent, vec![TokenScope::RepoWrite])
        .await;
    let author2_tok = h
        .create_principal_with_token("agent-b", PrincipalKind::Agent, vec![TokenScope::RepoWrite])
        .await;
    let reviewer_tok = h
        .create_principal_with_token("rev-1", PrincipalKind::User, vec![TokenScope::RepoWrite])
        .await;
    let worker_tok = h
        .create_principal_with_token("ci-1", PrincipalKind::Service, vec![TokenScope::CiWorker])
        .await;

    let mut cfg = RepoConfig::default();
    cfg.approval_rules = vec![PathApprovalRule {
        path_glob: "**".into(),
        required_count: 1,
        required_approvers: vec![],
        hand_edits_allowed: vec![],
    }];
    cfg.queue = QueueConfig {
        enabled: true,
        paused: true,
        max_batch_size: 2,
        max_speculative_batches: 2,
        ..QueueConfig::default()
    };
    h.create_repo("qrepo", Some(cfg.clone())).await;
    h.add_member("qrepo", "agent-a", RepoRole::Write).await;
    h.add_member("qrepo", "agent-b", RepoRole::Write).await;
    h.add_member("qrepo", "rev-1", RepoRole::Write).await;
    h.add_member("qrepo", "ci-1", RepoRole::CiWorker).await;

    // Milestone 4: Create Issue #1 and dependent Issue #2 (blocked_by: [1]).
    let i1: Issue = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/issues", h.base_url))
        .bearer_auth(&author_tok)
        .json(&CreateIssueRequest {
            title: "Build module A".into(),
            body: "".into(),
            labels: vec!["agent-task".into()],
            blocked_by: vec![],
            meta: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(i1.number, 1);

    let i2: Issue = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/issues", h.base_url))
        .bearer_auth(&author_tok)
        .json(&CreateIssueRequest {
            title: "Follow-up module B".into(),
            body: "".into(),
            labels: vec!["agent-task".into()],
            blocked_by: vec![1],
            meta: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(i2.number, 2);

    // Issue #2 cannot be claimed while blocked by open Issue #1!
    let blocked_claim = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/issues/2/claim", h.base_url))
        .bearer_auth(&author_tok)
        .json(&ClaimIssueRequest { ttl_secs: 600 })
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_claim.status(), StatusCode::CONFLICT);

    // Agent A claims Issue #1 -> Agent B gets 409 Conflict racing for Issue #1!
    let claimed_i1: Issue = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/issues/1/claim", h.base_url))
        .bearer_auth(&author_tok)
        .json(&ClaimIssueRequest { ttl_secs: 600 })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(claimed_i1.assignee.as_deref(), Some("agent-a"));

    let race_claim = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/issues/1/claim", h.base_url))
        .bearer_auth(&author2_tok)
        .json(&ClaimIssueRequest { ttl_secs: 600 })
        .send()
        .await
        .unwrap();
    assert_eq!(race_claim.status(), StatusCode::CONFLICT);

    // Seed bare repo with main + 3 branches: b1 (Closes #1), b2 (bad compile), b3 (for speculative Group 2!).
    let work = TempDir::new().unwrap();
    let local = work.path().join("r");
    std::fs::create_dir_all(&local).unwrap();
    let _m0 = init_local_repo_with_commit(&local);
    let bare = h.server.state.repo_path("default", "qrepo");
    let bare_s = bare.to_str().unwrap();
    assert!(git_in(&local, &["push", bare_s, "main:refs/heads/main"], None).status.success());

    for (branch, fname) in [("b1", "mod_a.rs"), ("b2", "bad_mod.rs"), ("b3", "mod_c.rs")] {
        assert!(git_in(&local, &["checkout", "-b", branch, "main"], None).status.success());
        std::fs::write(local.join(fname), format!("// {branch}\n")).unwrap();
        assert!(git_in(&local, &["add", "."], None).status.success());
        assert!(git_in(&local, &["commit", "-m", branch], None).status.success());
        assert!(git_in(&local, &["push", bare_s, &format!("{branch}:refs/heads/{branch}")], None).status.success());
    }

    // Open PR #1 (Closes #1), PR #2 (bad), PR #3 (speculative group 2), and approve all 3.
    for (title, body, branch) in [
        ("PR 1", "Closes #1", "b1"),
        ("PR 2", "", "b2"),
        ("PR 3", "", "b3"),
    ] {
        let r = h
            .http
            .post(format!("{}/api/v1/repos/default/qrepo/pulls", h.base_url))
            .bearer_auth(&author_tok)
            .json(&CreatePullRequest {
                title: title.into(),
                body: body.into(),
                head_branch: branch.into(),
                base_branch: Some("main".into()),
                merge_strategy: MergeStrategy::Squash,
                depends_on_pr: None,
                meta: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }
    for n in [1, 2, 3] {
        let r = h
            .http
            .post(format!("{}/api/v1/repos/default/qrepo/pulls/{n}/approve", h.base_url))
            .bearer_auth(&reviewer_tok)
            .json(&ApprovePrRequest { expected_head_oid: None })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
    }

    // Non-lander (`reviewer`) MUST NOT be allowed to register flaky test waivers (403).
    let flk_denied = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/flaky-tests", h.base_url))
        .bearer_auth(&reviewer_tok)
        .json(&CreateFlakyTestRequest {
            test_name: "FlakyNet#timeout".into(),
            associated_paths: vec!["net/**".into()],
            expires_in_secs: 3600,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(flk_denied.status(), StatusCode::FORBIDDEN);

    // Admin registers a known flaky test (`FlakyNet#timeout`) associated ONLY with `net/**`.
    let flk = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/flaky-tests", h.base_url))
        .bearer_auth(&h.admin_token)
        .json(&CreateFlakyTestRequest {
            test_name: "FlakyNet#timeout".into(),
            associated_paths: vec!["net/**".into()],
            expires_in_secs: 3600,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(flk.status(), StatusCode::CREATED);

    // Verify circular `blocked_by` (#1 blocked by #2 while #2 is blocked by #1) is rejected!
    let cycle_resp = h
        .http
        .patch(format!("{}/api/v1/repos/default/qrepo/issues/1", h.base_url))
        .bearer_auth(&author_tok)
        .json(&UpdateIssueRequest {
            title: None,
            body: None,
            state: None,
            labels: None,
            blocked_by: Some(vec![2]),
            meta: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(cycle_resp.status(), StatusCode::CONFLICT);

    // Enqueue PR #1, #2, #3 while paused, then unpause so [1, 2] batch together in Group 1
    // and [3] forms Speculative Group 2 on top!
    for n in [1, 2, 3] {
        let r = h
            .http
            .post(format!("{}/api/v1/repos/default/qrepo/pulls/{n}/enqueue", h.base_url))
            .bearer_auth(&author_tok)
            .json(&EnqueuePrRequest { priority: 10, despite_claim: false })
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
    }
    cfg.queue.paused = false;
    let unpause = h
        .http
        .patch(format!("{}/api/v1/repos/default/qrepo/config", h.base_url))
        .bearer_auth(&h.admin_token)
        .json(&cfg)
        .send()
        .await
        .unwrap();
    assert_eq!(unpause.status(), StatusCode::OK);

    let qst = h.queue_pass("qrepo").await;
    assert_eq!(qst.active_batches.len(), 2, "must have Group 1 + Speculative Group 2");
    assert_eq!(qst.active_batches[0].pr_specs.len(), 2, "Group 1 must contain [PR #1, PR #2]");
    assert!(qst.active_batches[0].parent_batch_id.is_none());
    assert_eq!(qst.active_batches[1].parent_batch_id, Some(qst.active_batches[0].id));

    // A compiler error in a file only PR #2 changes: PR #1 and PR #3 are built next, PR #2 alone.
    h.build("qrepo", &worker_tok, &["bad_mod.rs:1: syntax error"], &[]).await;
    let q = h.queue_pass("qrepo").await;
    let groups: Vec<Vec<i64>> = q.active_batches.iter().map(|b| b.pr_specs.iter().map(|p| p.number).collect()).collect();
    assert_eq!(groups, [vec![1, 3], vec![2]]);

    // Red only in the known flaky test, whose code no PR here changes: the same commit is built once more.
    let first = h.build("qrepo", &worker_tok, &[], &["FlakyNet#timeout"]).await;

    // Verify flaky hit_count incremented and retry job spawned!
    let flk_list: Vec<FlakyTestEntry> = h
        .http
        .get(format!("{}/api/v1/repos/default/qrepo/flaky-tests", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(flk_list[0].hit_count, 1);

    // PR #2 is red alone, which is its own matter once the group below it is settled.
    h.build("qrepo", &worker_tok, &["bad_mod.rs:1: syntax error"], &[]).await;
    assert_eq!(h.queue_pass("qrepo").await.entries.len(), 3);

    // The second build is green -> PR #1 lands on `main`,
    // Issue #1 AUTO-CLOSES (`Closes #1`), and Issue #2 becomes UNBLOCKED!
    let second = h.build("qrepo", &worker_tok, &[], &[]).await;
    assert_ne!(second.id, first.id);
    assert_eq!(second.head_oid, first.head_oid);

    // Check PR #1 is merged, Issue #1 is auto-closed, and Issue #2 can now be claimed!
    let pr1_final: PullRequest = h
        .http
        .get(format!("{}/api/v1/repos/default/qrepo/pulls/1", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pr1_final.state, PrState::Merged);

    let i1_final: Issue = h
        .http
        .get(format!("{}/api/v1/repos/default/qrepo/issues/1", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(i1_final.state, IssueState::Closed);

    let claim_i2 = h
        .http
        .post(format!("{}/api/v1/repos/default/qrepo/issues/2/claim", h.base_url))
        .bearer_auth(&author2_tok)
        .json(&ClaimIssueRequest { ttl_secs: 600 })
        .send()
        .await
        .unwrap();
    assert_eq!(claim_i2.status(), StatusCode::OK);

    // Then PR #2 leaves.
    assert!(h.queue_pass("qrepo").await.entries.is_empty());

    // Verify `issue.unblocked` and `queue.evicted` (for PR #2) events were emitted!
    let events: Vec<Event> = h
        .http
        .get(format!("{}/api/v1/events?since=0&repo=default/qrepo", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(events.iter().any(|e| e.event_type == "issue.unblocked" && e.entity_id == "2"));
    assert!(events.iter().any(|e| e.event_type == "queue.evicted" && e.entity_id == "2"));

    h.server.shutdown().await;
}

// ---------------------------------------------------------------------------
// Who may put what into the branch, and whose work is whose
// ---------------------------------------------------------------------------

/// A principal with the role `write`, a key of its own and a clone.
struct Writer {
    token: String,
    key: PathBuf,
    dir: PathBuf,
    _tmp: TempDir,
}

impl Writer {
    fn git(&self, args: &[&str]) -> bool {
        let out = git_in(&self.dir, args, Some(&self.key));
        if !out.status.success() {
            eprintln!("git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        }
        out.status.success()
    }

    /// One commit with this file on what is checked out.
    fn commit(&self, file: &str, content: &str) -> String {
        let path = self.dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
        assert!(self.git(&["add", "-A"]) && self.git(&["commit", "-q", "-m", file]));
        rev(&self.dir, "HEAD")
    }

    /// `branch` from the imported main with one commit, pushed.
    fn branch(&self, branch: &str, file: &str, content: &str) -> String {
        assert!(self.git(&["checkout", "-q", "-b", branch, "origin/main"]));
        let head = self.commit(file, content);
        assert!(self.git(&["push", "-q", "origin", branch]));
        head
    }
}

impl TestHarness {
    /// The repository `demo` with an imported main, and its writers.
    async fn demo<const N: usize>(&self, config: RepoConfig, names: [&str; N]) -> [Writer; N] {
        self.demo_on("main", config, names).await
    }

    async fn demo_on<const N: usize>(&self, default_branch: &str, config: RepoConfig, names: [&str; N]) -> [Writer; N] {
        let repo = json!({ "org": "default", "name": "demo", "default_branch": default_branch, "config": config });
        self.ok("POST", "repos", &self.admin_token, repo).await;
        let source = TempDir::new().unwrap();
        init_local_repo_with_commit(source.path());
        assert!(git_in(source.path(), &["branch", "-M", default_branch], None).status.success());
        assert!(git_in(source.path(), &["branch", "imported"], None).status.success());
        self.import("demo", source.path()).await;
        let mut writers = Vec::new();
        for name in names {
            let token = self.create_principal_with_token(name, PrincipalKind::Agent, vec![TokenScope::RepoWrite]).await;
            self.add_member("demo", name, RepoRole::Write).await;
            let tmp = TempDir::new().unwrap();
            let (key, public) = generate_ssh_keypair(tmp.path());
            self.add_ssh_key(name, &public).await;
            let dir = tmp.path().join("clone");
            assert!(git_in(tmp.path(), &["clone", "-q", &self.ssh_url("default", "demo"), "clone"], Some(&key)).status.success());
            writers.push(Writer { token, key, dir, _tmp: tmp });
        }
        writers.try_into().ok().unwrap()
    }

    async fn open_pr(&self, by: &Writer, branch: &str) -> i64 {
        let pr = self.ok("POST", "repos/default/demo/pulls", &by.token, json!({ "title": branch, "head_branch": branch, "base_branch": "main" })).await;
        pr["number"].as_i64().unwrap()
    }

    async fn approve(&self, by: &Writer, pr: i64) -> StatusCode {
        self.call("POST", &format!("repos/default/demo/pulls/{pr}/approve"), &by.token, json!({})).await.0
    }

    async fn runner(&self) -> String {
        let token = self.create_principal_with_token("runner", PrincipalKind::Service, vec![TokenScope::CiWorker]).await;
        self.add_member("demo", "runner", RepoRole::CiWorker).await;
        token
    }

    /// Opened by `a`, approved by `b`, in the queue.
    async fn ready_pr(&self, a: &Writer, b: &Writer, branch: &str) -> i64 {
        a.branch(branch, &format!("{branch}.txt"), "new\n");
        let pr = self.open_pr(a, branch).await;
        assert_eq!(self.approve(b, pr).await, StatusCode::OK);
        self.enqueue(a, pr).await;
        pr
    }

    async fn enqueue(&self, by: &Writer, pr: i64) {
        self.ok("POST", &format!("repos/default/demo/pulls/{pr}/enqueue"), &by.token, json!({ "priority": 0 })).await;
    }

    fn sql(&self, statement: &str) -> usize {
        self.server.state.db.with_immediate_tx(|tx| Ok(tx.execute(statement, [])?)).unwrap()
    }

    async fn approved(&self, by: &Writer, pr: i64) -> bool {
        self.ok("GET", &format!("repos/default/demo/pulls/{pr}/approvals"), &by.token, json!(null)).await["satisfied"] == true
    }
}

/// Somebody else opening the PR, on the tip of a push or on a commit below it, does not make the pusher a reviewer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn whoever_pushed_a_commit_cannot_approve_it() {
    let h = TestHarness::start().await;
    let [a, b, c] = h.demo(one_approval(), ["a", "b", "c"]).await;

    assert!(a.git(&["checkout", "-q", "-b", "work", "origin/main"]));
    let below = a.commit("one.txt", "1\n");
    a.commit("two.txt", "2\n");
    assert!(a.git(&["push", "-q", "origin", "work"]));

    let tip = h.open_pr(&b, "work").await;
    assert_eq!(h.approve(&a, tip).await, StatusCode::FORBIDDEN);

    assert!(b.git(&["fetch", "-q", "origin"]) && b.git(&["push", "-q", "origin", &format!("{below}:refs/heads/part")]));
    let part = h.open_pr(&c, "part").await;
    assert_eq!(h.approve(&a, part).await, StatusCode::FORBIDDEN);
    assert_eq!(h.approve(&b, part).await, StatusCode::FORBIDDEN);
    assert!(!h.approved(&c, part).await);
    assert_eq!(h.approve(&c, tip).await, StatusCode::OK);
    assert!(h.approved(&c, tip).await);
}

/// The store of facts is emptied before it holds more bytes than it may, and nobody gets another answer by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_facts_of_pull_requests_are_bounded_by_bytes_and_computed_again() {
    let h = TestHarness::start().await;
    let [a, b, c] = h.demo(one_approval(), ["a", "b", "c"]).await;
    let state = &h.server.state;
    let repo = state.get_repo("default", "demo").unwrap();
    // The second commit of `one` is pushed by `b`: who may approve hangs on the commits, not on who opened it.
    let first = a.branch("one", "docs/one.txt", "1\n");
    assert!(b.git(&["fetch", "-q", "origin"]) && b.git(&["checkout", "-q", "-b", "more", "origin/one"]));
    let second = b.commit("src/two.txt", "2\n");
    assert!(b.git(&["push", "-q", "origin", "more"]));
    let mut prs = vec![h.open_pr(&a, "more").await];
    for name in ["x", "y"] {
        a.branch(name, &format!("{name}.txt"), "new\n");
        prs.push(h.open_pr(&a, name).await);
    }
    let held = || {
        let all = state.pr_facts.lock().unwrap();
        (all.by_head.len(), all.bytes)
    };
    state.pr_facts.lock().unwrap().by_head.clear();
    state.pr_facts.lock().unwrap().bytes = 0;

    let one = state.pr_facts(&repo, &h.pr(prs[0])).await.unwrap();
    state.pr_facts(&repo, &h.pr(prs[1])).await.unwrap();
    let (heads, bytes) = held();
    assert_eq!(heads, 2);
    assert!(std::sync::Arc::ptr_eq(&one, &state.pr_facts(&repo, &h.pr(prs[0])).await.unwrap()), "kept while there is room");
    assert_eq!(held(), (2, bytes), "an answer from the store adds nothing");

    state.pr_facts.lock().unwrap().most = bytes;
    state.pr_facts(&repo, &h.pr(prs[2])).await.unwrap();
    let (heads, after) = held();
    assert_eq!(heads, 1, "emptied before the third");
    assert!(after < bytes);

    let again = state.pr_facts(&repo, &h.pr(prs[0])).await.unwrap();
    assert!(!std::sync::Arc::ptr_eq(&one, &again), "computed again");
    assert_eq!(again.commits, [first, second].into());
    let files: Vec<_> = again.changed.files.iter().map(|f| (f.path.as_str(), f.status.as_str())).collect();
    assert_eq!(files, one.changed.files.iter().map(|f| (f.path.as_str(), f.status.as_str())).collect::<Vec<_>>());
    assert_eq!(files.iter().map(|f| f.0).collect::<Vec<_>>(), ["docs/one.txt", "src/two.txt"]);

    // With no room at all the store holds the last one asked for; the rules hold on facts that were computed again.
    state.pr_facts.lock().unwrap().most = 0;
    state.pr_facts(&repo, &h.pr(prs[1])).await.unwrap();
    assert_eq!(held().0, 1);
    assert_eq!(h.approve(&b, prs[0]).await, StatusCode::FORBIDDEN);
    assert_eq!(h.approve(&c, prs[0]).await, StatusCode::OK);
    assert!(h.approved(&c, prs[0]).await);
    assert_eq!(held().0, 1);
}

/// A file that the cut hides may be one no rule speaks of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_off_list_of_files_is_approved_only_under_a_rule_for_all() {
    let h = TestHarness::start().await;
    let docs = PathApprovalRule { path_glob: "docs/**".into(), required_count: 1, required_approvers: vec![], hand_edits_allowed: vec![] };
    let config = RepoConfig { approval_rules: vec![docs.clone()], changed_files_limit: 1, ..RepoConfig::default() };
    let [a, b] = h.demo(config, ["a", "b"]).await;

    a.branch("one", "docs/a.txt", "1\n");
    let one = h.open_pr(&a, "one").await;
    assert_eq!(h.approve(&b, one).await, StatusCode::OK);
    assert!(h.approved(&b, one).await);

    assert!(a.git(&["checkout", "-q", "-b", "two"]));
    a.commit("src/hidden.txt", "2\n");
    assert!(a.git(&["push", "-q", "origin", "two"]));
    let two = h.open_pr(&a, "two").await;
    assert_eq!(h.approve(&b, two).await, StatusCode::OK);
    assert!(!h.approved(&b, two).await);

    // A longer list reaches what was looked at before, too: now the file is seen, and named.
    h.configure(|c| c.changed_files_limit = 2).await;
    let status = h.ok("GET", &format!("repos/default/demo/pulls/{two}/approvals"), &b.token, json!({})).await;
    assert_eq!(status["missing_rules"][0]["path_glob"], "no rule covers src/hidden.txt", "{status}");

    let mut all = h.server.state.get_repo("default", "demo").unwrap().config;
    all.approval_rules = vec![docs, PathApprovalRule { path_glob: "**".into(), required_count: 1, required_approvers: vec![], hand_edits_allowed: vec![] }];
    h.ok("PATCH", "repos/default/demo/config", &h.admin_token, serde_json::to_value(&all).unwrap()).await;
    assert!(h.approved(&b, two).await);
}

/// A branch belongs to who pushed it first, also after its deletion; tags and imported branches belong to the admins.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nobody_rewrites_or_deletes_what_another_pushed() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let bare = h.server.state.repo_path("default", "demo");
    let work = a.branch("work", "a.txt", "a\n");

    // Another's branch: no rewrite, no deletion, no commit on top; and what comes in the same push does not count either.
    let other = b.branch("other", "b.txt", "b\n");
    assert!(!b.git(&["push", "-q", "--force", "origin", "other:work"]));
    assert!(!b.git(&["push", "-q", "origin", ":work"]));
    assert!(!b.git(&["push", "-q", "--force", "origin", "other:fresh", "other:work"]));
    assert_eq!(rev(&bare, "refs/heads/work"), work);
    assert!(a.git(&["push", "-q", "origin", "work:fresh"]));

    // Tags and what the import brought.
    assert!(!a.git(&["push", "-q", "origin", "work:refs/tags/v1"]));
    assert!(!a.git(&["push", "-q", "--force", "origin", "work:imported"]));
    assert!(!a.git(&["push", "-q", "origin", ":imported"]));
    // A client that says "new" of a branch that is there gets no name by it.
    let repo = h.server.state.get_repo("default", "demo").unwrap();
    let lie = servegitd::hook::HookRefUpdate { old_oid: ZERO_OID.into(), new_oid: work.clone(), ref_name: "refs/heads/imported".into() };
    assert!(h.server.state.accept_push(&repo, "a", &[lie], &[]).await.is_err());

    // One's own: everything, and the name is kept.
    assert!(a.git(&["commit", "-q", "--amend", "-m", "again"]) && a.git(&["push", "-q", "--force", "origin", "work"]));
    assert!(a.git(&["push", "-q", "origin", ":work"]));
    assert!(!b.git(&["push", "-q", "origin", "other:work"]));
    assert!(a.git(&["push", "-q", "origin", "work"]));

    // An admin hands it over.
    let hand_over = json!({ "branch": "work", "principal": "b" });
    assert_eq!(h.call("PUT", "repos/default/demo/branch-owner", &b.token, hand_over.clone()).await.0, StatusCode::FORBIDDEN);
    h.ok("PUT", "repos/default/demo/branch-owner", &h.admin_token, hand_over).await;
    assert!(!a.git(&["push", "-q", "origin", ":work"]));
    assert!(b.git(&["push", "-q", "--force", "origin", "other:work"]));
    assert_eq!(rev(&bare, "refs/heads/work"), other);
}

/// The branch takes what is approved and what was built, at the head it has now. Each case is a group whose build went
/// green and that lost one of these before it landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_unapproved_unbuilt_or_changed_becomes_main() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let bare = h.server.state.repo_path("default", "demo");
    let before = rev(&bare, "refs/heads/main");
    let main = || rev(&bare, "refs/heads/main");

    // No call moves it, not even an admin's.
    let head = a.branch("bare", "bare.txt", "nobody has read or built this\n");
    let bare_pr = h.open_pr(&a, "bare").await;
    let land = json!({ "branch": "main", "expected_old_oid": before, "target_oid": head,
                       "merged_prs": [{ "number": bare_pr, "expected_head_oid": head, "commit_oid": head }] });
    h.call("POST", "repos/default/demo/land", &h.admin_token, land).await;
    assert_eq!(main(), before, "moved without approval and build");

    // Unapproved: it waits, whoever asks for the queue.
    h.enqueue(&a, bare_pr).await;
    let status = h.queue_pass("demo").await;
    assert!(status.active_batches.is_empty());
    assert_eq!(status.entries[0].waiting_reason.as_deref(), Some("approval_required"));

    // Approved when the build began, not when it ended: the repository asks for two by then.
    let pr = h.ready_pr(&a, &b, "work").await;
    let build = h.claim("demo", &runner).await;
    let mut config = h.server.state.get_repo("default", "demo").unwrap().config;
    config.approval_rules[0].required_count = 2;
    h.ok("PATCH", "repos/default/demo/config", &h.admin_token, serde_json::to_value(&config).unwrap()).await;
    h.report("demo", &runner, build, &[], &[]).await;
    assert_eq!(main(), before, "not approved any more");
    config.approval_rules[0].required_count = 1;
    h.ok("PATCH", "repos/default/demo/config", &h.admin_token, serde_json::to_value(&config).unwrap()).await;

    // Unbuilt: the build that passed is one of another commit.
    let build = h.claim("demo", &runner).await;
    assert_eq!(h.sql(&format!("UPDATE jobs SET state = 'passed', head_oid = '{before}' WHERE id = {}", build.job.id)), 1);
    h.queue_pass("demo").await;
    assert_eq!(main(), before, "this commit was not built");

    // Changed after approval and start of the build; the server has not heard of it when the green report comes.
    let build = h.claim("demo", &runner).await;
    assert!(a.git(&["checkout", "-q", "work"]));
    let changed = a.commit("work.txt", "something else\n");
    assert!(a.git(&["push", "-q", bare.to_str().unwrap(), "work"]));
    h.report("demo", &runner, build, &[], &[]).await;
    assert_eq!(main(), before, "another head was built");
    assert!(!h.approved(&b, pr).await);

    // Approved, built, unchanged.
    assert_eq!(h.approve(&b, pr).await, StatusCode::OK);
    let built = h.build("demo", &runner, &[], &[]).await;
    assert_eq!(main(), built.head_oid);
    assert_eq!(rev(&bare, "main:work.txt"), rev(&bare, &format!("{changed}:work.txt")));
    assert_eq!(h.server.state.get_pr_row(built.repo_id, bare_pr).unwrap().state, PrState::Open);
}

/// Whoever approved may be disabled or a mere reader by the time the build is done. Counted at the moment of landing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_counts_only_while_its_giver_is_enabled_and_may_write() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let main = || rev(&h.server.state.repo_path("default", "demo"), "refs/heads/main");
    let before = main();
    let pr = h.ready_pr(&a, &b, "work").await;

    let build = h.claim("demo", &runner).await;
    h.ok("POST", "principals/b/disable", &h.admin_token, json!(null)).await;
    h.report("demo", &runner, build, &[], &[]).await;
    assert_eq!(main(), before, "landed on the word of a disabled principal");
    assert!(!h.approved(&a, pr).await);
    assert_eq!(h.queue_pass("demo").await.entries[0].waiting_reason.as_deref(), Some("approval_required"));

    h.ok("POST", "principals/b/enable", &h.admin_token, json!(null)).await;
    let build = h.claim("demo", &runner).await;
    h.add_member("demo", "b", RepoRole::Read).await;
    h.report("demo", &runner, build, &[], &[]).await;
    assert_eq!(main(), before, "landed on the word of a reader");
    assert!(!h.approved(&a, pr).await);

    h.add_member("demo", "b", RepoRole::Write).await;
    assert!(h.approved(&a, pr).await);
    let built = h.build("demo", &runner, &[], &[]).await;
    assert_eq!(main(), built.head_oid);
}

/// The default branch has another name than the configuration knows: nobody pushes to it, and its queue runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_default_branch_is_protected_whatever_its_name() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo_on("trunk", one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let trunk = || rev(&h.server.state.repo_path("default", "demo"), "refs/heads/trunk");
    let before = trunk();

    assert!(a.git(&["checkout", "-q", "-b", "work", "origin/trunk"]));
    a.commit("work.txt", "new\n");
    // Not only because an imported branch belongs to the admins.
    let owner = h.call("PUT", "repos/default/demo/branch-owner", &h.admin_token, json!({ "branch": "trunk", "principal": "a" })).await;
    assert!(owner.0.is_success(), "{owner:?}");
    assert!(!a.git(&["push", "-q", "origin", "work:trunk"]));
    assert_eq!(trunk(), before);

    assert!(a.git(&["push", "-q", "origin", "work"]));
    let pr = h.ok("POST", "repos/default/demo/pulls", &a.token, json!({ "title": "work", "head_branch": "work" })).await;
    let pr = pr["number"].as_i64().unwrap();
    assert_eq!(h.approve(&b, pr).await, StatusCode::OK);
    h.enqueue(&a, pr).await;
    h.server.state.advance_all_queues().await.unwrap();
    let repo = h.server.state.get_repo("default", "demo").unwrap();
    assert_eq!(h.server.state.get_queue_status(&repo, "trunk").unwrap().active_batches.len(), 1);
    let run = h.claim("demo", &runner).await;
    let head = run.job.head_oid.clone();
    h.report("demo", &runner, run, &[], &[]).await;
    assert_eq!(trunk(), head);
}

/// Killed after a group was closed and before its PRs were free. The code writes both at once; a database may still hold it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_prs_of_a_dead_group_go_on() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let mut config = h.server.state.get_repo("default", "demo").unwrap().config;
    config.queue.paused = true; // until both are in the row, so that they form one group
    h.ok("PATCH", "repos/default/demo/config", &h.admin_token, serde_json::to_value(&config).unwrap()).await;
    let one = h.ready_pr(&a, &b, "one").await;
    let two = h.ready_pr(&a, &b, "two").await;
    config.queue.paused = false;
    h.ok("PATCH", "repos/default/demo/config", &h.admin_token, serde_json::to_value(&config).unwrap()).await;
    let build = h.claim("demo", &runner).await;
    assert_eq!(h.sql("UPDATE queue_entries SET state = 'in_batch' WHERE state = 'in_batch'"), 2, "both in one group");

    h.sql("UPDATE queue_batches SET state = 'invalidated'"); // first: a pass of the server in between would judge the build
    h.sql(&format!("UPDATE jobs SET state = 'failed' WHERE id = {}", build.job.id));
    let status = h.queue_pass("demo").await;
    assert_eq!(status.active_batches.len(), 1, "the next pass builds them again");

    let built = h.build("demo", &runner, &[], &[]).await;
    assert_eq!(rev(&h.server.state.repo_path("default", "demo"), "refs/heads/main"), built.head_oid);
    for pr in [one, two] {
        assert_eq!(h.server.state.get_pr_row(built.repo_id, pr).unwrap().state, PrState::Merged);
    }
}

/// What a runner says of itself tells nothing about the commit: nine faults cost the job nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fault_of_the_runner_uses_up_no_try() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let pr = h.ready_pr(&a, &b, "one").await;
    for _ in 1..=9 {
        let job = h.fault(&runner).await;
        assert_eq!((&job["state"], &job["attempt"], &job["result"]["first_error"]), (&json!("queued"), &json!(0), &json!("disk full")));
    }
    h.build("demo", &runner, &[], &[]).await;
    assert_eq!(h.pr(pr).state, PrState::Merged);
}

/// No runner may have the room for a commit: the tenth fault ends the job, whichever runners met them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_job_that_meets_only_faults_of_runners_does_not_hold_the_queue_for_ever() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let other = h.create_principal_with_token("runner2", PrincipalKind::Service, vec![TokenScope::CiWorker]).await;
    h.add_member("demo", "runner2", RepoRole::CiWorker).await;
    let runners = [h.runner().await, other];
    let pr = h.ready_pr(&a, &b, "one").await;
    let mut job = json!({});
    for i in 1..=10 {
        job = h.fault(&runners[i % 2]).await;
    }
    let why = json!("no verdict after 10 faults of runners: disk full");
    assert_eq!((&job["state"], &job["attempt"], &job["result"]["first_error"]), (&json!("failed"), &json!(0), &why));
    let status = h.queue_pass("demo").await;
    assert!(status.active_batches.is_empty() && status.entries.iter().all(|e| e.pr_number != pr), "{status:?}");
}

/// A build that never gives a verdict costs the PR its place after three tries; it does not hold the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_without_a_verdict_does_not_hold_the_queue_for_ever() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let pr = h.ready_pr(&a, &b, "one").await;
    for attempt in 1..=3 {
        let claimed = h.claim("demo", &runner).await;
        assert_eq!(claimed.job.attempt, attempt);
        // Without a tree: it may be that there was nothing to build.
        let none = json!({ "worker_id": "w1", "lease_token": claimed.lease_token, "outcome": "completed", "first_error": "exit code 75", "variant_results": [{
            "index": 0, "commit_oid": claimed.job.variants[0].commit_oid, "tree_oid": "", "test_runner_completed": false, "infra_error": true }] });
        h.ok("POST", &format!("jobs/{}/report", claimed.job.id), &runner, none).await;
    }
    let status = h.queue_pass("demo").await;
    assert!(status.active_batches.is_empty() && status.entries.iter().all(|e| e.pr_number != pr), "{status:?}");
}

impl TestHarness {
    /// The runner takes a job and gives it back with a fault of its own.
    async fn fault(&self, runner: &str) -> serde_json::Value {
        let claimed = self.claim("demo", runner).await;
        assert_eq!(claimed.job.attempt, 1);
        let fault = json!({ "worker_id": "w1", "lease_token": claimed.lease_token, "outcome": "infra_error", "first_error": "disk full" });
        self.ok("POST", &format!("jobs/{}/report", claimed.job.id), runner, fault).await
    }

    async fn configure(&self, change: impl FnOnce(&mut RepoConfig)) {
        let mut config = self.server.state.get_repo("default", "demo").unwrap().config;
        change(&mut config);
        self.ok("PATCH", "repos/default/demo/config", &self.admin_token, serde_json::to_value(&config).unwrap()).await;
    }

    fn pr(&self, number: i64) -> PullRequest {
        let repo = self.server.state.get_repo("default", "demo").unwrap();
        self.server.state.get_pr_row(repo.id, number).unwrap()
    }

    /// `parent` by `a` and `child` by `b` on top of it, each approved by the other.
    async fn stack(&self, a: &Writer, b: &Writer) -> (i64, i64) {
        a.branch("parent", "parent.txt", "parent\n");
        let parent = self.open_pr(a, "parent").await;
        assert!(b.git(&["fetch", "-q", "origin"]) && b.git(&["checkout", "-q", "-b", "child", "origin/parent"]));
        b.commit("child.txt", "child\n");
        assert!(b.git(&["push", "-q", "origin", "child"]));
        let child = json!({ "title": "child", "head_branch": "child", "base_branch": "main", "depends_on_pr": parent });
        let child = self.ok("POST", "repos/default/demo/pulls", &b.token, child).await["number"].as_i64().unwrap();
        assert_eq!(self.approve(b, parent).await, StatusCode::OK);
        assert_eq!(self.approve(a, child).await, StatusCode::OK);
        (parent, child)
    }

    /// Builds what the queue asks for until it asks for nothing: `verdict` gets the PRs of a group and says compiler errors
    /// and failed tests. Returns the groups in the order of their builds.
    async fn build_all(&self, runner: &str, verdict: impl Fn(&[i64]) -> (Vec<&'static str>, Vec<&'static str>)) -> Vec<Vec<i64>> {
        let mut built = Vec::new();
        while !self.queue_pass("demo").await.active_batches.is_empty() {
            assert!(built.len() < 30, "no end: {built:?}");
            let claimed = self.claim("demo", runner).await;
            let prs: Vec<i64> = serde_json::from_value(claimed.job.meta["prs"].clone()).unwrap();
            let (errors, tests) = verdict(&prs);
            self.report("demo", runner, claimed, &errors, &tests).await;
            built.push(prs);
        }
        built
    }
}

/// The daemon ends, or git fails, after a parent landed and before its child moved onto the branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_whose_parent_landed_is_moved_by_a_later_pass() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let (parent, child) = h.stack(&a, &b).await;
    let lock = h.server.state.repo_path("default", "demo").join(format!("refs/pull/{child}/restacked.lock"));
    std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
    std::fs::write(&lock, "").unwrap();
    h.enqueue(&a, parent).await;
    h.build("demo", &runner, &[], &[]).await;
    assert_eq!(h.pr(parent).state, PrState::Merged);
    assert_eq!(h.pr(child).depends_on_pr, Some(parent), "the lock stood in the way");

    std::fs::remove_file(&lock).unwrap();
    h.enqueue(&b, child).await;
    h.build("demo", &runner, &[], &[]).await;
    assert_eq!(h.pr(child).state, PrState::Merged);
}

/// The daemon is killed after a child moved onto the branch and before its approvals were carried to the new head: they are still
/// those of the old one, and nobody would give them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approvals_a_crash_left_at_the_old_head_are_carried_over_at_the_start() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let (parent, child) = h.stack(&a, &b).await;
    h.enqueue(&a, parent).await;
    h.build("demo", &runner, &[], &[]).await;
    let moved = h.pr(child);
    assert_ne!(moved.restacked_oid.unwrap(), moved.head_oid);
    let of_child = format!("pr_id = (SELECT id FROM pull_requests WHERE number = {child})");
    assert_eq!(h.sql(&format!("UPDATE pr_approvals SET state = 'active', verified_head_oid = orig_head_oid WHERE {of_child}")), 1);
    assert!(!h.approved(&a, child).await);

    h.start_again().await;
    assert!(h.approved(&a, child).await);
    // What nobody approved is not carried: the content of the old head was another one.
    assert_eq!(h.sql(&format!("UPDATE pr_approvals SET state = 'active', verified_head_oid = orig_base_oid, orig_head_oid = orig_base_oid WHERE {of_child}")), 1);
    h.start_again().await;
    assert!(!h.approved(&a, child).await);
}

/// Two people and a stack: the parent's commits are not the child's, before and after the parent landed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_by_the_parents_author_outlives_the_landing() {
    let h = TestHarness::start().await;
    let [a, b, c] = h.demo(one_approval(), ["a", "b", "c"]).await;
    let runner = h.runner().await;
    let (parent, child) = h.stack(&a, &b).await;
    h.enqueue(&a, parent).await;
    h.build("demo", &runner, &[], &[]).await;
    assert_eq!(h.pr(parent).state, PrState::Merged);
    assert!(h.pr(child).restacked_oid.is_some());
    assert!(h.approved(&a, child).await);
    assert_eq!(h.approve(&a, child).await, StatusCode::OK);

    // The commit the server made of `b`'s work is `b`'s work.
    assert!(c.git(&["fetch", "-q", "origin", &format!("refs/pull/{child}/restacked")]) && c.git(&["checkout", "-q", "-b", "above", "FETCH_HEAD"]));
    c.commit("above.txt", "above\n");
    assert!(c.git(&["push", "-q", "origin", "above"]));
    let above = h.open_pr(&c, "above").await;
    assert_eq!(h.approve(&b, above).await, StatusCode::FORBIDDEN);
    assert_eq!(h.approve(&a, above).await, StatusCode::OK);

    // With a new head the child is no longer what the server made of it: every commit counts again.
    b.commit("child.txt", "changed\n");
    assert!(b.git(&["push", "-q", "origin", "child"]));
    h.ok("GET", &format!("repos/default/demo/pulls/{child}"), &b.token, json!(null)).await;
    h.server.state.reconcile_repo_prs(&h.server.state.get_repo("default", "demo").unwrap(), None).await.unwrap();
    assert!(!h.approved(&a, child).await);
    assert_eq!(h.approve(&a, child).await, StatusCode::FORBIDDEN);
    assert_eq!(h.approve(&c, child).await, StatusCode::OK);
}

/// A child built on top of its parent's group keeps its green build when the parent lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_in_the_second_group_is_built_once() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    h.configure(|c| (c.queue.max_batch_size, c.queue.max_speculative_batches) = (1, 2)).await;
    let (parent, child) = h.stack(&a, &b).await;
    h.enqueue(&a, parent).await;
    h.enqueue(&b, child).await;
    assert_eq!(h.build_all(&runner, |_| (vec![], vec![])).await, [[parent], [child]]);
    assert_eq!(h.pr(child).state, PrState::Merged);
}

/// Git cannot move the branch: the pass ends instead of trying for ever, and a later one lands the group.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_branch_that_cannot_be_moved_does_not_hold_the_server() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let pr = h.ready_pr(&a, &b, "one").await;
    let build = h.claim("demo", &runner).await;
    let lock = h.server.state.repo_path("default", "demo").join("refs/heads/main.lock");
    std::fs::write(&lock, "").unwrap();
    tokio::time::timeout(Duration::from_secs(20), h.report("demo", &runner, build, &[], &[])).await.expect("the pass ends");
    assert_eq!(h.pr(pr).state, PrState::Open);

    std::fs::remove_file(&lock).unwrap();
    h.queue_pass("demo").await;
    assert_eq!(h.pr(pr).state, PrState::Merged);
}

/// The branch moved and the record of it is missing, the daemon lives: the next pass completes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_landing_without_its_record_is_completed_by_the_next_pass() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let pr = h.ready_pr(&a, &b, "one").await;
    let job = h.claim("demo", &runner).await.job;
    let prs = json!([{ "number": pr, "expected_head_oid": h.pr(pr).head_oid, "commit_oid": job.head_oid }]);
    h.sql(&format!(
        "INSERT INTO ref_ops (repo_id, branch, expected_old_oid, target_oid, domain_payload_json, state, created_at)
         SELECT repo_id, 'main', base_oid, head_oid, json_object('batch_id', id, 'merged_prs', json('{prs}')), 'pending', 0 FROM queue_batches"
    ));
    let bare = h.server.state.repo_path("default", "demo");
    assert!(git_in(&bare, &["update-ref", "refs/heads/main", &job.head_oid], None).status.success());
    h.queue_pass("demo").await;
    assert_eq!(h.pr(pr).state, PrState::Merged);
    assert_eq!(rev(&bare, "refs/heads/main"), job.head_oid);
}

/// `culprit` removes what a file of `innocent` uses: the compiler names the file of the innocent one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pr_that_a_compiler_error_names_is_built_alone_before_it_is_judged() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    h.configure(|c| c.queue.paused = true).await;
    let culprit = h.ready_pr(&a, &b, "culprit").await;
    let innocent = h.ready_pr(&a, &b, "innocent").await;
    let other = h.ready_pr(&a, &b, "other").await;
    h.configure(|c| c.queue.paused = false).await;
    let error = |prs: &[i64]| if prs.contains(&culprit) { (vec!["innocent.txt:1: no such function"], vec![]) } else { (vec![], vec![]) };
    let built = h.build_all(&runner, error).await;
    assert_eq!(built[0], [culprit, innocent, other]);
    assert_eq!((h.pr(innocent).state, h.pr(other).state, h.pr(culprit).state), (PrState::Merged, PrState::Merged, PrState::Open), "{built:?}");
}

/// After the first half of a red group has landed, the other half is the content that was red: it is not built a second time.
/// A PR put in the queue anew starts from the beginning, and a single one is always built before it leaves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_was_red_already_is_halved_without_a_build() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    h.configure(|c| (c.queue.paused, c.queue.max_speculative_batches) = (true, 1)).await;
    let mut prs = Vec::new();
    for name in ["one", "two", "three", "four"] {
        prs.push(h.ready_pr(&a, &b, name).await);
    }
    h.configure(|c| c.queue.paused = false).await;
    let [one, two, three, four] = prs[..] else { unreachable!() };
    let red = |prs: &[i64]| (vec![], if prs.contains(&four) { vec!["T#four"] } else { vec![] });
    let built = h.build_all(&runner, red).await;
    assert_eq!(built, [vec![one, two, three, four], vec![one, two], vec![three], vec![four]], "three and four are not built together again");
    assert_eq!((h.pr(three).state, h.pr(four).state), (PrState::Merged, PrState::Open));

    h.configure(|c| c.queue.paused = true).await;
    let five = h.ready_pr(&a, &b, "five").await;
    h.enqueue(&a, four).await;
    h.configure(|c| c.queue.paused = false).await;
    let built = h.build_all(&runner, red).await;
    assert_eq!(built[0], [five, four], "a fresh entry starts in a whole group");
    // The same two again, both red together before: that was in another stay in the queue, so they are built.
    h.configure(|c| c.queue.paused = true).await;
    h.enqueue(&a, four).await;
    h.configure(|c| c.queue.paused = false).await;
    assert_eq!(h.build_all(&runner, |_| (vec![], vec![])).await, [[four]]);
    assert_eq!(h.pr(four).state, PrState::Merged);
}

/// Its child asks for it: that does not bring it back into the group it was taken out of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pr_to_be_built_alone_is_not_drawn_in_again_by_its_child() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    h.configure(|c| c.queue.paused = true).await;
    let first = h.ready_pr(&a, &b, "first").await;
    let (broken, child) = h.stack(&a, &b).await;
    h.enqueue(&a, broken).await;
    h.enqueue(&b, child).await;
    h.configure(|c| c.queue.paused = false).await;
    let error = |prs: &[i64]| if prs.contains(&broken) { (vec!["parent.txt:1: no such function"], vec![]) } else { (vec![], vec![]) };
    let built = h.build_all(&runner, error).await;
    assert_eq!((h.pr(first).state, h.pr(broken).state, h.pr(child).state), (PrState::Merged, PrState::Open, PrState::Open), "{built:?}");
}

/// The child stands before its parent in the row: it says what it waits for, and goes on in the pass that sees the approval.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_says_that_it_waits_for_the_approval_of_its_parent() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let (parent, child) = h.stack(&a, &b).await;
    assert!(a.git(&["fetch", "-q", "origin"]) && a.git(&["checkout", "-q", "-b", "above", "origin/child"]));
    a.commit("above.txt", "above\n");
    assert!(a.git(&["push", "-q", "origin", "above"]));
    let above = json!({ "title": "above", "head_branch": "above", "base_branch": "main", "depends_on_pr": child });
    let above = h.ok("POST", "repos/default/demo/pulls", &a.token, above).await["number"].as_i64().unwrap();
    assert_eq!(h.approve(&b, above).await, StatusCode::OK);
    assert_eq!(h.sql(&format!("DELETE FROM pr_approvals WHERE pr_id = (SELECT id FROM pull_requests WHERE number = {parent})")), 1);

    h.enqueue(&a, above).await;
    h.enqueue(&b, child).await;
    h.enqueue(&a, parent).await;
    let status = h.queue_pass("demo").await;
    let reason = |pr: i64| status.entries.iter().find(|e| e.pr_number == pr).unwrap().waiting_reason.clone().unwrap_or_default();
    let waits = format!("waits for approval of #{parent}");
    assert_eq!([reason(parent), reason(child), reason(above)], ["approval_required", &waits, &waits]);

    assert_eq!(h.approve(&b, parent).await, StatusCode::OK);
    assert_eq!(h.build_all(&runner, |_| (vec![], vec![])).await, [[parent, child, above]]);
}

/// What cannot be put together because of one PR is that PR's matter.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_pr_that_git_cannot_take_does_not_stop_the_others() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    h.configure(|c| c.queue.paused = true).await;
    let bad = h.ready_pr(&a, &b, "bad").await;
    let good = h.ready_pr(&a, &b, "good").await;
    let title = json!({ "title": "a\u{0}b" });
    assert_eq!(h.call("PATCH", &format!("repos/default/demo/pulls/{bad}"), &a.token, title).await.0, StatusCode::BAD_REQUEST);
    h.sql(&format!("UPDATE pull_requests SET title = 'a' || char(0) || 'b' WHERE number = {bad}"));
    h.configure(|c| c.queue.paused = false).await;
    assert_eq!(h.build_all(&runner, |_| (vec![], vec![])).await, [[good]]);
    assert_eq!(h.pr(good).state, PrState::Merged);
    let waiting = h.queue_pass("demo").await.entries.remove(0);
    let why = waiting.waiting_reason.unwrap_or_default();
    assert!(waiting.pr_number == bad && why.starts_with("error: ") && why.len() > 12, "{why}");

    h.sql(&format!("UPDATE pull_requests SET title = 'fine' WHERE number = {bad}"));
    assert_eq!(h.build_all(&runner, |_| (vec![], vec![])).await, [[bad]]);
}

/// What was answered outlives a power cut only if it was forced to the disk: the database, the objects and the refs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn database_objects_and_refs_are_forced_to_the_disk() {
    let h = TestHarness::start().await;
    h.demo(one_approval(), ["a"]).await;
    for (pragma, wanted) in [("synchronous", 2), ("fullfsync", 1)] {
        let is: i64 = h.server.state.db.with_conn(|c| Ok(c.query_row(&format!("PRAGMA {pragma}"), [], |r| r.get(0))?)).unwrap();
        assert_eq!(is, wanted, "{pragma}");
    }

    let bare = h.server.state.repo_path("default", "demo");
    let trace = bare.join("trace");
    let main = rev(&bare, "refs/heads/main");
    for args in [vec!["update-ref", "refs/heads/forced", &main], vec!["commit-tree", "-m", "forced", &format!("{main}^{{tree}}")]] {
        let _ = std::fs::remove_file(&trace);
        let done = Command::new("git").current_dir(&bare).args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"]).args(&args)
            .env("GIT_TRACE2_EVENT", &trace).output().unwrap();
        assert!(done.status.success(), "{}", String::from_utf8_lossy(&done.stderr));
        let trace = std::fs::read_to_string(&trace).unwrap();
        assert!(trace.contains("hardware-flush"), "{args:?}: {trace}");
    }
}

/// Killed after a new head was written down and before its group ended: what was built is not what the PR is now.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_of_an_older_head_does_not_land() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let bare = h.server.state.repo_path("default", "demo");
    let before = rev(&bare, "refs/heads/main");
    let pr = h.ready_pr(&a, &b, "work").await;
    let build = h.claim("demo", &runner).await;
    let changed = a.commit("work.txt", "something else\n");
    assert!(a.git(&["push", "-q", bare.to_str().unwrap(), "work"]));
    assert!(git_in(&bare, &["update-ref", &format!("refs/pull/{pr}/head"), &changed], None).status.success());
    h.sql(&format!("UPDATE pull_requests SET head_oid = '{changed}' WHERE number = {pr}"));
    assert_eq!(h.approve(&b, pr).await, StatusCode::OK);
    h.report("demo", &runner, build, &[], &[]).await;
    assert_eq!(rev(&bare, "refs/heads/main"), before);
    assert_eq!(h.pr(pr).state, PrState::Open);

    let built = h.build("demo", &runner, &[], &[]).await;
    assert_eq!(rev(&bare, "refs/heads/main"), built.head_oid);
    assert_eq!(rev(&bare, "main:work.txt"), rev(&bare, &format!("{changed}:work.txt")));
}

/// `one_approval` with these settings of the queue, as an administrator writes them.
fn queue_settings(queue: serde_json::Value) -> RepoConfig {
    let mut config = serde_json::to_value(one_approval()).unwrap();
    for (key, value) in queue.as_object().unwrap() {
        config["queue"][key] = value.clone();
    }
    serde_json::from_value(config).unwrap()
}

fn quick_and_full() -> serde_json::Value {
    json!([{ "name": "quick", "profile": "compile" }, { "name": "full", "profile": "all-tests" }])
}

impl TestHarness {
    /// The payloads of the events of one type, oldest first.
    async fn events(&self, event_type: &str) -> Vec<serde_json::Value> {
        let all = self.ok("GET", "events?since=0&repo=default/demo&limit=1000", &self.admin_token, json!(null)).await;
        all.as_array().unwrap().iter().filter(|e| e["event_type"] == event_type).map(|e| e["payload"].clone()).collect()
    }

    /// A test that may fail anywhere; says how often it has excused a build.
    async fn known_flaky(&self, name: &str) {
        self.ok("POST", "repos/default/demo/flaky-tests", &self.admin_token, json!({ "test_name": name, "expires_in_secs": 3600 })).await;
    }

    async fn excused(&self) -> i64 {
        self.ok("GET", "repos/default/demo/flaky-tests", &self.admin_token, json!(null)).await[0]["hit_count"].as_i64().unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_last_stage_moves_main() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(queue_settings(json!({ "stages": quick_and_full() })), ["a", "b"]).await;
    let runner = h.runner().await;
    let bare = h.server.state.repo_path("default", "demo");
    let before = rev(&bare, "refs/heads/main");
    let first = h.ready_pr(&a, &b, "first").await;

    let claimed = h.claim("demo", &runner).await;
    let lease = claimed.lease_token.clone();
    let quick = h.report("demo", &runner, claimed, &[], &[]).await;
    assert_eq!(quick.profile, "compile");
    assert_eq!(rev(&bare, "refs/heads/main"), before);
    assert_eq!(h.pr(first).state, PrState::Open);

    // The first stage is over: its runner has nothing more to say, neither of its own build nor of the next one.
    let claimed = h.claim("demo", &runner).await;
    let full = claimed.job.clone();
    assert_eq!((full.profile.as_str(), &full.head_oid), ("all-tests", &quick.head_oid));
    for job in [quick.id, full.id] {
        let verdict = json!({ "worker_id": "w1", "lease_token": lease, "outcome": "completed", "variant_results": [{ "index": 0,
            "commit_oid": full.head_oid, "tree_oid": h.tree_of(&full), "compiler_errors": [], "test_runner_completed": true, "failed_tests": [] }] });
        let (status, _) = h.call("POST", &format!("jobs/{job}/report"), &runner, verdict).await;
        assert!(status.is_client_error(), "{status}");
    }
    h.queue_pass("demo").await;
    assert_eq!(rev(&bare, "refs/heads/main"), before);

    // Red in the last stage is red.
    h.report("demo", &runner, claimed, &[], &["broken"]).await;
    assert_eq!((h.queue_pass("demo").await.entries.len(), rev(&bare, "refs/heads/main")), (0, before));

    let second = h.ready_pr(&a, &b, "second").await;
    assert_eq!(h.build("demo", &runner, &[], &[]).await.profile, "compile");
    let last = h.build("demo", &runner, &[], &[]).await;
    assert_eq!((last.profile.as_str(), h.pr(second).state), ("all-tests", PrState::Merged));
    assert_eq!(rev(&bare, "refs/heads/main"), last.head_oid);
    let advanced = h.events("queue.stage_advanced").await;
    assert_eq!(advanced.iter().map(|e| (e["stage"].as_str(), e["job_id"].as_i64())).collect::<Vec<_>>(), [(Some("full"), Some(full.id)), (Some("full"), Some(last.id))]);
}

/// The stages that count are those of the moment main moves.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stage_added_while_the_last_one_builds_is_built_too() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let pr = h.ready_pr(&a, &b, "one").await;
    let claimed = h.claim("demo", &runner).await;
    h.configure(|c| *c = queue_settings(json!({ "stages": quick_and_full() }))).await;
    h.report("demo", &runner, claimed, &[], &[]).await;
    assert_eq!(h.pr(pr).state, PrState::Open);
    for (profile, state) in [("compile", PrState::Open), ("all-tests", PrState::Merged)] {
        assert_eq!(h.build("demo", &runner, &[], &[]).await.profile, profile);
        assert_eq!(h.pr(pr).state, state);
    }
}

/// The group behind goes on to its next stage beside the first one, and still lands after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_second_group_goes_through_its_stages_meanwhile() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(queue_settings(json!({ "stages": quick_and_full(), "max_batch_size": 1 })), ["a", "b"]).await;
    let runner = h.runner().await;
    let one = h.ready_pr(&a, &b, "one").await;
    let two = h.ready_pr(&a, &b, "two").await;
    for _ in [one, two] {
        assert_eq!(h.build("demo", &runner, &[], &[]).await.profile, "compile");
    }
    let of_one = h.claim("demo", &runner).await;
    let of_two = h.claim("demo", &runner).await;
    assert_eq!((of_one.job.profile.as_str(), of_two.job.profile.as_str()), ("all-tests", "all-tests"));
    h.report("demo", &runner, of_two, &[], &[]).await;
    assert_eq!((h.pr(one).state, h.pr(two).state), (PrState::Open, PrState::Open));
    h.report("demo", &runner, of_one, &[], &[]).await;
    assert_eq!((h.pr(one).state, h.pr(two).state), (PrState::Merged, PrState::Merged));
}

/// The place beside the first group is not lost while that one is built.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_red_second_group_makes_room_at_once_but_puts_nobody_out() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(queue_settings(json!({ "max_batch_size": 2 })), ["a", "b"]).await;
    let runner = h.runner().await;
    h.configure(|c| c.queue.paused = true).await;
    let mut pr = Vec::new();
    for name in ["one", "two", "three", "four"] {
        pr.push(h.ready_pr(&a, &b, name).await);
    }
    h.configure(|c| c.queue.paused = false).await;
    h.queue_pass("demo").await;
    let prs = |claimed: &ClaimedJob| serde_json::from_value::<Vec<i64>>(claimed.job.meta["prs"].clone()).unwrap();
    let first = h.claim("demo", &runner).await;
    let second = h.claim("demo", &runner).await;
    assert_eq!((prs(&first), prs(&second)), (pr[..2].to_vec(), pr[2..].to_vec()));

    h.report("demo", &runner, second, &[], &["broken"]).await;
    let half = h.claim("demo", &runner).await;
    assert_eq!((prs(&half), h.queue_pass("demo").await.active_batches.len()), (vec![pr[2]], 2));

    // Alone and red on top of the first group: that one may be at fault, so nobody is put out and nothing is built again.
    let red = h.report("demo", &runner, half, &[], &["broken"]).await;
    let status = h.queue_pass("demo").await;
    assert_eq!((status.active_batches.len(), status.entries.len()), (2, 4));

    // The first one lands, and only now the red build counts.
    h.report("demo", &runner, first, &[], &[]).await;
    assert_eq!(h.queue_pass("demo").await.entries.iter().map(|e| e.pr_number).collect::<Vec<_>>(), [pr[3]]);
    let out = h.ok("GET", &format!("repos/default/demo/pulls/{}/queue-entry", pr[2]), &a.token, json!({})).await;
    assert_eq!((&out["eviction_reason"], &out["eviction_details"]["job_id"]), (&json!("check_failed"), &json!(red.id)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_admin_pauses_the_queue_and_every_other_setting_stays() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(queue_settings(json!({ "max_batch_size": 1 })), ["a", "b"]).await;
    let runner = h.runner().await;
    let before = h.server.state.get_repo("default", "demo").unwrap().config;
    let one = h.ready_pr(&a, &b, "one").await;
    let under_test = h.claim("demo", &runner).await;
    let (status, _) = h.call("POST", "repos/default/demo/queue/pause", &a.token, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    for _ in 0..2 {
        assert_eq!(h.ok("POST", "repos/default/demo/queue/pause", &h.admin_token, json!({})).await["paused"], true);
    }
    assert_eq!(h.events("queue.paused").await.len(), 1);

    let two = h.ready_pr(&a, &b, "two").await;
    let held = async |n: i64| h.ok("GET", &format!("repos/default/demo/pulls/{n}/queue-entry"), &a.token, json!({})).await["held"].clone();
    assert_eq!((held(one).await, held(two).await), (json!(null), json!("paused")));
    h.report("demo", &runner, under_test, &[], &[]).await;
    assert_eq!((h.pr(one).state, h.queue_pass("demo").await.active_batches.len()), (PrState::Merged, 0));

    assert_eq!(h.ok("POST", "repos/default/demo/queue/resume", &h.admin_token, json!({})).await["paused"], false);
    let after = h.server.state.get_repo("default", "demo").unwrap().config;
    assert_eq!(serde_json::to_value(after).unwrap(), serde_json::to_value(before).unwrap());
    h.build("demo", &runner, &[], &[]).await;
    assert_eq!((h.pr(two).state, held(two).await), (PrState::Merged, json!(null)));
    h.configure(|c| c.queue.enabled = false).await;
    let three = h.ready_pr(&a, &b, "three").await;
    assert_eq!(held(three).await, json!("disabled"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn retries_of_flaky_tests_end_at_the_number() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(queue_settings(json!({ "max_flaky_retries": 2 })), ["a", "b"]).await;
    let runner = h.runner().await;
    h.known_flaky("sometimes").await;
    let red = h.ready_pr(&a, &b, "red").await;
    let mut jobs = Vec::new();
    for _ in 0..3 {
        assert_eq!(h.queue_pass("demo").await.entries.len(), 1);
        jobs.push(h.build("demo", &runner, &[], &["sometimes"]).await);
    }
    assert!(jobs[0].id < jobs[1].id && jobs[1].id < jobs[2].id && jobs.iter().all(|j| j.head_oid == jobs[0].head_oid));
    assert_eq!((h.queue_pass("demo").await.entries.len(), h.pr(red).state, h.excused().await), (0, PrState::Open, 2));
    let retries = h.events("queue.flaky_retry").await;
    assert_eq!(retries.iter().map(|e| (e["retry"].as_i64(), e["job_id"].as_i64())).collect::<Vec<_>>(), [(Some(1), Some(jobs[1].id)), (Some(2), Some(jobs[2].id))]);

    // None at all: the first red is the verdict.
    h.configure(|c| *c = queue_settings(json!({ "max_flaky_retries": 0 }))).await;
    h.ready_pr(&a, &b, "again").await;
    h.build("demo", &runner, &[], &["sometimes"]).await;
    assert_eq!((h.queue_pass("demo").await.entries.len(), h.excused().await), (0, 2));

    // Each stage has the number for itself, and the retry stays in its stage.
    h.configure(|c| *c = queue_settings(json!({ "stages": quick_and_full(), "max_flaky_retries": 1 }))).await;
    let staged = h.ready_pr(&a, &b, "staged").await;
    let mut profiles = Vec::new();
    for red in [true, false, true, false] {
        assert_eq!(h.pr(staged).state, PrState::Open);
        profiles.push(h.build("demo", &runner, &[], if red { &["sometimes"] } else { &[] }).await.profile);
    }
    assert_eq!((profiles.join(" ").as_str(), h.pr(staged).state), ("compile compile all-tests all-tests", PrState::Merged));
}

/// The first stage, the ones after it, a second try of one, and those of the group behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_stage_of_the_queue_needs_the_kind_queue_stage() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(queue_settings(json!({ "stages": quick_and_full(), "max_batch_size": 1 })), ["a", "b"]).await;
    let runner = h.runner().await;
    let usual = h.ok("POST", "principals/runner/tokens", &h.admin_token, json!({ "name": "usual", "scopes": ["ci:worker"] })).await;
    let usual = usual["token"].as_str().unwrap();
    h.known_flaky("sometimes").await;
    let prs = [h.ready_pr(&a, &b, "one").await, h.ready_pr(&a, &b, "two").await];

    let mut built = Vec::new();
    while prs.iter().any(|pr| h.pr(*pr).state != PrState::Merged) {
        h.queue_pass("demo").await;
        for asked in [json!({ "worker_id": "w2" }), json!({ "worker_id": "w2", "kinds": ["queue_stage"] }), json!({ "worker_id": "w2", "profiles": ["compile", "all-tests"] })] {
            assert_eq!(h.call("POST", "jobs/claim", usual, asked).await.0, StatusCode::NO_CONTENT);
        }
        let red: &[&str] = if built.is_empty() { &["sometimes"] } else { &[] };
        built.push(h.build("demo", &runner, &[], red).await.profile);
    }
    built.sort();
    assert_eq!(built, ["all-tests", "all-tests", "compile", "compile", "compile"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queue_without_a_stage_is_refused() {
    let h = TestHarness::start().await;
    h.demo(one_approval(), ["a"]).await;
    let nameless = json!([{ "name": "", "profile": "compile" }]);
    for wrong in [json!({ "stages": [] }), json!({ "stages": nameless }), json!({ "max_flaky_retries": 11 })] {
        let mut config = serde_json::to_value(one_approval()).unwrap();
        config["queue"] = wrong;
        let (status, _) = h.call("PATCH", "repos/default/demo/config", &h.admin_token, config).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

/// A parent PR on `a` and its child on `b`, both known to the server; `main` moved since, the parent merged it and
/// resolved the conflict, and the child took that over. Nothing of the last part is pushed yet.
struct Stack {
    h: TestHarness,
    repo: Repo,
    reviewer: String,
    work: TempDir,
    a1: String,
    a2: String,
}

impl Stack {
    async fn start() -> Self {
        let h = TestHarness::start().await;
        let author = h.create_principal_with_token("author", PrincipalKind::Agent, vec![TokenScope::RepoWrite]).await;
        let reviewer = h.create_principal_with_token("reviewer", PrincipalKind::User, vec![TokenScope::RepoWrite]).await;
        // Without a rule no PR is ever approved in full, and no approval could rest on a parent's.
        let repo = h.create_repo("stack", Some(one_approval())).await;
        h.add_member("stack", "author", RepoRole::Write).await;
        h.add_member("stack", "reviewer", RepoRole::Write).await;
        let work = TempDir::new().unwrap();
        let mut s = Self { h, repo, reviewer, work, a1: String::new(), a2: String::new() };
        s.git(&["init", "-q", "-b", "main"]);
        s.commit("f", "one\ntwo\nthree\n");
        s.git(&["checkout", "-q", "-b", "a"]);
        s.a1 = s.commit("f", "a\ntwo\nthree\n");
        s.git(&["checkout", "-q", "-b", "b"]);
        s.commit("g", "child\n");
        s.push(&["main", "a", "b"]).await;
        for (branch, parent) in [("a", None), ("b", Some(1))] {
            let pr = json!({ "title": branch, "head_branch": branch, "base_branch": "main", "depends_on_pr": parent });
            s.h.ok("POST", "repos/default/stack/pulls", &author, pr).await;
        }
        s.git(&["checkout", "-q", "main"]);
        s.commit("f", "main\ntwo\nthree\n");
        s.push(&["main"]).await;
        s.git(&["checkout", "-q", "a"]);
        assert!(!git_in(s.work.path(), &["merge", "-q", "main"], None).status.success());
        s.a2 = s.commit("f", "both\ntwo\nthree\n");
        s.git(&["checkout", "-q", "b"]);
        s.git(&["merge", "-q", "--no-edit", "a"]);
        s
    }

    fn git(&self, args: &[&str]) -> String {
        let out = git_in(self.work.path(), args, None);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    fn commit(&self, file: &str, content: &str) -> String {
        std::fs::write(self.work.path().join(file), content).unwrap();
        self.git(&["add", file]);
        self.git(&["commit", "-q", "-m", file]);
        self.git(&["rev-parse", "HEAD"])
    }

    /// One push of all these branches, and the pass that follows it.
    async fn push(&self, branches: &[&str]) {
        let bare = self.h.server.state.repo_path("default", "stack");
        self.git(&[&["push", "-q", "--force", bare.to_str().unwrap()], branches].concat());
        self.h.server.state.reconcile_repo_prs(&self.repo, None).await.unwrap();
    }

    async fn child_base(&self) -> String {
        let pr = self.h.ok("GET", "repos/default/stack/pulls/2", &self.reviewer, json!({})).await;
        pr["parent_base_oid"].as_str().unwrap().to_string()
    }

    async fn approve_child(&self) {
        self.h.ok("POST", "repos/default/stack/pulls/2/approve", &self.reviewer, json!({})).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_pushed_before_its_parent_gets_the_new_base_with_the_parents_push() {
    let s = Stack::start().await;
    s.push(&["b"]).await;
    assert_eq!(s.child_base().await, s.a1);
    s.push(&["a"]).await;
    assert_eq!(s.child_base().await, s.a2);
    s.approve_child().await;

    // Back is another matter: what the parent drops is not silently the parent's no more.
    s.push(&[&format!("{}:a", s.a1)]).await;
    assert_eq!(s.child_base().await, s.a2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_and_its_parent_pushed_together_can_be_approved() {
    let s = Stack::start().await;
    s.push(&["a", "b"]).await;
    assert_eq!(s.child_base().await, s.a2);
    s.approve_child().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approval_brings_an_old_stack_base_up_to_date() {
    let s = Stack::start().await;
    s.push(&["a", "b"]).await;
    // As an older server left it.
    let db = rusqlite::Connection::open(s.h._tmp.path().join("data/servegit.db")).unwrap();
    assert_eq!(db.execute("UPDATE pull_requests SET parent_base_oid = ?1 WHERE number = 2", [&s.a1]).unwrap(), 1);
    s.approve_child().await;
    assert_eq!(s.child_base().await, s.a2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_commit_that_never_was_a_head_counts_as_the_parents() {
    let s = Stack::start().await;
    s.push(&["a", "b"]).await;
    s.git(&["checkout", "-q", "a"]);
    let middle = s.commit("h", "middle\n");
    s.commit("i", "last\n");
    s.git(&["checkout", "-q", "b"]);
    s.git(&["merge", "-q", "--no-edit", &middle]);
    s.push(&["b"]).await;
    s.push(&["a"]).await;
    assert_eq!(s.child_base().await, middle);
}

impl Stack {
    async fn approval_of_child(&self) -> (String, Option<String>) {
        let got = self.h.ok("GET", "repos/default/stack/pulls/2/approvals", &self.reviewer, json!({})).await;
        let last = got["approvals"].as_array().unwrap().last().unwrap().clone();
        (last["state"].as_str().unwrap().to_string(), last["cancel_reason"].as_str().map(str::to_string))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_child_moves_to_another_parent_and_off_it() {
    let s = Stack::start().await;
    s.push(&["a", "b"]).await;
    s.approve_child().await;
    let author = s.h.create_principal_with_token("maintainer", PrincipalKind::User, vec![TokenScope::RepoWrite]).await;
    s.h.add_member("stack", "maintainer", RepoRole::Admin).await;
    let on = |pr: i64, to: serde_json::Value| {
        let (h, token) = (&s.h, author.clone());
        async move { h.call("PATCH", &format!("repos/default/stack/pulls/{pr}"), &token, json!({ "depends_on_pr": to })).await }
    };

    // The parent is closed and opened anew under another number: the child's own change is what it was.
    s.h.ok("PATCH", "repos/default/stack/pulls/1", &author, json!({ "state": "closed" })).await;
    let again = json!({ "title": "a", "head_branch": "a", "base_branch": "main" });
    s.h.ok("POST", "repos/default/stack/pulls", &author, again).await;
    let (status, body) = on(2, json!(1)).await;
    assert_eq!(status, StatusCode::OK, "{body}"); // what it stands on already, closed or not: nothing to do
    let (status, body) = on(2, json!(3)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((body["depends_on_pr"].as_i64(), body["parent_base_oid"].as_str()), (Some(3), Some(s.a2.as_str())));
    assert_eq!(s.approval_of_child().await.0, "carried_over");

    assert_eq!(on(2, json!(2)).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(on(3, json!(2)).await.0, StatusCode::BAD_REQUEST); // a circle
    assert_eq!(on(2, json!(1)).await.0, StatusCode::CONFLICT); // closed

    // Off its parent it has the parent's change as its own, which nobody approved as the child's.
    let (status, body) = on(2, json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!((body["depends_on_pr"].as_i64(), body["parent_base_oid"].as_str()), (None, None));
    assert_eq!(s.approval_of_child().await.0, "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_approval_goes_when_the_own_change_becomes_smaller() {
    let s = Stack::start().await;
    s.push(&["a", "b"]).await;
    let author = s.h.create_principal_with_token("maintainer", PrincipalKind::User, vec![TokenScope::RepoWrite]).await;
    s.h.add_member("stack", "maintainer", RepoRole::Admin).await;
    let on = |to: serde_json::Value| s.h.ok("PATCH", "repos/default/stack/pulls/2", &author, json!({ "depends_on_pr": to }));
    on(json!(null)).await;
    // Approved with the parent's change in it; the parent's head is approved, so its commit may be a base.
    s.h.ok("POST", "repos/default/stack/pulls/1/approve", &s.reviewer, json!({})).await;
    s.approve_child().await;
    on(json!(1)).await;
    let (state, why) = s.approval_of_child().await;
    assert_eq!(state, "cancelled");
    assert_eq!(why.as_deref(), Some("the pull request's own change is another one on its new base"));
}

// --- An approval is kept or ended per rule: files which may be edited by hand ---

const DESIGN: &str = "runtime/agreement/DESIGN.md";
const CORE: &str = "runtime/agreement/core.rs";

/// `reader` reads every file; `cto` reads the product paths, and an edit of a design page by hand does not end that.
fn two_rules(allowed: &[&str]) -> RepoConfig {
    let rule = |glob: &str, who: &str, allowed: &[&str]| PathApprovalRule {
        path_glob: glob.into(),
        required_count: 1,
        required_approvers: vec![who.into()],
        hand_edits_allowed: allowed.iter().map(|g| g.to_string()).collect(),
    };
    RepoConfig { approval_rules: vec![rule("**", "reader", &[]), rule("runtime/agreement/**", "cto", allowed)], ..RepoConfig::default() }
}

struct Reviewed {
    h: TestHarness,
    a: Writer,
    reader: Writer,
    cto: Writer,
    pr: i64,
}

impl Writer {
    fn write(&self, file: &str, content: &str) {
        let path = self.dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    /// Everything as it lies there, and what was put into the index, is committed and pushed.
    fn push_all(&self, branch: &str) {
        assert!(self.git(&["add", "-A"]) && self.git(&["commit", "-q", "--allow-empty", "-m", "edit"]));
        assert!(self.git(&["push", "-q", "origin", branch]));
    }

    fn edit(&self, branch: &str, file: &str, content: &str) {
        self.write(file, content);
        self.push_all(branch);
    }
}

impl Reviewed {
    /// A PR of `a` with a file and a design page under the product path, approved by both.
    async fn new(allowed: &[&str]) -> Self {
        Self::with(two_rules(allowed)).await
    }

    async fn with(config: RepoConfig) -> Self {
        let h = TestHarness::start().await;
        let [a, reader, cto] = h.demo(config, ["a", "reader", "cto"]).await;
        assert!(a.git(&["checkout", "-q", "-b", "work", "origin/main"]));
        a.write(CORE, "fn agree() {}\n// one\n// two\n// three\n");
        a.write(DESIGN, "# Agreement\n");
        a.push_all("work");
        let pr = h.open_pr(&a, "work").await;
        assert_eq!(h.approve(&reader, pr).await, StatusCode::OK);
        assert_eq!(h.approve(&cto, pr).await, StatusCode::OK);
        assert!(h.approved(&a, pr).await);
        Self { h, a, reader, cto, pr }
    }

    async fn status(&self) -> ApprovalStatus {
        self.h.status(&self.a, self.pr).await
    }

    async fn of(&self, who: &str) -> PrApproval {
        self.status().await.approvals.into_iter().find(|a| a.approver == who).unwrap()
    }

    /// The cto's approval is kept for the product path only, and the reader's has ended.
    async fn assert_kept_for_cto(&self, paths: &[&str]) {
        let status = self.status().await;
        assert!(!status.satisfied);
        assert_eq!(status.valid_approvers, vec!["cto"], "{status:?}");
        let missing: Vec<&str> = status.missing_rules.iter().map(|m| m.path_glob.as_str()).collect();
        assert_eq!(missing, vec!["**"], "{status:?}");
        let cto = self.of("cto").await;
        assert_eq!(cto.state, ApprovalState::CarriedOver);
        assert_eq!(cto.hand_edited_paths, paths);
        assert_eq!(cto.not_counting_for, vec!["**"]);
        assert_eq!(cto.verified_head_oid, self.h.pr(self.pr).head_oid);
        assert_eq!(self.of("reader").await.state, ApprovalState::Cancelled);
    }

    async fn assert_both_ended(&self) {
        let status = self.status().await;
        assert!(!status.satisfied);
        assert!(status.valid_approvers.is_empty(), "{status:?}");
        assert_eq!(self.of("cto").await.state, ApprovalState::Cancelled, "{status:?}");
        assert_eq!(self.of("reader").await.state, ApprovalState::Cancelled);
    }
}

impl TestHarness {
    async fn status(&self, by: &Writer, pr: i64) -> ApprovalStatus {
        serde_json::from_value(self.ok("GET", &format!("repos/default/demo/pulls/{pr}/approvals"), &by.token, json!(null)).await).unwrap()
    }

    async fn resolution(&self, by: &Writer, pr: i64) -> String {
        let res = self.ok("GET", &format!("repos/default/demo/pulls/{pr}/resolution-diff"), &by.token, json!(null)).await;
        res["diff"].as_str().unwrap().to_string()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_of_a_design_page_ends_the_readers_approval_and_keeps_the_ctos() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    r.a.edit("work", DESIGN, "# Agreement, said better\n");
    r.assert_kept_for_cto(&[DESIGN]).await;
    assert!(r.h.resolution(&r.reader, r.pr).await.contains("said better"));
    let carried = r.h.events("approval.carried_over").await;
    assert_eq!(carried.len(), 1);
    assert_eq!(carried[0]["not_counting_for"], json!(["**"]), "{carried:?}");
    assert_eq!(carried[0]["action_required_by"], "reviewer");
    assert_eq!(r.h.events("approval.cancelled").await.len(), 1);

    // An older server looks for an approval of this very head and finds none.
    assert_eq!(r.h.sql("UPDATE pr_approvals SET state = state WHERE verified_head_oid = (SELECT head_oid FROM pull_requests)"), 0);
    // A start does not take the kept approval for one that was left behind, and a PR closed and opened again keeps its diff.
    r.h.start_again().await;
    for state in ["closed", "open"] {
        r.h.ok("PATCH", &format!("repos/default/demo/pulls/{}", r.pr), &r.a.token, json!({ "state": state })).await;
    }
    r.assert_kept_for_cto(&[DESIGN]).await;
    assert_eq!(r.h.events("approval.carried_over").await.len(), 1);
    assert!(r.h.resolution(&r.reader, r.pr).await.contains("said better"));

    assert_eq!(r.h.approve(&r.reader, r.pr).await, StatusCode::OK);
    let status = r.status().await;
    assert!(status.satisfied, "{status:?}");
    assert_eq!(status.valid_approvers, vec!["cto", "reader"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_the_list_every_edit_ends_every_approval() {
    let r = Reviewed::new(&[]).await;
    r.a.edit("work", DESIGN, "# Agreement, said better\n");
    r.assert_both_ended().await;
}

/// What the edit is compared with is the approved patch, not the head the approval was carried to last.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn edited_files_add_up_from_the_approved_patch() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    let other = "runtime/agreement/log/DESIGN.md";
    r.a.edit("work", other, "# Log\n");
    r.a.edit("work", DESIGN, "# Agreement, said better\n");
    r.assert_kept_for_cto(&[DESIGN, other]).await;
    // Taken back: nothing is edited any more. The reader's approval has ended and stays so.
    std::fs::remove_file(r.a.dir.join(other)).unwrap();
    r.a.edit("work", DESIGN, "# Agreement\n");
    let cto = r.of("cto").await;
    assert!(cto.hand_edited_paths.is_empty() && cto.not_counting_for.is_empty(), "{cto:?}");
    assert_eq!(r.of("reader").await.state, ApprovalState::Cancelled);
    assert!(r.h.resolution(&r.reader, r.pr).await.is_empty());
    assert_eq!(r.h.approve(&r.reader, r.pr).await, StatusCode::OK);
    assert!(r.status().await.satisfied);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_file_outside_the_list_ends_the_approval() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    r.a.write(DESIGN, "# Agreement, said better\n");
    r.a.edit("work", CORE, "fn agree() { panic!() }\n");
    r.assert_both_ended().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_file_under_the_ctos_rule_ends_the_approval() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    r.a.edit("work", "runtime/agreement/new.rs", "fn unseen() {}\n");
    r.assert_both_ended().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deleted_file_counts_as_edited() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    std::fs::remove_file(r.a.dir.join(DESIGN)).unwrap();
    r.a.push_all("work");
    r.assert_kept_for_cto(&[DESIGN]).await;

    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    std::fs::remove_file(r.a.dir.join(CORE)).unwrap();
    r.a.push_all("work");
    r.assert_both_ended().await;
}

/// Both names of a moved file are edited ones: the old one is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_moved_to_an_allowed_name_ends_the_approval() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    assert!(r.a.git(&["mv", CORE, "runtime/DESIGN.md"]));
    r.a.push_all("work");
    r.assert_both_ended().await;
}

/// A glob speaks of a name and not of what lies under it: only the bytes of a plain file may be edited.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mode_a_link_or_a_submodule_ends_the_approval() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    assert!(r.a.git(&["update-index", "--chmod=+x", DESIGN]) && r.a.git(&["commit", "-q", "-m", "mode"]));
    assert!(r.a.git(&["push", "-q", "origin", "work"]));
    r.assert_both_ended().await;

    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    std::fs::remove_file(r.a.dir.join(DESIGN)).unwrap();
    std::os::unix::fs::symlink("core.rs", r.a.dir.join(DESIGN)).unwrap();
    r.a.push_all("work");
    r.assert_both_ended().await;

    for name in ["runtime/agreement/sub/DESIGN.md", DESIGN] {
        let r = Reviewed::new(&["**/DESIGN.md"]).await;
        let link = format!("160000,{},{name}", rev(&r.a.dir, "HEAD"));
        assert!(r.a.git(&["update-index", "--add", "--cacheinfo", &link]) && r.a.git(&["commit", "-q", "-m", "module"]));
        assert!(r.a.git(&["push", "-q", "origin", "work"]));
        r.assert_both_ended().await;
    }

    // A new file that can be run.
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    r.a.write("runtime/agreement/run/DESIGN.md", "#!/bin/sh\n");
    assert!(r.a.git(&["add", "-A"]) && r.a.git(&["update-index", "--chmod=+x", "runtime/agreement/run/DESIGN.md"]));
    assert!(r.a.git(&["commit", "-q", "-m", "run"]) && r.a.git(&["push", "-q", "origin", "work"]));
    r.assert_both_ended().await;
}

/// A link in conflict, left as one of the two sides has it: no file differs then from what git put into its merge.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_in_conflict_ends_the_approval_whichever_side_is_taken() {
    let page = "runtime/agreement/new/DESIGN.md";
    for side in ["--ours", "--theirs"] {
        let r = Reviewed::new(&["**/DESIGN.md"]).await;
        let runner = r.h.runner().await;
        for (branch, target) in [("mine", "../core.rs"), ("landed", "../DESIGN.md")] {
            assert!(r.a.git(&["checkout", "-q", "-b", branch, "origin/main"]));
            std::fs::create_dir_all(r.a.dir.join(page).parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(target, r.a.dir.join(page)).unwrap();
            r.a.edit(branch, &format!("runtime/agreement/{branch}.rs"), "fn own() {}\n");
            let pr = r.h.open_pr(&r.a, branch).await;
            assert_eq!(r.h.approve(&r.reader, pr).await, StatusCode::OK);
            assert_eq!(r.h.approve(&r.cto, pr).await, StatusCode::OK);
        }
        let (mine, landed) = (r.pr + 1, r.pr + 2);
        r.h.enqueue(&r.a, landed).await;
        r.h.build("demo", &runner, &[], &[]).await;
        assert_eq!(r.h.pr(landed).state, PrState::Merged);
        assert!(r.a.git(&["checkout", "-q", "mine"]) && r.a.git(&["fetch", "-q", "origin"]));
        assert!(!r.a.git(&["merge", "-q", "--no-edit", "origin/main"]));
        assert!(r.a.git(&["checkout", "-q", side, "--", page]));
        r.a.push_all("mine");
        let status = r.h.status(&r.a, mine).await;
        assert!(status.valid_approvers.is_empty(), "{side}: {status:?}");
    }
}

/// A file whose own name holds a `*` needs the approval of the rule it falls under.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_star_in_a_file_name_does_not_lead_past_a_rule() {
    let mut config = two_rules(&[]);
    config.approval_rules[1].path_glob = "src/*".into();
    let h = TestHarness::start().await;
    let [a, reader, cto] = h.demo(config, ["a", "reader", "cto"]).await;
    assert!(a.git(&["checkout", "-q", "-b", "work", "origin/main"]));
    a.edit("work", "src/*evil.rs", "fn evil() {}\n");
    let pr = h.open_pr(&a, "work").await;
    assert_eq!(h.approve(&reader, pr).await, StatusCode::OK);
    assert!(!h.approved(&a, pr).await);
    assert_eq!(h.approve(&cto, pr).await, StatusCode::OK);
    assert!(h.approved(&a, pr).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn odd_names_are_read_as_they_are_and_a_name_that_is_no_text_ends_the_approval() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    let odd = "runtime/agreement/é \"q\"\t\n*/DESIGN.md";
    r.a.edit("work", odd, "odd\n");
    r.assert_kept_for_cto(&[odd]).await;

    use std::os::unix::ffi::OsStringExt;
    let r = Reviewed::new(&["**"]).await;
    // Into the index alone: the disk of a Mac takes no such name.
    let mut file = std::ffi::OsString::from(format!("100644,{},", rev(&r.a.dir, &format!("HEAD:{DESIGN}"))));
    file.push(std::ffi::OsString::from_vec(b"runtime/agreement/\xff/DESIGN.md".to_vec()));
    let added = Command::new("git").arg("-C").arg(&r.a.dir).args(["update-index", "--add", "--cacheinfo"]).arg(file).status();
    assert!(added.unwrap().success() && r.a.git(&["commit", "-q", "-m", "edit"]) && r.a.git(&["push", "-q", "origin", "work"]));
    assert!(git_in(&r.a.dir, &["ls-tree", "-rz", "--name-only", "HEAD"], None).stdout.contains(&0xff));
    r.assert_both_ended().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_of_edited_files_longer_than_the_limit_ends_the_approval() {
    let mut config = two_rules(&["**/DESIGN.md"]);
    config.changed_files_limit = 2;
    let r = Reviewed::with(config).await;
    for n in 0..3 {
        r.a.write(&format!("runtime/agreement/{n}/DESIGN.md"), "more\n");
    }
    r.a.push_all("work");
    r.assert_both_ended().await;
}

/// The rules of the present are asked, not those the approval was carried under.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_changed_after_the_carry_over_is_asked_again() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    r.a.edit("work", DESIGN, "# Agreement, said better\n");
    r.h.configure(|c| c.approval_rules[1].hand_edits_allowed = vec!["docs/**".into()]).await;
    let status = r.status().await;
    assert!(status.valid_approvers.is_empty() && !status.satisfied, "{status:?}");
    assert_eq!(status.missing_rules.len(), 2);
    assert_eq!(r.of("cto").await.not_counting_for, vec!["**", "runtime/agreement/**"]);
    r.h.configure(|c| c.approval_rules[1].hand_edits_allowed = vec!["**/DESIGN.md".into()]).await;
    r.assert_kept_for_cto(&[DESIGN]).await;
}

/// A kept approval on another base: whether the own change became smaller cannot be told over the edits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edited_pr_put_on_another_base_loses_the_approval() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    r.a.edit("work", DESIGN, "# Agreement, said better\n");
    // As `update_pr` leaves it when the PR is taken off another one.
    assert_eq!(r.h.sql("UPDATE pr_approvals SET verified_head_oid = '' WHERE state = 'carried_over'"), 1);
    r.h.start_again().await;
    r.assert_both_ended().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_parent_approved_only_in_part_carries_nothing_of_its_child() {
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    let (h, a) = (&r.h, &r.a);
    let [reader, cto] = [&r.reader, &r.cto];
    assert!(cto.git(&["fetch", "-q", "origin"]) && cto.git(&["checkout", "-q", "-b", "child", "origin/work"]));
    // The child is the cto's own here, so the reader alone approves it.
    cto.edit("child", "child.txt", "child\n");
    let child = json!({ "title": "child", "head_branch": "child", "base_branch": "main", "depends_on_pr": r.pr });
    let child = h.ok("POST", "repos/default/demo/pulls", &cto.token, child).await["number"].as_i64().unwrap();
    assert_eq!(h.approve(reader, child).await, StatusCode::OK);

    a.edit("work", DESIGN, "# Agreement, said better\n");
    assert!(cto.git(&["fetch", "-q", "origin"]) && cto.git(&["merge", "-q", "--no-edit", "origin/work"]));
    assert!(cto.git(&["push", "-q", "origin", "child"]));
    let status = h.status(a, child).await;
    assert!(status.valid_approvers.is_empty(), "{status:?}");
    assert!(status.approvals[0].cancel_reason.as_deref().unwrap().contains("parent PR base commit"), "{status:?}");
}

/// `main` gets a design page and another file; `work`, from before, has its own page at the same place. Returns the PR after `a`
/// merged `main` into it and `resolve` settled the conflict.
async fn resolved(allowed: &[&str], resolve: impl Fn(&Writer)) -> Reviewed {
    let r = Reviewed::new(allowed).await;
    let runner = r.h.runner().await;
    assert!(r.a.git(&["checkout", "-q", "-b", "other", "origin/main"]));
    r.a.write(DESIGN, "# Agreement of main\n");
    r.a.edit("other", "elsewhere.txt", "of main\n");
    let other = r.h.open_pr(&r.a, "other").await;
    assert_eq!(r.h.approve(&r.reader, other).await, StatusCode::OK);
    assert_eq!(r.h.approve(&r.cto, other).await, StatusCode::OK);
    r.h.enqueue(&r.a, other).await;
    r.h.build("demo", &runner, &[], &[]).await;
    assert_eq!(r.h.pr(other).state, PrState::Merged);
    assert!(r.a.git(&["checkout", "-q", "work"]) && r.a.git(&["fetch", "-q", "origin"]));
    assert!(!r.a.git(&["merge", "-q", "--no-edit", "origin/main"]));
    resolve(&r.a);
    r.a.push_all("work");
    r
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_conflict_in_a_design_page_resolved_by_hand_keeps_the_ctos_approval() {
    let r = resolved(&["**/DESIGN.md"], |a| a.write(DESIGN, "# Agreement of both\n")).await;
    r.assert_kept_for_cto(&[DESIGN]).await;
    assert!(r.h.resolution(&r.reader, r.pr).await.contains("Agreement of both"));

    let r = resolved(&[], |a| a.write(DESIGN, "# Agreement of both\n")).await;
    r.assert_both_ended().await;

    let r = resolved(&["**/DESIGN.md"], |a| {
        a.write(DESIGN, "# Agreement of both\n");
        a.write(CORE, "fn agree() { panic!() }\n");
    })
    .await;
    r.assert_both_ended().await;
}

/// A file in conflict may be left as git put it into the merge; nobody has seen that either.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_in_conflict_counts_as_edited_also_when_one_side_is_taken() {
    // `work` deleted what `main` changed: git keeps the file of `main` in its merge, and so does the resolution.
    let r = Reviewed::new(&["**/DESIGN.md"]).await;
    let runner = r.h.runner().await;
    let page = "runtime/agreement/old/DESIGN.md";
    for (branch, change) in [("seed", Some("# Old\n")), ("del", None), ("upd", Some("# Newer\n"))] {
        assert!(r.a.git(&["fetch", "-q", "origin"]) && r.a.git(&["checkout", "-q", "-b", branch, "origin/main"]));
        match change {
            Some(text) => r.a.edit(branch, page, text),
            None => {
                std::fs::remove_file(r.a.dir.join(page)).unwrap();
                // A file of its own, so the PR still changes something when main's page is kept.
                r.a.edit(branch, "runtime/agreement/note.rs", "fn note() {}\n");
            }
        }
        let pr = r.h.open_pr(&r.a, branch).await;
        assert_eq!(r.h.approve(&r.reader, pr).await, StatusCode::OK);
        assert_eq!(r.h.approve(&r.cto, pr).await, StatusCode::OK);
        if branch != "del" {
            r.h.enqueue(&r.a, pr).await;
            r.h.build("demo", &runner, &[], &[]).await;
            assert_eq!(r.h.pr(pr).state, PrState::Merged);
        }
    }
    // The first PR, "seed", then this one.
    let del = r.pr + 2;
    assert!(r.a.git(&["checkout", "-q", "del"]) && r.a.git(&["fetch", "-q", "origin"]));
    assert!(!r.a.git(&["merge", "-q", "--no-edit", "origin/main"]));
    r.a.push_all("del");
    let status = r.h.status(&r.a, del).await;
    assert_eq!(status.valid_approvers, vec!["cto"], "{status:?}");
    let cto = status.approvals.iter().find(|a| a.approver == "cto").unwrap();
    assert_eq!(cto.hand_edited_paths, vec![page]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_of_globs_that_is_too_long_is_refused() {
    let h = TestHarness::start().await;
    let _ = h.demo(two_rules(&[]), ["a"]).await;
    let mut config = two_rules(&[""]);
    for bad in [vec![String::new()], vec!["x".repeat(257)], vec!["**".to_string(); 33]] {
        config.approval_rules[1].hand_edits_allowed = bad;
        let (status, _) = h.call("PATCH", "repos/default/demo/config", &h.admin_token, serde_json::to_value(&config).unwrap()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }
}

/// Where a rule names nobody, the kept approval is still not one of those it counts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_approval_does_not_fill_the_number_of_another_rule() {
    let mut config = two_rules(&["**/DESIGN.md"]);
    config.approval_rules[0].required_approvers.clear();
    let r = Reviewed::with(config).await;
    r.a.edit("work", DESIGN, "# Agreement, said better\n");
    let status = r.status().await;
    assert!(!status.satisfied, "{status:?}");
    assert_eq!(status.valid_approvers, vec!["cto"]);
    assert_eq!((status.missing_rules[0].path_glob.as_str(), status.missing_rules[0].have), ("**", 0), "{status:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn patch_repo_config_merges_fields_and_rebase_strategy_is_rejected() {
    let h = TestHarness::start().await;
    let mut config = two_rules(&[]);
    config.queue.max_batch_size = 4;
    config.queue.paused = true;
    let [a] = h.demo(config, ["a"]).await;

    // Partial PATCH updates only queue.paused while preserving approval_rules and queue.max_batch_size.
    let (status, body) = h
        .call(
            "PATCH",
            "repos/default/demo/config",
            &h.admin_token,
            serde_json::json!({ "queue": { "paused": false } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let updated: Repo = serde_json::from_value(body).unwrap();
    assert!(!updated.config.queue.paused);
    assert_eq!(updated.config.queue.max_batch_size, 4);
    assert_eq!(updated.config.approval_rules.len(), 2);

    // Setting a field to null resets that field to its default while keeping everything else.
    let (status, body) = h
        .call(
            "PATCH",
            "repos/default/demo/config",
            &h.admin_token,
            serde_json::json!({ "queue": { "max_batch_size": null } }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let reset: Repo = serde_json::from_value(body).unwrap();
    assert_eq!(reset.config.queue.max_batch_size, QueueConfig::default().max_batch_size);
    assert_eq!(reset.config.approval_rules.len(), 2);

    // MergeStrategy::Rebase is rejected on create and update.
    assert!(a.git(&["checkout", "-q", "-b", "feat"]));
    a.edit("feat", "a.txt", "hello\n");
    let (status, _) = h
        .call(
            "POST",
            "repos/default/demo/pulls",
            &a.token,
            serde_json::json!({
                "title": "rebase pr",
                "head_branch": "feat",
                "merge_strategy": "rebase"
            }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let pr = h.open_pr(&a, "feat").await;
    let (status, _) = h
        .call(
            "PATCH",
            &format!("repos/default/demo/pulls/{pr}"),
            &a.token,
            serde_json::json!({ "merge_strategy": "rebase" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Status recognizes a ci:worker token even when it also holds additional scopes.
    let _worker_tok = h
        .create_principal_with_token(
            "multi-scope-worker",
            PrincipalKind::Service,
            vec![TokenScope::CiWorker, TokenScope::RepoRead],
        )
        .await;
    h.add_member("demo", "multi-scope-worker", RepoRole::CiWorker).await;
    let resp = h
        .http
        .get(format!("{}/api/v1/repos/default/demo/status", h.base_url))
        .bearer_auth(&h.admin_token)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let repo_status: servegit_core::status::RepoStatus = resp.json().await.unwrap();
    let builders = repo_status.builders.expect("admin sees builders");
    assert!(
        builders.iter().any(|b| b.name == "multi-scope-worker"),
        "expected multi-scope-worker in builders: {builders:?}"
    );
}
