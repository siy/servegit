use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

/// The name of `ServerConfig::restored_path`.
pub const RESTORED: &str = "restored";

/// Where a mirror is. The address may hold a password, so nothing prints it.
#[derive(Clone, Deserialize)]
pub struct MirrorAddress(pub(crate) String);

impl fmt::Debug for MirrorAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("(hidden)")
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_data_dir")]
    pub data_dir: PathBuf,
    #[serde(default = "default_http_addr")]
    pub http_addr: String,
    #[serde(default = "default_ssh_addr")]
    pub ssh_addr: String,
    #[serde(default = "default_org")]
    pub default_org: String,
    #[serde(default = "default_reconcile_interval_secs")]
    pub reconcile_interval_secs: u64,
    #[serde(default = "default_max_refs_per_push")]
    pub max_refs_per_push: usize,
    #[serde(default = "default_max_push_bytes")]
    pub max_push_bytes: u64,
    #[serde(default = "default_git_timeout_secs")]
    pub git_timeout_secs: u64,
    #[serde(default = "default_idempotency_ttl_secs")]
    pub idempotency_ttl_secs: u64,
    #[serde(default)]
    pub hook_binary: Option<PathBuf>,
    /// The hour of the day, UTC, in which the repositories are repacked.
    #[serde(default = "default_repack_hour_utc")]
    pub repack_hour_utc: u8,
    /// `"<org>/<name>" = "<address>"`: the branches and tags of this repository are kept the same there.
    #[serde(default)]
    pub mirrors: BTreeMap<String, MirrorAddress>,
}

fn default_data_dir() -> PathBuf {
    PathBuf::from("./servegit-data")
}
fn default_http_addr() -> String {
    "127.0.0.1:8080".to_string()
}
fn default_ssh_addr() -> String {
    "127.0.0.1:2222".to_string()
}
fn default_org() -> String {
    "default".to_string()
}
fn default_reconcile_interval_secs() -> u64 {
    15
}
fn default_max_refs_per_push() -> usize {
    256
}
fn default_max_push_bytes() -> u64 {
    104_857_600 // 100 MiB
}
fn default_git_timeout_secs() -> u64 {
    60
}
fn default_idempotency_ttl_secs() -> u64 {
    86_400
}
fn default_repack_hour_utc() -> u8 {
    3
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            http_addr: default_http_addr(),
            ssh_addr: default_ssh_addr(),
            default_org: default_org(),
            reconcile_interval_secs: default_reconcile_interval_secs(),
            max_refs_per_push: default_max_refs_per_push(),
            max_push_bytes: default_max_push_bytes(),
            git_timeout_secs: default_git_timeout_secs(),
            idempotency_ttl_secs: default_idempotency_ttl_secs(),
            hook_binary: None,
            repack_hour_utc: default_repack_hour_utc(),
            mirrors: BTreeMap::new(),
        }
    }
}

impl ServerConfig {
    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        let mut cfg = if let Some(p) = path {
            let content =
                std::fs::read_to_string(p).map_err(|e| format!("failed to read config: {e}"))?;
            // Only the line: what the parser says can hold the text, and the text a mirror's password.
            toml::from_str(&content).map_err(|e: toml::de::Error| {
                let line = content[..e.span().map_or(0, |s| s.start)].matches('\n').count() + 1;
                format!("invalid config toml in or after line {line}")
            })?
        } else {
            Self::default()
        };

        if let Ok(v) = std::env::var("SERVEGIT_DATA_DIR") {
            cfg.data_dir = PathBuf::from(v);
        }
        if let Ok(v) = std::env::var("SERVEGIT_HTTP_ADDR") {
            cfg.http_addr = v;
        }
        if let Ok(v) = std::env::var("SERVEGIT_SSH_ADDR") {
            cfg.ssh_addr = v;
        }
        if let Ok(v) = std::env::var("SERVEGIT_DEFAULT_ORG") {
            cfg.default_org = v;
        }
        servegit_core::validate_slug(&cfg.default_org)
            .map_err(|e| format!("invalid default_org: {e}"))?;
        if cfg.repack_hour_utc > 23 {
            return Err("repack_hour_utc is an hour from 0 to 23".into());
        }
        for (repo, address) in &cfg.mirrors {
            let named = repo.split_once('/').is_some_and(|(org, name)| {
                servegit_core::validate_slug(org).is_ok() && servegit_core::validate_slug(name).is_ok()
            });
            if !named || address.0.is_empty() {
                return Err("mirrors: every line is \"<org>/<name>\" = \"<address>\"".into());
            }
        }
        Ok(cfg)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("servegit.db")
    }

    pub fn repos_dir(&self) -> PathBuf {
        self.data_dir.join("repos")
    }

    pub fn repo_path(&self, org: &str, repo: &str) -> PathBuf {
        self.repos_dir().join(org).join(format!("{repo}.git"))
    }

    pub fn hooks_dir(&self) -> PathBuf {
        self.data_dir.join("hooks")
    }

    pub fn run_dir(&self) -> PathBuf {
        self.data_dir.join("run")
    }

    pub fn hook_socket_path(&self) -> PathBuf {
        self.run_dir().join("hooks.sock")
    }

    pub fn ssh_host_key_path(&self) -> PathBuf {
        self.data_dir.join("ssh_host_ed25519_key")
    }

    pub fn backup_tmp_dir(&self) -> PathBuf {
        self.data_dir.join("backup.tmp")
    }

    /// There since this folder came from a backup. While it is, no mirror is pushed.
    pub fn restored_path(&self) -> PathBuf {
        self.data_dir.join(RESTORED)
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_dir.join("logs")
    }

    pub fn job_log_path(&self, job_id: i64) -> PathBuf {
        self.logs_dir().join(format!("{job_id}.log"))
    }

    pub fn pid_lock_path(&self) -> PathBuf {
        self.data_dir.join("servegitd.pid.lock")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_address_of_a_mirror_is_in_no_message() {
        let load = |text: &str| {
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), text).unwrap();
            ServerConfig::load(Some(file.path()))
        };
        let cfg = load("[mirrors]\n\"a/b\" = \"https://u:secret@h/x\"\n").unwrap();
        assert_eq!(cfg.mirrors["a/b"].0, "https://u:secret@h/x");
        assert!(!format!("{cfg:?}").contains("secret"));
        for broken in [
            "[mirrors]\n\"a/b\" = \"https://u:secret@h/x\n",
            "[mirrors]\n\"a/b\" = \"https://u:secret@h/x\" x\n",
            "[mirrors]\n\"a/b\" = [\"https://u:secret@h/x\"]\n",
            "mirrors = \"https://u:secret@h/x\"\n",
            "[mirrors]\n\"https://u:secret@h/x\" = \"a/b\"\n",
        ] {
            let why = load(broken).unwrap_err();
            assert!(!why.contains("secret"), "{why}");
        }
    }
}
