//! `sg server`: a build machine in and out with one line, over ssh and with the user's own login there. What has to be
//! done on the machine `sg runner install` and `sg runner remove` do; here is only the way to them.

use crate::runner::{self, ACCESS, PROGRAM, UNIT_FILE};
use crate::*;
use std::process::Stdio;
use tokio::signal::unix::{Signal, SignalKind, signal};

/// Of the script that installs: the access has not reached its place.
const NOT_THERE: i32 = 99;
/// What ssh says when it was ssh itself that failed.
const NO_SSH: i32 = 255;
/// A machine that hangs is one that is gone, also when it still takes the connection.
const PATIENCE: [&str; 4] = ["-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15"];
/// For the shell there: is this machine a builder? Everybody can see both. The folder alone can be somebody else's.
fn is_builder() -> String {
    format!("[ -e {ACCESS} ] && [ -e {UNIT_FILE} ]")
}

pub struct Setup {
    pub places: u16,
    pub memory: u16,
    pub purpose: String,
    pub at: runner::At,
    pub program: Option<PathBuf>,
    pub command: Vec<String>,
}

pub async fn add(client: &Client, repo: Result<(String, String), CliErr>, host: &str, setup: Setup) -> Result<(), CliErr> {
    let repo = repo?;
    name_of(host)?;
    // From here on ^C ends the ssh that runs, and not this program: whatever was made has to go again.
    let mut stop = signal(SignalKind::interrupt()).map_err(|e| CliErr::generic(e.to_string()))?;
    let program = setup.program.map_or_else(std::env::current_exe, Ok).map_err(|e| CliErr::generic(e.to_string()))?;
    let (folder, has_access) = send_program(host, &program)?;
    let sent = match has_access {
        true => {
            println!("{host} is a builder already and keeps its repository, its kind of jobs and its addresses: to change those, retire it first");
            Ok(None)
        }
        false => match reaches(host, &folder, &setup.at) {
            Ok(()) => send_access(client, repo, host, &folder, &setup.purpose, setup.at, &mut stop).await.map(Some),
            Err(e) => Err(e),
        },
    };
    let made = sent.inspect_err(|_| {
        let _ = ssh(host).arg(format!("rm -rf {}", word(&folder))).status();
    })?;

    let words: Vec<String> = setup.command.iter().map(|text| word(text)).collect();
    let end = there(host, &format!(
        "trap 'end=$?; cd /; rm -rf \"$d\"; {} || end={NOT_THERE}; exit $end' EXIT; trap 'exit 1' HUP INT TERM
        d={folder}; cd \"$d\" && $S ./sg runner install {access} --places {} --memory {} -- {}",
        is_builder(),
        setup.places,
        setup.memory,
        words.join(" "),
        folder = word(&folder),
        access = if made.is_some() { "access" } else { "" },
    ))?;
    // Has it still begun there? If not, the access lies there for nobody.
    let look = || ssh(host).arg(format!("rm -rf {}; {}", word(&folder), is_builder())).status().ok()?.code();
    let end = if end == NO_SSH && made.is_some() && look() == Some(1) { NOT_THERE } else { end };
    match (end, made) {
        (0, _) => {
            println!("Out again: sg server retire {host}");
            Ok(())
        }
        (NOT_THERE, Some(name)) => {
            disable(client, &name).await?;
            Err(CliErr::generic(format!("{host} is no builder, and its login {name} is void. Then type the same line again")))
        }
        (NO_SSH, _) => Err(CliErr::generic(format!(
            "the connection to {host} has ended. Type the same line again; or sg server retire --now {host} makes its login void"
        ))),
        _ => Err(CliErr::generic(format!("{host} is not ready, see above. Then type the same line again"))),
    }
}

