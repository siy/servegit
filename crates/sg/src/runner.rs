//! `sg runner add`: all that a new runner needs, in one folder that only its owner can read. `sg runner start` runs it.

#[cfg(target_os = "linux")]
mod install;
#[cfg(target_os = "linux")]
mod keeper;
#[cfg(target_os = "linux")]
mod start;

use super::*;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

/// Where `sg runner install` puts them.
pub const ACCESS: &str = "/etc/servegit-runner";
pub const PROGRAM: &str = "/usr/local/bin/sg";
pub const UNIT_FILE: &str = "/etc/systemd/system/servegit-runner@.service";

const PURPOSES: &str = "say what the runner is for: `--for queue` (builds of the merge queue) or `--for trials` (trials and \
    checks of pull requests); they are apart because whoever runs unlanded code must not hold a token whose word lets a change land";

/// `runner.toml`, beside key and token: what `sg runner start` need not be told again.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    server: Option<String>,
    git: Option<String>,
    repo: Option<String>,
    name: Option<String>,
}

#[cfg(target_os = "linux")]
impl Settings {
    /// Without the file, all of it has to be on the command line.
    fn read(folder: &Path) -> Result<Self, CliErr> {
        let file = folder.join("runner.toml");
        match std::fs::read_to_string(&file) {
            Ok(text) => toml::from_str(&text).map_err(|e| CliErr::usage(format!("{}: {e}", file.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(CliErr::usage(format!("{}: {e}", file.display()))),
        }
    }
}

/// All but `add`: they need no server at once, and no second thread may be there yet.
#[cfg(target_os = "linux")]
pub fn run(cmd: RunnerCmd, repo: Option<String>) -> Result<(), CliErr> {
    match cmd {
        RunnerCmd::Keep { limit, log, build_user, command } => {
            keeper::keep(std::time::Duration::from_secs(limit), &log, build_user.as_deref(), &command)
        }
        RunnerCmd::Install { folder, places, memory, command } => install::install(folder, places, memory, &command),
        RunnerCmd::Remove { now } => install::remove(now),
        RunnerCmd::Reach { server, git } => install::reach(&server, &git),
        start => start::start(start, repo),
    }
}

#[cfg(not(target_os = "linux"))]
pub fn run(_: RunnerCmd, _: Option<String>) -> Result<(), CliErr> {
    Err(CliErr::generic("a runner needs Linux; `sg runner add` works here, and its folder can be copied there"))
}

/// The key of the server, by a name of our own: so it holds whatever the address in `git` is.
const KNOWN_HOSTS: &str = "known_hosts";
const HOST_ALIAS: &str = "servegit";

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
            "Runner '{}' may claim {} of {}\nIn {folder}: runner.toml, key, key.pub, known_hosts, token\nOn the build machine, as root: sg runner install {folder} --places 1\n\
            Or without systemd: sg runner start {folder}. The --build-user must not be able to write to the home folder of its account; each build gets an empty one",
            self.name,
            kinds.join(", "),
            self.repo
        )
    }
}

/// Where a new runner fetches from, if the user does not say another address.
pub fn git_address(client: &Client, git: Option<String>) -> Option<String> {
    git.or_else(|| Some(format!("ssh://git@{}:2222", reqwest::Url::parse(&client.base_url).ok()?.host_str()?)))
}

pub async fn add(
    client: &Client,
    repo: Result<(String, String), CliErr>,
    name: &str,
    folder: &Path,
    purpose: Option<&str>,
    git: Option<String>,
) -> Result<Made, CliErr> {
    let kinds = match purpose {
        Some("queue") => vec![JobKind::QueueStage],
        Some("trials") => vec![JobKind::Trial, JobKind::PrCheck],
        _ => return Err(CliErr::usage(PURPOSES)),
    };
    let repo = repo?;
    let _: Repo = client.send(Method::GET, &format!("/api/v1/repos/{}/{}", repo.0, repo.1), None::<&()>).await?;
    let host_key: SshHostKey = client.send(Method::GET, "/api/v1/ssh-host-key", None::<&()>).await?;
    let settings = Settings {
        server: Some(client.base_url.clone()),
        git: git_address(client, git),
        repo: Some(format!("{}/{}", repo.0, repo.1)),
        name: Some(name.into()),
    };
    let made = std::fs::DirBuilder::new().mode(0o700).create(folder);
    made.map_err(|e| CliErr::usage(format!("the folder {} has to be a new one: {e}", folder.display())))?;
    let filled = fill(client, &repo, name, folder, &kinds, &settings, &host_key).await;
    if filled.is_err() {
        // It was made above; without a token it is of no use, and it would stand in the way of the next try.
        let _ = std::fs::remove_dir_all(folder);
    }
    filled?;
    Ok(Made { name: name.into(), repo: format!("{}/{}", repo.0, repo.1), kinds, folder: folder.into() })
}

async fn fill(
    client: &Client,
    repo: &(String, String),
    name: &str,
    folder: &Path,
    kinds: &[JobKind],
    settings: &Settings,
    host_key: &SshHostKey,
) -> Result<(), CliErr> {
    let failed = |e: std::io::Error| CliErr::generic(format!("{}: {e}", folder.display()));
    let write = |file: &str, text: &str| {
        let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(folder.join(file));
        made.and_then(|mut f| f.write_all(text.as_bytes())).map_err(failed)
    };
    write("runner.toml", &toml::to_string(settings).map_err(|e| CliErr::generic(e.to_string()))?)?;
    write(KNOWN_HOSTS, &format!("{HOST_ALIAS} {}\n", host_key.public_key))?;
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
