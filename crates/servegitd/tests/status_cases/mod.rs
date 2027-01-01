//! `GET /repos/{org}/{repo}/status`: each thing that needs somebody once there and once not.

use super::*;
use servegit_core::status::{Need, RepoStatus, Waiting};

const PATH: &str = "repos/default/demo/status";

impl TestHarness {
    async fn repo_status(&self, token: &str) -> RepoStatus {
        serde_json::from_value(self.ok("GET", PATH, token, json!(null)).await).unwrap()
    }

    async fn needs(&self) -> Vec<Need> {
        self.repo_status(&self.admin_token).await.needs
    }

    async fn trial(&self, by: &Writer, commit: &str) -> i64 {
        let trial = json!({ "base_ref": "main", "commit_oid": commit, "profile": "quick" });
        self.ok("POST", "repos/default/demo/trials", &by.token, trial).await["id"].as_i64().unwrap()
    }

    /// The runner's key was last used this long ago.
    fn silent(&self, secs: i64) {
        let then = servegitd::db::now_ms() - secs * 1000;
        assert_eq!(self.sql(&format!("UPDATE api_tokens SET last_used_at = {then}, created_at = {then} WHERE name != 'root' AND scopes_json = '[\"ci:worker\"]'")), 1);
    }

    /// Opened by `a` and in the queue, without an approval.
    async fn unapproved_pr(&self, a: &Writer, branch: &str) -> i64 {
        a.branch(branch, &format!("{branch}.txt"), "new\n");
        let pr = self.open_pr(a, branch).await;
        self.enqueue(a, pr).await;
        pr
    }
}