/// Puts `sg` into a new folder there. Says which, and whether the machine is a builder already.
fn send_program(host: &str, program: &std::path::Path) -> Result<(String, bool), CliErr> {
    let failed = |e: std::io::Error| CliErr::usage(format!("{}: {e}", program.display()));
    let script = format!(
        r#"umask 077; d=$(mktemp -d "$HOME/servegit.XXXXXX") && cat > "$d/sg" && chmod 700 "$d/sg" || exit 1
        "$d/sg" --version > /dev/null || {{ rm -rf "$d"; exit {NOT_THERE}; }}
        if {}; then echo "old $d"; else echo "new $d"; fi"#,
        is_builder()
    );
    let file = std::fs::File::open(program).map_err(failed)?;
    let out = ssh(host).arg(script).stdin(file).stderr(Stdio::inherit()).output().map_err(no_ssh)?;
    let said = String::from_utf8_lossy(&out.stdout);
    match (out.status.code(), said.lines().last().and_then(|line| line.split_once(' '))) {
        (Some(0), Some((state, folder))) => Ok((folder.into(), state == "old")),
        (Some(NOT_THERE), _) => Err(CliErr::usage(format!(
            "{} does not run on {host}. Name the program for Linux on its processor: --program FILE", program.display()
        ))),
        _ => Err(CliErr::generic(format!("{host} cannot be reached with ssh, or has no room in the home folder"))),
    }
}

/// Asked from there, before anything is installed or a login made: an address that is right here may be wrong there.
fn reaches(host: &str, folder: &str, at: &runner::At) -> Result<(), CliErr> {
    let ask = format!("{}/sg runner reach {} {}", word(folder), word(&at.server), word(&at.git));
    let out = ssh(host).arg(ask).output().map_err(no_ssh)?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.trim();
    Err(CliErr::generic(format!(
        "{host} does not reach the server. {}\nNothing is installed there, and no login made. Say addresses that are right \
        from there: sg --url URL server add ... --git URL, or --ssh HOST:PORT if only the SSH port can be reached. 127.0.0.1 is right only on the machine of the server itself",
        said.strip_prefix("error: ").unwrap_or(said)
    )))
}

/// Makes the login of the machine and copies it there; no copy stays here. Says its name.
async fn send_access(
    client: &Client,
    repo: (String, String),
    host: &str,
    folder: &str,
    purpose: &str,
    at: runner::At,
    stop: &mut Signal,
) -> Result<String, CliErr> {
    let here = std::env::temp_dir().join(format!("servegit-access-{}", std::process::id()));
    let name = make_access(client, repo, &name_of(host)?, &here, purpose, at).await?;
    let copied = Command::new("scp").args(PATIENCE).arg("-qrp").arg(&here).arg(format!("{host}:{folder}/access")).status();
    let _ = std::fs::remove_dir_all(&here);
    let stopped = tokio::time::timeout(std::time::Duration::ZERO, stop.recv()).await.is_ok();
    if copied.is_ok_and(|end| end.success()) && !stopped {
        return Ok(name);
    }
    disable(client, &name).await?;
    Err(CliErr::generic(format!("{} so its login {name} is void", if stopped { "stopped," } else { "scp to the machine failed," })))
}

/// A login is never taken up again: a machine that was out before gets a new one, with the next number.
async fn make_access(
    client: &Client,
    repo: (String, String),
    first: &str,
    here: &std::path::Path,
    purpose: &str,
    at: runner::At,
) -> Result<String, CliErr> {
    for number in 1.. {
        let name = if number == 1 { first.to_string() } else { format!("{first}_{number}") };
        match runner::add(&client.step(&name), Ok(repo.clone()), &name, here, Some(purpose), at.clone()).await {
            Err(e) if number < 100 && e.envelope.as_ref().is_some_and(|e| e.error.code == ErrorCode::Conflict) => {}
            made => return made.map(|_| name),
        }
    }
    unreachable!("the hundredth returns")
}

