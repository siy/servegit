//! The archive's fingerprint: over the tips of the default branches, as they are in that archive.

use super::*;

struct Answer {
    status: StatusCode,
    etag: String,
    tips: String,
    body: Vec<u8>,
}

async fn asked(url: &str, token: &str, unless: Option<&str>) -> Answer {
    let mut request = Client::new().post(format!("{url}/api/v1/backup")).bearer_auth(token);
    if let Some(etag) = unless {
        request = request.header("If-None-Match", etag);
    }
    let response = request.send().await.unwrap();
    let header = |name: &str| response.headers().get(name).map_or("", |v| v.to_str().unwrap()).to_string();
    let (status, etag, tips) = (response.status(), header("etag"), header("servegit-tips"));
    Answer { status, etag, tips, body: response.bytes().await.unwrap().to_vec() }
}

impl TestHarness {
    async fn backup(&self, unless: Option<&str>) -> Answer {
        asked(&self.base_url, &self.admin_token, unless).await
    }

    /// As a landing does: the default branch of `demo` goes on.
    fn move_main(&self, to: &str) {
        let repo = self.server.state.repo_path("default", "demo");
        let out = Command::new("git").arg("--git-dir").arg(repo).args(["update-ref", "refs/heads/main", to]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_archive_is_made_only_when_a_default_branch_is_another_one() {
    let h = TestHarness::start().await;
    let none = h.backup(None).await;
    assert!(none.status == StatusCode::OK && none.etag.len() > 10 && none.tips.is_empty() && !none.body.is_empty());
    let same = h.backup(Some(&none.etag)).await;
    assert_eq!((same.status, &same.etag, same.body.len()), (StatusCode::NOT_MODIFIED, &none.etag, 0));

    h.create_repo("bare", None).await;
    let empty = h.backup(Some(&none.etag)).await;
    assert_eq!((empty.status, empty.tips.as_str()), (StatusCode::OK, "default/bare=-"));
    assert_ne!(empty.etag, none.etag);

    let [a] = h.demo(RepoConfig::default(), ["a"]).await;
    let main = rev(&a.dir, "origin/main");
    let full = h.backup(Some(&empty.etag)).await;
    assert_eq!((full.status, full.tips.as_str()), (StatusCode::OK, format!("default/bare=- default/demo={main}").as_str()));

    // Another branch is not a landing.
    let next = a.branch("next", "f", "x");
    let same = h.backup(Some(&full.etag)).await;
    assert_eq!((same.status, same.tips), (StatusCode::NOT_MODIFIED, full.tips.clone()));

    h.move_main(&next);
    let landed = h.backup(Some(&full.etag)).await;
    assert_eq!(landed.status, StatusCode::OK);
    assert!(landed.etag != full.etag && landed.tips.ends_with(&next), "{}", landed.tips);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_fingerprint_is_the_one_of_the_archive_not_of_the_question() {
    let h = TestHarness::start().await;
    let [a] = h.demo(RepoConfig::default(), ["a"]).await;
    let next = a.branch("next", "f", "x");
    // The snapshot waits for running work to end; the landing happens in that time.
    let busy = h.server.state.gate.clone().read_owned().await;
    let (url, token) = (h.base_url.clone(), h.admin_token.clone());
    let pending = tokio::spawn(async move { asked(&url, &token, Some("\"old\"")).await });
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(!pending.is_finished());
    h.move_main(&next);
    drop(busy);
    let made = pending.await.unwrap();
    assert_eq!(made.tips, format!("default/demo={next}"));
    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("a.tar"), &made.body).unwrap();
    assert!(Command::new("tar").arg("-xf").arg(tmp.path().join("a.tar")).arg("-C").arg(tmp.path()).status().unwrap().success());
    assert_eq!(rev(&tmp.path().join("repos/default/demo.git"), "refs/heads/main"), next);
    assert_eq!(h.backup(Some(&made.etag)).await.status, StatusCode::NOT_MODIFIED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_who_may_take_an_archive_is_told_whether_there_is_anything_new() {
    let h = TestHarness::start().await;
    let etag = h.backup(None).await.etag;
    let reader = h.create_principal_with_token("reader", PrincipalKind::Agent, vec![TokenScope::RepoRead]).await;
    let keeper = h.create_principal_with_token("keeper", PrincipalKind::Service, vec![TokenScope::Backup]).await;
    let refused = asked(&h.base_url, &reader, Some(&etag)).await;
    assert_eq!((refused.status, refused.etag.as_str(), refused.tips.as_str()), (StatusCode::FORBIDDEN, "", ""));
    assert_eq!(asked(&h.base_url, &keeper, Some(&etag)).await.status, StatusCode::NOT_MODIFIED);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_default_branch_which_cannot_be_read_is_not_one_which_is_not_there() {
    let h = TestHarness::start().await;
    let [_a] = h.demo(RepoConfig::default(), ["a"]).await;
    let whole = h.backup(None).await;
    let main = h.server.state.repo_path("default", "demo").join("refs/heads/main");
    // No commit id at all, and one of a commit which is not there.
    for broken in ["rubbish\n".to_string(), format!("{}\n", "1".repeat(40))] {
        std::fs::write(&main, broken).unwrap();
        for unless in [Some(whole.etag.as_str()), None] {
            let answer = h.backup(unless).await;
            assert_eq!((answer.status, answer.tips.as_str()), (StatusCode::INTERNAL_SERVER_ERROR, ""), "{unless:?}");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_log_of_a_job_is_only_for_who_may_read_the_repository() {
    let h = TestHarness::start().await;
    h.create_repo("demo", None).await;
    let keeper = h.create_principal_with_token("keeper", PrincipalKind::Service, vec![TokenScope::Backup]).await;
    let (status, said) = h.call("GET", "repos/default/demo/jobs/1/log", &keeper, json!({})).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{said}");
}