fn waits(needs: &[Need], who: &str) -> Vec<i64> {
    needs.iter().flat_map(|n| match n {
        Need::Waits { by, prs } if by == who => prs.iter().map(|p| p.number).collect(),
        _ => vec![],
    }).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_status_of_an_empty_repository() {
    let h = TestHarness::start().await;
    h.create_repo("demo", None).await;
    let st = h.repo_status(&h.admin_token).await;
    assert_eq!((st.branch.as_str(), st.head, st.landed_secs_ago, st.landed_in_a_day), ("main", None, None, 0));
    assert!(st.needs.is_empty() && st.groups.is_empty() && st.running.is_empty(), "{:?}", st.needs);
    assert_eq!((st.behind.count, st.waiting.count, st.builders.map(|b| b.len())), (0, 0, Some(0)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_or_switched_off_queue_needs_an_admin() {
    let h = TestHarness::start().await;
    let [a] = h.demo(one_approval(), ["a"]).await;
    assert!(h.needs().await.is_empty());
    h.ok("POST", "repos/default/demo/queue/pause", &h.admin_token, json!({})).await;
    assert!(matches!(h.needs().await[..], [Need::QueuePaused]));
    h.ok("POST", "repos/default/demo/queue/resume", &h.admin_token, json!({})).await;
    assert!(h.needs().await.is_empty());

    // Switched off: nothing to do about it while nothing is in it.
    h.configure(|c| c.queue.enabled = false).await;
    assert!(h.needs().await.is_empty());
    h.configure(|c| c.queue.enabled = true).await;
    h.unapproved_pr(&a, "one").await;
    h.configure(|c| c.queue.enabled = false).await;
    assert!(h.needs().await.iter().any(|n| matches!(n, Need::QueueOff)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_without_a_builder_for_it_needs_an_admin() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    h.ready_pr(&a, &b, "one").await;
    h.queue_pass("demo").await;
    h.sql("UPDATE jobs SET created_at = created_at - 90000");
    match &h.needs().await[..] {
        [Need::NoBuilder { builds: JobKind::QueueStage, waiting: Waiting { count: 1, longest_secs }, paused: false }] => assert!((90..200).contains(longest_secs)),
        other => panic!("{other:?}"),
    }
    let st = h.repo_status(&h.admin_token).await;
    assert_eq!((st.groups.len(), st.groups[0].builder.clone(), st.waiting.count), (1, None, 0), "the queue's build is a group's");

    let commit = b.branch("try", "try.txt", "x\n");
    h.trial(&b, &commit).await;
    let none = |needs: Vec<Need>| needs.into_iter().filter_map(|n| match n { Need::NoBuilder { builds, .. } => Some(builds), _ => None }).collect::<Vec<_>>();
    assert_eq!(none(h.needs().await), [JobKind::QueueStage, JobKind::Trial]);

    let runner = h.runner().await;
    h.claim("demo", &runner).await;
    assert!(none(h.needs().await).iter().all(|k| *k != JobKind::QueueStage));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_builder_which_is_silent_for_longer_than_a_lease_is_named_to_an_admin_only() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    h.ready_pr(&a, &b, "one").await;
    h.claim("demo", &runner).await;
    let st = h.repo_status(&h.admin_token).await;
    assert!(st.needs.is_empty(), "{:?}", st.needs);
    let builders = st.builders.unwrap();
    assert_eq!((builders.len(), builders[0].name.as_str(), builders[0].busy), (1, "runner", false), "w1 is not a place of `runner`");
    h.sql("UPDATE jobs SET worker_id = 'runner-2' WHERE state = 'running'");
    assert!(h.repo_status(&h.admin_token).await.builders.unwrap()[0].busy);

    // A lease is 120 seconds, and the use of a key is written once a minute.
    h.silent(150);
    assert!(h.needs().await.is_empty());
    h.silent(300);
    match &h.needs().await[..] {
        [Need::SilentBuilder { name, heard_secs_ago: Some(ago) }] => assert!(name == "runner" && (300..400).contains(ago), "{name} {ago}"),
        other => panic!("{other:?}"),
    }
    let others = h.repo_status(&a.token).await;
    assert!(others.builders.is_none() && others.needs.is_empty(), "{:?}", others.needs);

    // Never heard: only once it has had the time.
    h.sql("UPDATE api_tokens SET last_used_at = NULL WHERE scopes_json = '[\"ci:worker\"]'");
    assert!(matches!(&h.needs().await[..], [Need::SilentBuilder { heard_secs_ago: None, .. }]));
    h.sql(&format!("UPDATE api_tokens SET created_at = {} WHERE scopes_json = '[\"ci:worker\"]'", servegitd::db::now_ms()));
    assert!(h.needs().await.is_empty());
    // A key which is revoked is nobody's.
    h.silent(300);
    h.sql("UPDATE api_tokens SET revoked_at = 1 WHERE scopes_json = '[\"ci:worker\"]'");
    assert!(h.needs().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_group_whose_build_was_lost_is_told() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    let runner = h.runner().await;
    let pr = h.ready_pr(&a, &b, "one").await;
    let job = h.claim("demo", &runner).await.job.id;
    assert!(h.needs().await.is_empty());
    h.sql("UPDATE jobs SET lease_expires_at = 1 WHERE state = 'running'");
    h.server.state.expire_job_leases().unwrap();
    match &h.needs().await[..] {
        [Need::LostBuild { job: lost, prs, error, attempts: 1, max_attempts }] => {
            assert_eq!((*lost, &prs[..], error.as_str()), (job, &[pr][..], "the runner was lost"));
            assert!(*max_attempts > 1);
        }
        other => panic!("{other:?}"),
    }
    h.build("demo", &runner, &[], &[]).await;
    assert!(h.needs().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prs_of_the_queue_which_wait_for_somebody_are_named_longest_first() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    h.ready_pr(&a, &b, "fine").await;
    h.queue_pass("demo").await;
    assert!(waits(&h.needs().await, "reviewer").is_empty() && waits(&h.needs().await, "author").is_empty() && waits(&h.needs().await, "admin").is_empty());
    let new = h.unapproved_pr(&a, "new").await;
    let old = h.unapproved_pr(&a, "old").await;
    let theirs = h.unapproved_pr(&a, "theirs").await;
    let broken = h.unapproved_pr(&a, "broken").await;
    h.queue_pass("demo").await;
    // The enqueues woke the server's own queue task, whose pass would write over what is set here. It takes the gate
    // for each pass, so it is held to the end, and the status is read without HTTP.
    let _quiet = h.server.state.gate.write().await;
    h.sql(&format!("UPDATE queue_entries SET updated_at = updated_at - 3600000 WHERE pr_number = {old}"));
    h.sql(&format!("UPDATE queue_entries SET action_required_by = 'author', waiting_reason = 'dependency_not_merged' WHERE pr_number = {theirs}"));
    h.sql(&format!("UPDATE queue_entries SET action_required_by = 'admin', waiting_reason = 'error: x' WHERE pr_number = {broken}"));
    let repo = h.server.state.get_repo("default", "demo").unwrap();
    let needs = h.server.state.repo_status(&repo, true).await.unwrap().needs;
    assert_eq!(waits(&needs, "reviewer"), [old, new]);
    assert_eq!(waits(&needs, "author"), [theirs]);
    assert_eq!(waits(&needs, "admin"), [broken]);
    let first = needs.iter().find_map(|n| match n { Need::Waits { prs, .. } => prs.first().cloned(), _ => None }).unwrap();
    assert!(first.author == "a" && (3600..3700).contains(&first.secs), "{first:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn groups_builds_and_what_has_landed() {
    let h = TestHarness::start().await;
    let [a, b] = h.demo(one_approval(), ["a", "b"]).await;
    h.configure(|c| c.queue.max_speculative_batches = 1).await;
    let runner = h.runner().await;
    let first = h.ready_pr(&a, &b, "one").await;
    let claimed = h.claim("demo", &runner).await;
    h.ready_pr(&a, &b, "two").await;
    h.queue_pass("demo").await;
    let commit = b.branch("try", "try.txt", "x\n");
    let running = h.trial(&b, &commit).await;
    let waiting = h.trial(&a, &a.branch("later", "later.txt", "y\n")).await;
    h.sql("UPDATE queue_batches SET created_at = created_at - 600000");
    h.sql("UPDATE queue_entries SET original_enqueued_at = original_enqueued_at - 1200000 WHERE state != 'in_batch'");
    h.sql(&format!("UPDATE jobs SET state = 'running', worker_id = 'w2', started_at = {} - 120000 WHERE id = {running}", servegitd::db::now_ms()));
    h.sql(&format!("UPDATE jobs SET created_at = created_at - 180000 WHERE id = {waiting}"));

    let st = h.repo_status(&b.token).await;
    let group = &st.groups[..];
    assert_eq!(group.len(), 1);
    assert_eq!((&group[0].prs[..], group[0].job, group[0].stage.as_str(), group[0].builder.as_deref()), (&[first][..], claimed.job.id, "merge", Some("w1")));
    assert!((600..700).contains(&group[0].secs) && st.behind.count == 1 && (1200..1300).contains(&st.behind.longest_secs), "{st:?}");
    assert_eq!(st.running.len(), 1);
    assert_eq!((st.running[0].job, st.running[0].builds, st.running[0].what.as_str(), st.running[0].builder.as_str()), (running, JobKind::Trial, &commit[..8], "w2"));
    assert!((120..220).contains(&st.running[0].secs) && st.waiting.count == 1 && (180..280).contains(&st.waiting.longest_secs), "{st:?}");

    h.report("demo", &runner, claimed, &[], &[]).await;
    let st = h.repo_status(&b.token).await;
    assert_eq!(st.head.as_deref(), Some(rev(&h.server.state.repo_path("default", "demo"), "refs/heads/main").as_str()));
    assert_eq!(st.landed_in_a_day, 1);
    assert!(st.landed_secs_ago.is_some_and(|s| s < 100));
    h.sql("UPDATE pull_requests SET merged_at = merged_at - 90000000 WHERE merged_at IS NOT NULL");
    let st = h.repo_status(&b.token).await;
    assert!(st.landed_in_a_day == 0 && st.landed_secs_ago.is_some_and(|s| s >= 90000), "{st:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_status_is_for_whoever_may_read_the_repository() {
    let h = TestHarness::start().await;
    h.demo(one_approval(), ["a"]).await;
    let reader = h.create_principal_with_token("reader", PrincipalKind::Agent, vec![TokenScope::RepoRead]).await;
    let (status, _) = h.call("GET", PATH, &reader, json!(null)).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "not a member");
    h.add_member("demo", "reader", RepoRole::Read).await;
    assert!(h.repo_status(&reader).await.builders.is_none());
    assert!(h.repo_status(&h.admin_token).await.builders.is_some());
}

/// `sg status`, as the program is run: its exit code, what it prints and what it says about a fault.
async fn sg(url: &str, token: &str, repo: &str, args: &[&str]) -> (i32, String, String) {
    let (url, token, repo) = (url.to_string(), token.to_string(), repo.to_string());
    let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        let home = TempDir::new().unwrap();
        let out = Command::new(common::sg_program())
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", std::env::var_os("PATH").unwrap())
            .args(["--url", &url, "--token", &token, "-R", &repo])
            .args(args)
            .output()
            .unwrap();
        (out.status.code().unwrap(), String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap())
    })
    .await
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sg_status_for_people_for_programs_and_for_a_cron_line() {
    let h = TestHarness::start().await;
    let [a] = h.demo(one_approval(), ["a"]).await;
    let (url, admin) = (h.base_url.clone(), h.admin_token.clone());
    let run = |args: &'static [&str]| sg(&url, &admin, "default/demo", args);

    let (code, out, err) = run(&["status"]).await;
    assert_eq!(code, 0, "{err}");
    assert!(out.starts_with("Nothing needs anybody.\nmain ") && out.contains("\nbuilders: none\n"), "{out}");
    assert_eq!(run(&["status", "--check"]).await, (0, "Nothing needs anybody.\n".into(), String::new()));

    let pr = h.unapproved_pr(&a, "one").await;
    h.queue_pass("demo").await;
    let (code, out, _) = run(&["status"]).await;
    assert!(code == 0 && out.starts_with(&format!("! waiting for a reviewer: #{pr} (under a minute)\nmain ")), "{code} {out}");
    assert_eq!(run(&["status", "--check"]).await, (1, format!("! waiting for a reviewer: #{pr} (under a minute)\n"), String::new()));

    let (code, out, _) = run(&["--json", "status"]).await;
    let all: RepoStatus = serde_json::from_str(&out).unwrap();
    assert!(code == 0 && all.needs.len() == 1 && all.behind.count == 1 && all.builders.is_some(), "{out}");
    let (code, out, _) = run(&["--json", "status", "--check"]).await;
    let part: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!((code, part["needs"][0]["kind"].as_str(), part["builders_left_out"].as_bool(), part.get("head")), (1, Some("waits"), Some(false), None));

    let (code, out, err) = sg(&url, &a.token, "default/demo", &["status"]).await;
    assert!(code == 0 && out.ends_with("builders: left out, only an admin sees them\n"), "{code} {out} {err}");
    let (code, _, err) = sg(&url, &admin, "default/nothing", &["status"]).await;
    assert!(code == 4 && err.contains("not found") && !err.contains("older"), "{code} {err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sg_status_says_plainly_that_an_older_server_has_none() {
    let old = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", old.local_addr().unwrap());
    std::thread::spawn(move || {
        for mut stream in old.incoming().flatten() {
            use std::io::{Read, Write};
            let _ = stream.read(&mut [0; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        }
    });
    let (code, out, err) = sg(&url, "token", "default/demo", &["status", "--check"]).await;
    assert_eq!((code, out.as_str()), (1, ""), "{err}");
    assert_eq!(err, "error: the server has no status to give: it is older than this sg, or the address is wrong\n");
}