pub async fn retire(client: &Client, host: &str, now: bool) -> Result<(), CliErr> {
    let machine = name_of(host)?;
    let end = there(host, &format!(
        "[ -x {PROGRAM} ] || {{ {} && {{ echo 'There is no {PROGRAM} to take the runner away; sg server add brings one'; exit 1; }}
        echo 'There is no {PROGRAM}, so no runner to take away'; exit 0; }}
        $S {PROGRAM} runner remove{}",
        is_builder(),
        if now { " --now" } else { "" }
    ))?;
    match end {
        0 => {}
        NO_SSH if now => println!("{host} cannot be reached: nothing is taken away there"),
        NO_SSH => {
            return Err(CliErr::generic(format!(
                "{host} cannot be reached with ssh. If it does not come back: sg server retire --now {host}"
            )));
        }
        _ => return Err(CliErr::generic(format!("{host} still is a builder, see above. Then type the same line again"))),
    }
    let mut void = Vec::new();
    for server in builders(client).await?.into_iter().filter(|name| is_of(name, &machine)) {
        disable(client, &server).await?;
        void.push(server);
    }
    match void.is_empty() {
        true => println!("{host} is out. The server has no valid login of this name; sg server list shows all"),
        false => println!("{host} is out, and the server lets it in no more: disabled {}", void.join(", ")),
    }
    Ok(())
}

/// Pauses every valid builder login of the machine, or lets them work again. Only the server is told: no ssh.
pub async fn pause(client: &Client, host: &str, paused: bool) -> Result<(), CliErr> {
    let machine = name_of(host)?;
    let names: Vec<String> = builders(client).await?.into_iter().filter(|name| is_of(name, &machine)).collect();
    if names.is_empty() {
        return Err(CliErr::not_found(format!("{host}: the server has no valid builder login of this name; sg server list shows all")));
    }
    let what = if paused { "pause" } else { "resume" };
    for name in &names {
        let path = format!("/api/v1/principals/{name}/{what}");
        client.step(&format!("{what} {name}")).send::<Value>(Method::POST, &path, None::<&()>).await?;
    }
    let names = names.join(", ");
    match paused {
        true => println!("{host} takes no new build, what it builds goes on to its verdict: paused {names}. Back to work: sg server resume {host}"),
        false => println!("{host} takes builds again: resumed {names}"),
    }
    Ok(())
}

#[derive(Serialize)]
pub struct Server {
    name: String,
    kinds: Vec<JobKind>,
    /// The numbers of the jobs that it builds now, in the repository of -R.
    building: Vec<i64>,
    /// Right to the minute.
    last_heard: Option<i64>,
    /// It is given no new job.
    paused: bool,
}

impl Server {
    pub fn text(&self) -> String {
        let kinds: Vec<&str> = self.kinds.iter().map(|kind| kind.as_str()).collect();
        let jobs: Vec<String> = self.building.iter().map(|id| format!("#{id}")).collect();
        format!(
            "{}\ttakes {}\tbuilds {}\tlast heard {}{}",
            self.name,
            kinds.join(","),
            if jobs.is_empty() { "nothing".into() } else { jobs.join(" ") },
            self.last_heard.map_or("never".into(), ago),
            if self.paused { "\tpaused" } else { "" }
        )
    }
}

pub async fn list(client: &Client, repo: Result<(String, String), CliErr>) -> Result<Vec<Server>, CliErr> {
    let (org, repo) = repo?;
    let path = format!("/api/v1/repos/{org}/{repo}/jobs?state=running&limit=200");
    let jobs: Vec<Job> = client.send(Method::GET, &path, None::<&()>).await?;
    let mut servers: Vec<Server> = Vec::new();
    for token in builder_tokens(client).await? {
        let building = jobs.iter().filter(|job| job.worker_id.as_deref().is_some_and(|place| is_place_of(place, &token.principal)));
        servers.push(Server {
            building: building.map(|job| job.id).collect(),
            name: token.principal,
            kinds: token.kinds,
            last_heard: token.last_used_at,
            paused: token.principal_paused_at.is_some(),
        });
    }
    Ok(servers)
}

