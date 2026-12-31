//! `sg runner add`: all that a new runner needs, in one folder that only its owner can read.

use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

/// The runner itself, so that a machine with `sg` needs no copy of the source.
const SCRIPT: &str = include_str!("../../../runner/servegit-runner.py");

const PURPOSES: &str = "say what the runner is for: `--for queue` (builds of the merge queue) or `--for trials` (trials and \
    checks of pull requests); they are apart because whoever runs unlanded code must not hold a token whose word lets a change land";

#[derive(Serialize)]
pub struct Made {
    name: String,
    repo: String,
    kinds: Vec<JobKind>,
    folder: PathBuf,
}

impl Made {
    pub fn text(&self) -> String {
        let kinds: Vec<&str> = self.kinds.iter().map(|k| k.as_str()).collect();
        let folder = self.folder.display();
        format!(
            "Runner '{}' may claim {} of {}\nIn {folder}: servegit-runner.py, key, key.pub, token",
            self.name,
            kinds.join(", "),
            self.repo
        )
    }
}

pub async fn add(
    client: &Client,
    repo: Result<(String, String), CliErr>,
    name: &str,
    folder: &Path,
    purpose: Option<&str>,
) -> Result<Made, CliErr> {
    let kinds = match purpose {
        Some("queue") => vec![JobKind::QueueStage],
        Some("trials") => vec![JobKind::Trial, JobKind::PrCheck],
        _ => return Err(CliErr::usage(PURPOSES)),
    };
    let repo = repo?;
    let _: Repo = client.send(Method::GET, &format!("/api/v1/repos/{}/{}", repo.0, repo.1), None::<&()>).await?;
    let made = std::fs::DirBuilder::new().mode(0o700).create(folder);
    made.map_err(|e| CliErr::usage(format!("the folder {} has to be a new one: {e}", folder.display())))?;
    let filled = fill(client, &repo, name, folder, &kinds).await;
    if filled.is_err() {
        // It was made above; without a token it is of no use, and it would stand in the way of the next try.
        let _ = std::fs::remove_dir_all(folder);
    }
    filled?;
    Ok(Made { name: name.into(), repo: format!("{}/{}", repo.0, repo.1), kinds, folder: folder.into() })
}

async fn fill(client: &Client, repo: &(String, String), name: &str, folder: &Path, kinds: &[JobKind]) -> Result<(), CliErr> {
    let failed = |e: std::io::Error| CliErr::generic(format!("{}: {e}", folder.display()));
    let write = |file: &str, text: &str| {
        let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(folder.join(file));
        made.and_then(|mut f| f.write_all(text.as_bytes())).map_err(failed)
    };
    write("servegit-runner.py", SCRIPT)?;
    let key = folder.join("key");
    let keygen = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", name, "-f"]).arg(&key).output();
    let keygen = keygen.map_err(|e| CliErr::generic(format!("ssh-keygen: {e}")))?;
    if !keygen.status.success() {
        return Err(CliErr::generic(format!("ssh-keygen: {}", String::from_utf8_lossy(&keygen.stderr).trim())));
    }
    let public = folder.join("key.pub");
    std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o600)).map_err(failed)?;

    let new = CreatePrincipalRequest { name: name.into(), kind: PrincipalKind::Service, is_admin: false };
    let _: Principal = client.send(Method::POST, "/api/v1/principals", Some(&new)).await?;
    client.step("key").add_key(name, name.into(), read_key(&public)?).await?;
    client.step("role").set_role(repo, name, RepoRole::CiWorker).await?;
    let new = CreateTokenRequest {
        name: name.into(),
        scopes: vec![TokenScope::CiWorker],
        expires_in_secs: None,
        kinds: Some(kinds.to_vec()),
    };
    let path = format!("/api/v1/principals/{name}/tokens");
    let token: CreatedToken = client.step("token").send(Method::POST, &path, Some(&new)).await?;
    write("token", &token.token)
}
