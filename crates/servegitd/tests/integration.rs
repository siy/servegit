use reqwest::{Client, StatusCode};
use serde_json::json;
use servegit_core::*;
use servegitd::config::ServerConfig;
use servegitd::{RunningServer, start_server};
use std::path::{Path, PathBuf};
use std::process::Command;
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
        let tmp = TempDir::new().unwrap();
        let cfg = ServerConfig {
            data_dir: tmp.path().join("data"),
            http_addr: "127.0.0.1:0".into(),
            ssh_addr: "127.0.0.1:0".into(),
            default_org: "default".into(),
            reconcile_interval_secs: 60,
            hook_binary: Some(PathBuf::from(env!("CARGO_BIN_EXE_servegitd"))),
            ..ServerConfig::default()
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ssh_push_pr_land_isolation_and_events() {
    let h = TestHarness::start().await;
    let agent_tok = h
        .create_principal_with_token("agent-1", PrincipalKind::Agent, vec![TokenScope::RepoWrite])
        .await;
    let lander_tok = h
        .create_principal_with_token(
            "queue-bot",
            PrincipalKind::Service,
            vec![TokenScope::BranchLand, TokenScope::RepoRead],
        )
        .await;
    let outsider_tok = h
        .create_principal_with_token("outsider", PrincipalKind::Agent, vec![TokenScope::RepoRead])
        .await;

    h.create_repo("demo", None).await;
    h.add_member("demo", "agent-1", RepoRole::Write).await;
    h.add_member("demo", "queue-bot", RepoRole::Land).await;

    let work = TempDir::new().unwrap();
    let (key_path, pub_key) = generate_ssh_keypair(work.path());
    h.add_ssh_key("agent-1", &pub_key).await;

    let local = work.path().join("repo");
    std::fs::create_dir_all(&local).unwrap();
    let c0 = init_local_repo_with_commit(&local);
    let url = h.ssh_url("default", "demo");
    assert!(git_in(&local, &["remote", "add", "origin", &url], None).status.success());

    // 1. Direct SSH push to protected `main` AND case-variant `MAIN` MUST be rejected.
    let push_main = git_in(&local, &["push", "origin", "HEAD:refs/heads/main"], Some(&key_path));
    assert!(!push_main.status.success(), "push to protected main should fail");
    let push_upper = git_in(&local, &["push", "origin", "HEAD:refs/heads/MAIN"], Some(&key_path));
    assert!(!push_upper.status.success(), "case-folded push to MAIN should fail");
    let push_pull = git_in(&local, &["push", "origin", "HEAD:refs/pull/1/head"], Some(&key_path));
    assert!(!push_pull.status.success(), "push to refs/pull/* should fail");

    // 2. Push seed branch over SSH, then land `main` atomically from ZERO_OID.
    let push_seed = git_in(&local, &["push", "origin", "HEAD:refs/heads/seed"], Some(&key_path));
    assert!(
        push_seed.status.success(),
        "seed push failed: {}",
        String::from_utf8_lossy(&push_seed.stderr)
    );

    // Non-lander (`agent-1`) cannot call `/land`.
    let forbidden_land = h
        .http
        .post(format!("{}/api/v1/repos/default/demo/land", h.base_url))
        .bearer_auth(&agent_tok)
        .json(&LandBranchRequest {
            branch: "main".into(),
            expected_old_oid: ZERO_OID.into(),
            target_oid: c0.clone(),
            merged_prs: vec![],
            allow_non_ff: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(forbidden_land.status(), StatusCode::FORBIDDEN);

    let land_init = h
        .http
        .post(format!("{}/api/v1/repos/default/demo/land", h.base_url))
        .bearer_auth(&lander_tok)
        .json(&LandBranchRequest {
            branch: "main".into(),
            expected_old_oid: ZERO_OID.into(),
            target_oid: c0.clone(),
            merged_prs: vec![],
            allow_non_ff: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(land_init.status(), StatusCode::OK);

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

    // 5. Attempting `land` with STALE expected_head_oid (c1) MUST fail with 409 Conflict!
    let stale_land = h
        .http
        .post(format!("{}/api/v1/repos/default/demo/land", h.base_url))
        .bearer_auth(&lander_tok)
        .json(&LandBranchRequest {
            branch: "main".into(),
            expected_old_oid: c0.clone(),
            target_oid: c2.clone(),
            merged_prs: vec![LandPrSpec {
                number: 1,
                expected_head_oid: c1.clone(),
            }],
            allow_non_ff: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(stale_land.status(), StatusCode::CONFLICT);

    // 6. Landing with exact `c2` succeeds atomically and marks PR #1 merged.
    let ok_land = h
        .http
        .post(format!("{}/api/v1/repos/default/demo/land", h.base_url))
        .bearer_auth(&lander_tok)
        .json(&LandBranchRequest {
            branch: "main".into(),
            expected_old_oid: c0.clone(),
            target_oid: c2.clone(),
            merged_prs: vec![LandPrSpec {
                number: 1,
                expected_head_oid: c2.clone(),
            }],
            allow_non_ff: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(ok_land.status(), StatusCode::OK);
    let landed: LandBranchResponse = ok_land.json().await.unwrap();
    assert_eq!(landed.merged_prs, vec![1]);

    let pr_merged: PullRequest = h
        .http
        .get(format!("{}/api/v1/repos/default/demo/pulls/1", h.base_url))
        .bearer_auth(&agent_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pr_merged.state, PrState::Merged);
    assert_eq!(pr_merged.merged_commit_oid.as_deref(), Some(c2.as_str()));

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
    let sg_bin = Path::new(env!("CARGO_BIN_EXE_servegitd")).with_file_name("sg");
    if sg_bin.exists() {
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
    }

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

    // Now worker claims job #2, reports infra_error -> requeued on attempt 1!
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

    // Reclaim job #2 (attempt 2), verify stale lease_token fails, then pass exact expect_fail.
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
    assert_eq!(claimed2b.job.attempt, 2);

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

    // (b) `feat2` moved to `c2` in Git, while SQLite still shows `c1` (the Forgejo bug!)
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c2}:refs/heads/feat2")], None).status.success());

    // (c) `main` already updated to `c1` in Git, with `ref_ops` stuck in `pending` before DB Tx 2!
    assert!(git_in(&local, &["push", bare_path.to_str().unwrap(), &format!("{c1}:refs/heads/main")], None).status.success());
    let payload = json!({
        "actor_id": admin.id,
        "merged_prs": [{ "number": pr1.number, "expected_head_oid": c1 }]
    });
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
    h.server.state.startup_recovery().await.unwrap();

    // Verify all 4 simulated crash artifacts healed cleanly!
    assert!(!stale_lock.exists(), "stale packed-refs.lock must be reaped");
    let pr1_after = h.server.state.get_pr_row(repo.id, pr1.number).unwrap();
    assert_eq!(pr1_after.state, PrState::Merged);
    assert_eq!(pr1_after.merged_commit_oid.as_deref(), Some(c1.as_str()));

    let pr2_after = h.server.state.get_pr_row(repo.id, pr2.number).unwrap();
    assert_eq!(pr2_after.head_oid, c2, "drifted PR #2 head must reconcile to live Git ref");

    let jobs = h.server.state.list_jobs(repo.id, None, None, 10).unwrap();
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
    let lander_tok = h
        .create_principal_with_token(
            "lander",
            PrincipalKind::Service,
            vec![TokenScope::BranchLand, TokenScope::RepoRead],
        )
        .await;

    let mut cfg = RepoConfig::default();
    cfg.approval_rules = vec![
        PathApprovalRule {
            path_glob: "**".into(),
            required_count: 1,
            required_approvers: vec![],
        },
        PathApprovalRule {
            path_glob: "security/**".into(),
            required_count: 2,
            required_approvers: vec!["sec-lead".into()],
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
    h.add_member("stackrepo", "lander", RepoRole::Land).await;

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

    // Now B merges M1 (the CTO's exact trap case!).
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

    // Build squash commit S_A for PR #1 on top of M1 and land it via atomic `branch land`!
    let sa_tree = match servegitd::merge::merge_tree_3way(&bare, &m0, &m1, &a_head, &[], 30)
        .await
        .unwrap()
    {
        servegitd::merge::MergeOutcome::Clean { tree_oid } => tree_oid,
        other => panic!("unexpected conflict merging A: {other:?}"),
    };
    let s_a = servegitd::merge::commit_tree(&bare, &sa_tree, &[&m1], "squash PR #1", "bot", "bot@local", 30)
        .await
        .unwrap();

    let land_a = h
        .http
        .post(format!("{}/api/v1/repos/default/stackrepo/land", h.base_url))
        .bearer_auth(&lander_tok)
        .json(&LandBranchRequest {
            branch: "main".into(),
            expected_old_oid: m1.clone(),
            target_oid: s_a.clone(),
            merged_prs: vec![LandPrSpec {
                number: 1,
                expected_head_oid: a_head.clone(),
            }],
            allow_non_ff: false,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(land_a.status(), StatusCode::OK);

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
    let backup_file = work.path().join("backup.tar.gz");
    let manifest = servegitd::backup::create_backup(&h.server.state, &backup_file)
        .await
        .expect("backup failed");
    assert_eq!(manifest.repos.len(), 1);
    let verify = servegitd::backup::verify_backup_restore_test(&backup_file, 30)
        .await
        .expect("verify failed");
    assert!(verify.ok, "backup verify errors: {:?}", verify.errors);
    assert_eq!(verify.repos_verified, 1);
    assert_eq!(verify.open_prs_verified, 1);

    h.server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn m3_and_m4_two_stage_speculative_queue_flaky_provisional_drop_and_issues() {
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
    }];
    cfg.queue = QueueConfig {
        enabled: true,
        paused: true,
        max_batch_size: 2,
        max_speculative_batches: 2,
        stages: vec![
            QueueStageConfig {
                name: "quick_compile".into(),
                profile: "quick_compile".into(),
            },
            QueueStageConfig {
                name: "full_build".into(),
                profile: "full_build".into(),
            },
        ],
        max_flaky_retries: 1,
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
            .json(&EnqueuePrRequest { priority: 10 })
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

    let qst: QueueStatusResponse = h
        .http
        .get(format!("{}/api/v1/repos/default/qrepo/queue", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(qst.active_batches.len(), 2, "must have Group 1 + Speculative Group 2");
    assert_eq!(qst.active_batches[0].pr_specs.len(), 2, "Group 1 must contain [PR #1, PR #2]");
    assert!(qst.active_batches[0].parent_batch_id.is_none());
    assert_eq!(qst.active_batches[1].parent_batch_id, Some(qst.active_batches[0].id));

    // Worker claims Batch 1 Stage 0 (quick_compile) and reports compiler error pointing to `bad_mod.rs` (PR #2)!
    let c_stage0: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w1".into(),
            repo: Some("default/qrepo".into()),
            kinds: Some(vec![JobKind::QueueStage]),
            profiles: Some(vec!["quick_compile".into()]),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c_stage0.job.profile, "quick_compile");

    let _: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, c_stage0.job.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: c_stage0.lease_token,
            outcome: WorkerOutcome::Completed,
            summary: Some("compile failed".into()),
            first_error: Some("bad_mod.rs:1: syntax error".into()),
            variant_results: vec![VariantReportInput {
                index: 0,
                commit_oid: c_stage0.job.variants[0].commit_oid.clone(),
                tree_oid: h.tree_of(&c_stage0.job),
                compiler_errors: vec!["bad_mod.rs:1: syntax error".into()],
                test_runner_completed: false,
                failed_tests: vec![],
                infra_error: false,
                first_error: Some("bad_mod.rs:1: syntax error".into()),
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

    // PR #2 MUST be dropped PROVISIONALLY (not evicted yet!) while PR #1 compiles without it!
    let q_prov: QueueStatusResponse = h
        .http
        .get(format!("{}/api/v1/repos/default/qrepo/queue", h.base_url))
        .bearer_auth(&reviewer_tok)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pr2_entry = q_prov.entries.iter().find(|e| e.pr_number == 2).expect("PR #2 still held provisionally");
    assert_eq!(pr2_entry.waiting_reason.as_deref(), Some("provisional_suspect"));

    // Worker claims the provisional quick_compile batch (PR #1) and PASSES it!
    // -> PR #2 eviction is NOW finalized, AND Batch advances to Stage 1 (`full_build`)!
    let c_prov: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w1".into(),
            repo: Some("default/qrepo".into()),
            kinds: Some(vec![JobKind::QueueStage]),
            profiles: Some(vec!["quick_compile".into()]),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let _: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, c_prov.job.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: c_prov.lease_token,
            outcome: WorkerOutcome::Completed,
            summary: Some("compiled ok".into()),
            first_error: None,
            variant_results: vec![VariantReportInput {
                index: 0,
                commit_oid: c_prov.job.variants[0].commit_oid.clone(),
                tree_oid: h.tree_of(&c_prov.job),
                compiler_errors: vec![],
                test_runner_completed: true,
                failed_tests: vec![],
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

    // Now Stage 1 (`full_build`) is queued! Report ONLY known flaky test `FlakyNet#timeout`!
    // Because PR #1 did NOT touch `net/**`, batch MUST retry WITHOUT evicting PR #1!
    let c_full1: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w1".into(),
            repo: Some("default/qrepo".into()),
            kinds: Some(vec![JobKind::QueueStage]),
            profiles: Some(vec!["full_build".into()]),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let _: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, c_full1.job.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: c_full1.lease_token,
            outcome: WorkerOutcome::Completed,
            summary: Some("flaky failure".into()),
            first_error: Some("FlakyNet#timeout".into()),
            variant_results: vec![VariantReportInput {
                index: 0,
                commit_oid: c_full1.job.variants[0].commit_oid.clone(),
                tree_oid: h.tree_of(&c_full1.job),
                compiler_errors: vec![],
                test_runner_completed: true,
                failed_tests: vec!["FlakyNet#timeout".into()],
                infra_error: false,
                first_error: Some("FlakyNet#timeout".into()),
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

    // Worker claims retry `full_build` and PASSES -> PR #1 lands on `main`,
    // Issue #1 AUTO-CLOSES (`Closes #1`), and Issue #2 becomes UNBLOCKED!
    let c_full2: ClaimedJob = h
        .http
        .post(format!("{}/api/v1/jobs/claim", h.base_url))
        .bearer_auth(&worker_tok)
        .json(&ClaimJobRequest {
            worker_id: "w1".into(),
            repo: Some("default/qrepo".into()),
            kinds: Some(vec![JobKind::QueueStage]),
            profiles: Some(vec!["full_build".into()]),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let _: Job = h
        .http
        .post(format!("{}/api/v1/jobs/{}/report", h.base_url, c_full2.job.id))
        .bearer_auth(&worker_tok)
        .json(&ReportJobRequest {
            worker_id: "w1".into(),
            lease_token: c_full2.lease_token,
            outcome: WorkerOutcome::Completed,
            summary: Some("green".into()),
            first_error: None,
            variant_results: vec![VariantReportInput {
                index: 0,
                commit_oid: c_full2.job.variants[0].commit_oid.clone(),
                tree_oid: h.tree_of(&c_full2.job),
                compiler_errors: vec![],
                test_runner_completed: true,
                failed_tests: vec![],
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