/// The valid tokens that carry `ci:worker` (matches `tokens::builders_for` and `status::builders`).
async fn builder_tokens(client: &Client) -> Result<Vec<ApiToken>, CliErr> {
    let mut tokens: Vec<ApiToken> = client.send(Method::GET, "/api/v1/tokens", None::<&()>).await?;
    tokens.retain(|t| {
        t.scopes.contains(&TokenScope::CiWorker)
            && t.revoked_at.is_none()
            && t.principal_disabled_at.is_none()
    });
    Ok(tokens)
}

async fn builders(client: &Client) -> Result<std::collections::BTreeSet<String>, CliErr> {
    Ok(builder_tokens(client).await?.into_iter().map(|token| token.principal).collect())
}

async fn disable(client: &Client, name: &str) -> Result<(), CliErr> {
    let path = format!("/api/v1/principals/{name}/disable");
    client.step(&format!("disable {name}")).send::<Value>(Method::POST, &path, None::<&()>).await.map(|_| ())
}

fn name_of(host: &str) -> Result<String, CliErr> {
    let name = host.rsplit('@').next().unwrap_or_default().to_lowercase();
    match name.contains('_') {
        false => Ok(name),
        true => Err(CliErr::usage(format!("{name}: _ stands before the number of a further login, HOST_2. Give the machine a name without it, say in ~/.ssh/config"))),
    }
}

/// `HOST`, or `HOST_2` and so on: no name of a machine has a `_`, see above.
fn is_of(name: &str, host: &str) -> bool {
    let rest = name.strip_prefix(host);
    rest.is_some_and(|rest| rest.is_empty() || rest.strip_prefix('_').is_some_and(|number| number.parse::<u16>().is_ok()))
}

/// The runners of `sg runner install` call themselves NAME-1, NAME-2 and so on.
fn is_place_of(place: &str, name: &str) -> bool {
    place.strip_prefix(name).and_then(|rest| rest.strip_prefix('-')).is_some_and(|number| number.parse::<u16>().is_ok())
}

fn ssh(host: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.args(PATIENCE).arg(host);
    ssh
}

/// Runs a script as root there, before the eyes of the user: sudo may ask for a password. Says its exit code.
fn there(host: &str, script: &str) -> Result<i32, CliErr> {
    let script = format!("S=; [ \"$(id -u)\" = 0 ] || S=sudo\n{script}");
    let end = Command::new("ssh").args(PATIENCE).args(["-t", "-o", "LogLevel=ERROR", host, &script]).status().map_err(no_ssh)?;
    Ok(end.code().unwrap_or(NO_SSH))
}

fn no_ssh(e: std::io::Error) -> CliErr {
    CliErr::generic(format!("ssh: {e}"))
}

/// One word for the shell there.
fn word(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_login_belongs_to_the_machine_it_is_named_after() {
        assert!(name_of("ops@web_2").is_err());
        let host = name_of("ops@Build.example.org").ok().unwrap();
        assert_eq!(host, "build.example.org");
        assert!(is_of("build.example.org", &host) && is_of("build.example.org_2", &host));
        assert!(!is_of("build.example.org-2", &host) && !is_of("build.example.org_x", &host) && !is_of("build", &host));
        assert!(is_place_of("web-2-1", "web-2") && !is_place_of("web-2-1", "web") && !is_place_of("web_2-1", "web"));
    }

    #[test]
    fn a_shell_gets_each_word_of_the_command_as_it_is() {
        let words = ["sh", "-c", "echo \"$HOME\" 'a b' \\ ;\nend"];
        let line: Vec<String> = words.iter().map(|text| word(text)).collect();
        let out = Command::new("sh").arg("-c").arg(format!("printf '%s|' {}", line.join(" "))).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), words.join("|") + "|");
    }
}
