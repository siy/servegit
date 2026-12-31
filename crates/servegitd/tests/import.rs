//! `servegitd import` as an operator calls it: the binary, a stopped daemon, an empty repository.

use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn servegitd(data: &Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_servegitd"));
    c.env("SERVEGIT_DATA_DIR", data).env("SERVEGIT_HTTP_ADDR", "127.0.0.1:0").env("SERVEGIT_SSH_ADDR", "127.0.0.1:0");
    c
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn import_fills_an_empty_repository_while_the_daemon_is_stopped() {
    let tmp = tempfile::TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let source = tmp.path().join("source.git");
    let bare = data.join("repos/acme/app.git");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "--bare", "-b", "main"]);
    let tree = git(&source, &["mktree"]);
    let main = git(&source, &["commit-tree", &tree, "-m", "first"]);
    let pull = git(&source, &["commit-tree", &tree, "-p", &main, "-m", "of a pull request"]);
    for (name, oid) in [("refs/heads/main", &main), ("refs/heads/side/one", &pull), ("refs/tags/v1", &main), ("refs/pull/7/head", &pull)] {
        git(&source, &["update-ref", name, oid]);
    }
    let expected = format!("refs/archive/pull/7/head {pull}\nrefs/heads/main {main}\nrefs/heads/side/one {pull}\nrefs/tags/v1 {main}");
    let refs = || git(&bare, &["for-each-ref", "--format=%(refname) %(objectname)"]);
    let import = || -> Output { servegitd(&data).args(["import", "acme/app", "--approvals", "2"]).arg(&source).output().unwrap() };
    let error = |o: &Output| String::from_utf8_lossy(&o.stderr).to_string();
    assert!(error(&import()).contains("init-admin"));
    assert!(servegitd(&data).arg("init-admin").output().unwrap().status.success());

    // The daemon runs: refused, nothing is made.
    let mut daemon = servegitd(&data).arg("serve").stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !data.join("run/hooks.sock").exists() {
        assert!(Instant::now() < deadline && daemon.try_wait().unwrap().is_none(), "the daemon did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let refused = import();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    assert!(!refused.status.success());
    assert!(error(&refused).contains("stop servegitd"), "{}", error(&refused));
    assert!(!bare.exists());

    // Stopped: every branch and tag, and the pull request heads where no fetch brings them back as pull requests.
    let done = import();
    assert!(done.status.success(), "{}", error(&done));
    let made: serde_json::Value = serde_json::from_slice(&done.stdout).unwrap();
    let rule = serde_json::json!([{"path_glob": "**", "required_count": 2, "required_approvers": []}]);
    assert_eq!(made["config"]["approval_rules"], rule);
    assert_eq!(refs(), expected);

    // As a kill leaves it, some refs there and one locked: the next call completes it.
    git(&bare, &["update-ref", "-d", "refs/heads/side/one"]);
    std::fs::write(bare.join("packed-refs.lock"), "").unwrap();
    std::fs::write(bare.join("importing"), "").unwrap();
    let completed = import();
    assert!(completed.status.success(), "{}", error(&completed));
    assert_eq!(refs(), expected);

    // Once only: it is no way to move a branch.
    let next = git(&source, &["commit-tree", &tree, "-p", &main, "-m", "second"]);
    git(&source, &["update-ref", "refs/heads/main", &next]);
    let again = import();
    assert!(!again.status.success());
    assert!(error(&again).contains("has branches already"), "{}", error(&again));
    assert_eq!(git(&bare, &["rev-parse", "refs/heads/main"]), main);
}

/// The default branch is the one the source names, and it is protected. A source that names none is asked for it.
#[test]
fn import_takes_the_default_branch_of_the_source() {
    let tmp = tempfile::TempDir::new().unwrap();
    let data = tmp.path().join("data");
    let source = tmp.path().join("source.git");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "--bare", "-b", "trunk"]);
    let tree = git(&source, &["mktree"]);
    let first = git(&source, &["commit-tree", &tree, "-m", "first"]);
    for name in ["refs/heads/trunk", "refs/heads/main"] {
        git(&source, &["update-ref", name, &first]);
    }
    assert!(servegitd(&data).arg("init-admin").output().unwrap().status.success());
    let import = |name: &str, more: &[&str]| servegitd(&data).args(["import", name]).arg(&source).args(more).output().unwrap();
    let branch = |out: Output| {
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["default_branch"].as_str().unwrap().to_string()
    };
    assert_eq!(branch(import("acme/app", &[])), "trunk");
    assert_eq!(git(&data.join("repos/acme/app.git"), &["symbolic-ref", "HEAD"]), "refs/heads/trunk");
    assert_eq!(branch(import("acme/chosen", &["--default-branch", "main"])), "main");

    git(&source, &["symbolic-ref", "HEAD", "refs/heads/gone"]);
    for (name, more) in [("acme/none", vec![]), ("acme/wrong", vec!["--default-branch", "gone"])] {
        let refused = import(name, &more);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr).contains("--default-branch"), "{}", String::from_utf8_lossy(&refused.stderr));
        assert!(!data.join("repos").join(format!("{name}.git")).exists());
    }
}
