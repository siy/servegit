use clap::{Parser, Subcommand};
use servegit_core::{CreatePrincipalRequest, CreateTokenRequest, PrincipalKind, TokenScope};
use servegitd::config::ServerConfig;
use servegitd::db::Db;
use servegitd::service::AppState;
use std::path::{Path, PathBuf};
use tokio::signal::unix::{SignalKind, signal};

#[derive(Parser)]
#[command(name = "servegitd", version = servegit_core::VERSION, about = "Headless agent-first Git server")]
struct Cli {
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the HTTP + SSH daemon.
    Serve,
    /// Bootstrap an initial admin principal and mint an admin API token.
    InitAdmin {
        #[arg(long, default_value = "admin")]
        name: String,
    },
    /// Fill an empty repository (created if it does not exist) from a bare repository on this machine. Only while the daemon is stopped.
    Import {
        /// `<org>/<name>`
        repo: String,
        source: PathBuf,
        /// So many approvals every pull request needs, in place of any approval rules there are [default: they stay as they are]
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
        approvals: Option<u32>,
        /// Where the queue lands [default: the branch the HEAD of the source names]
        #[arg(long)]
        default_branch: Option<String>,
    },
    /// Backup while the daemon is stopped (`sg backup` while it runs), restore, and restore-test.
    Backup {
        #[command(subcommand)]
        cmd: BackupCmd,
    },
    /// Internal Git hook dispatcher.
    Hook {
        #[command(subcommand)]
        hook: HookCmd,
    },
}

#[derive(Subcommand)]
enum BackupCmd {
    Create {
        #[arg(long)]
        output: PathBuf,
    },
    Restore {
        #[arg(long)]
        archive: PathBuf,
        #[arg(long)]
        target_dir: PathBuf,
    },
    Verify {
        #[arg(long)]
        archive: PathBuf,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    PreReceive,
}

fn main() {
    // Fast-path symlink dispatch when invoked directly by Git as `pre-receive`.
    if let Some(arg0) = std::env::args().next() {
        let base = Path::new(&arg0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        if base == "pre-receive" {
            std::process::exit(servegitd::hook::run_pre_receive_client());
        }
    }

    let cli = Cli::parse();
    if let Commands::Hook {
        hook: HookCmd::PreReceive,
    } = cli.command
    {
        std::process::exit(servegitd::hook::run_pre_receive_client());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let cfg = match ServerConfig::load(cli.config.as_deref()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };

    let rt = tokio::runtime::Runtime::new().expect("failed creating tokio runtime");
    let res: Result<(), String> = rt.block_on(async move {
        match cli.command {
            Commands::Serve => {
                let server = servegitd::start_server(cfg)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut term = signal(SignalKind::terminate()).map_err(|e| e.to_string())?;
                tokio::select! {
                    _ = term.recv() => {}
                    _ = tokio::signal::ctrl_c() => {}
                }
                tracing::info!("stopping servegitd");
                server.shutdown().await;
                Ok(())
            }
            Commands::InitAdmin { name } => {
                servegitd::own_data_dir(&cfg.data_dir).map_err(|e| e.to_string())?;
                let db = Db::open(&cfg.db_path(), &cfg.default_org).map_err(|e| e.to_string())?;
                let state = AppState::new(cfg, db);
                let principal = match state.get_principal_by_name(&name) {
                    Ok(p) => {
                        if !p.is_admin {
                            return Err(format!(
                                "principal '{name}' already exists and is not an admin"
                            ));
                        }
                        p
                    }
                    Err(e) if e.code == servegit_core::ErrorCode::NotFound => state
                        .create_principal(
                            None,
                            CreatePrincipalRequest {
                                name: name.clone(),
                                kind: PrincipalKind::User,
                                is_admin: true,
                            },
                        )
                        .map_err(|e| e.to_string())?,
                    Err(e) => return Err(e.to_string()),
                };
                let token = state
                    .create_api_token(
                        Some(principal.id),
                        &principal.name,
                        CreateTokenRequest {
                            name: "bootstrap-admin".into(),
                            scopes: vec![TokenScope::Admin],
                            expires_in_secs: None,
                            kinds: None,
                        },
                    )
                    .map_err(|e| e.to_string())?;
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "principal": principal,
                        "token": token.token,
                    }))
                    .unwrap()
                );
                Ok(())
            }
            Commands::Import { repo, source, approvals, default_branch } => {
                let (org, name) = repo.split_once('/').ok_or("the repository is named <org>/<name>")?;
                servegitd::own_data_dir(&cfg.data_dir).map_err(|e| e.to_string())?;
                let _lock = servegitd::git::acquire_instance_lock(&cfg.pid_lock_path())
                    .map_err(|e| format!("{e} (stop servegitd before an import)"))?;
                let db = Db::open(&cfg.db_path(), &cfg.default_org).map_err(|e| e.to_string())?;
                let state = AppState::new(cfg, db);
                let repo = state.import_repo(org, name, &source, approvals, default_branch).await.map_err(|e| e.to_string())?;
                println!("{}", serde_json::to_string_pretty(&repo).unwrap());
                Ok(())
            }
            Commands::Backup { cmd } => match cmd {
                BackupCmd::Create { output } => {
                    // Acquire instance lock so offline backup never races with a live servegitd daemon (H6).
                    servegitd::own_data_dir(&cfg.data_dir).map_err(|e| e.to_string())?;
                    let _lock = servegitd::git::acquire_instance_lock(&cfg.pid_lock_path())
                        .map_err(|e| format!("{e} (use `sg backup` while servegitd runs)"))?;
                    let db = Db::open(&cfg.db_path(), &cfg.default_org)
                        .map_err(|e| e.to_string())?;
                    let state = AppState::new(cfg, db);
                    let manifest = servegitd::backup::create_backup(&state, &output)
                        .await
                        .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&manifest).unwrap());
                    Ok(())
                }
                BackupCmd::Restore {
                    archive,
                    target_dir,
                } => {
                    let manifest = servegitd::backup::restore_backup(&archive, &target_dir)
                    .await
                    .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&manifest).unwrap());
                    Ok(())
                }
                BackupCmd::Verify { archive } => {
                    let res = servegitd::backup::verify_backup_restore_test(
                        &archive,
                        cfg.git_timeout_secs,
                    )
                    .await
                    .map_err(|e| e.to_string())?;
                    println!("{}", serde_json::to_string_pretty(&res).unwrap());
                    if !res.ok {
                        return Err("backup verification failed".into());
                    }
                    Ok(())
                }
            },
            Commands::Hook { .. } => unreachable!(),
        }
    });

    // Drops what still runs, and with it kills its git processes: the next start needs them gone.
    rt.shutdown_timeout(std::time::Duration::from_secs(2));

    if let Err(e) = res {
        eprintln!("servegitd error: {e}");
        std::process::exit(1);
    }
}
