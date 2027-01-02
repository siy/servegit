//! `sg runner install` and `sg runner remove`: the places of a build machine under systemd. What keeps a build away from
//! the token is checked by `sg runner start` at each start of a place, and not here.

use super::start::{ANSWER, ls_remote, ssh_with_key};
use super::{ACCESS, KNOWN_HOSTS, PROGRAM, Settings, UNIT_FILE};
use crate::*;
use nix::sys::stat::{Mode, umask};
use nix::unistd::{Group, User, geteuid};
use std::collections::BTreeSet;
use std::io::ErrorKind::{NotFound, ResourceBusy};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt, chown};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::Path;
use std::thread::sleep;
use std::time::Duration;

const WORK: &str = "/var/lib/servegit-runner";
const UNITS: &str = "/etc/systemd/system";
const STARTED: &str = "multi-user.target.wants";
const UNIT: &str = "servegit-runner@";
const ALL_UNITS: &str = "servegit-runner@*";
/// In the account of each user made here: `remove` deletes no other one.
const MARK: &str = "servegit build user";

pub fn install(folder: Option<PathBuf>, places: u16, memory: u16, command: &[String]) -> Result<(), CliErr> {
    of_this_machine()?;
    for (program, version, package) in [("git", "--version", "git"), ("ssh", "-V", "openssh-client")] {
        if Command::new(program).arg(version).output().is_err() {
            return Err(CliErr::generic(format!("{program} is not installed (Debian: apt-get install {package})")));
        }
    }
    if !has_access(&ACCESSES) {
        for (folder, is_ours) in FOLDERS {
            if let Some(name) = of_others(Path::new(folder), is_ours).into_iter().find(|name| name != "lost+found") {
                return Err(CliErr::generic(format!(
                    "{folder} is there already, with {name} in it, and not of a runner. It has to be the runner's alone: move away what is in it"
                )));
            }
        }
    }
    let folder = folder.filter(|from| !Path::new(ACCESS).exists() || from.canonicalize().ok() != Path::new(ACCESS).canonicalize().ok());
    // The same line a second time: the first one has moved the files, or some of them.
    let is_new = |from: &&PathBuf| from.join(SETTINGS).exists() || !Path::new(ACCESS).join(SETTINGS).exists();
    let new_access = folder.as_ref().filter(is_new).map(|from| Access::read(from).map(|access| (from, access))).transpose()?;
    if new_access.is_none() {
        Access::read(Path::new(ACCESS)).map_err(|e| match has_access(&ACCESSES) {
            true => CliErr::usage(format!("{}\nIf a removal was broken off, end it first: sg server retire, or here sg runner remove", e.message)),
            false => e,
        })?;
    }
    let settings = Settings::read(new_access.as_ref().map_or(Path::new(ACCESS), |(from, _)| from.as_path()))?;
    let own = std::env::current_exe().map_err(|e| at("/proc/self/exe", e))?;
    // A program that somebody else can change must not become one that root starts.
    let program = if own.starts_with("/usr") && only_root_writes(&own) { own.clone() } else { PathBuf::from(PROGRAM) };
    let new_program = own != program && std::fs::read(&own).ok() != std::fs::read(&program).ok() || !only_root_writes(&program);
    let unit = unit(&program, settings.name.as_deref(), places, memory, command);
    let unit_file = Path::new(UNIT_FILE);
    let new_unit = std::fs::read_to_string(unit_file).ok().as_ref() != Some(&unit);

    let present = present_places()?;
    let up = |name: &&String| is(name, "is-enabled") && is(name, "is-active");
    let found = Found {
        users: our_users()?,
        up: present.iter().filter(up).cloned().collect(),
        stale: present.iter().filter(|name| started_before_its_access(name)).cloned().collect(),
        present,
    };
    for name in (1..=places).map(user) {
        match User::from_name(&name).map_err(|e| at(&name, e.into()))? {
            None if Group::from_name(&name).map_err(|e| at(&name, e.into()))?.is_some() => {
                return Err(CliErr::generic(format!(
                    "there is a group {name} already, and the build user {name} gets one of its own. If nobody needs it: groupdel {name}"
                )));
            }
            None => {}
            Some(_) if found.users.contains(&name) => {}
            Some(_) => {
                return Err(CliErr::generic(format!(
                    "there is a user {name} already, and builds end every process of their user. If it is there for builds only: usermod -c '{MARK}' {name}"
                )));
            }
        }
    }

    umask(Mode::from_bits_truncate(0o022));
    let mut changed = Vec::new();
    for step in install_steps(&found, places, new_access.is_some() || new_program || new_unit) {
        match step {
            Step::End(places) => end(&places, false)?,
            Step::Files => {
                if let Some((from, access)) = &new_access {
                    access.write()?;
                    changed.push(format!("{ACCESS} (moved from {})", from.display()));
                }
                if let Some(from) = &folder {
                    // Only what was moved: the folder may be the home of somebody.
                    for name in FILES {
                        if std::fs::read(from.join(name)).is_ok_and(|text| std::fs::read(Path::new(ACCESS).join(name)).ok() == Some(text)) {
                            gone(&from.join(name))?;
                        }
                    }
                    let _ = std::fs::remove_dir(from); // an error if there is more in it
                }
                if only_for_root()? {
                    changed.push(format!("the access rights of {ACCESS}"));
                }
                if new_program {
                    let beside = NEW_PROGRAM; // a program that runs cannot be written to, only replaced
                    std::fs::copy(&own, beside).map_err(|e| at(beside, e))?;
                    chown(beside, Some(0), Some(0)).map_err(|e| at(beside, e))?;
                    std::fs::set_permissions(beside, std::fs::Permissions::from_mode(0o755)).map_err(|e| at(beside, e))?;
                    std::fs::rename(beside, PROGRAM).map_err(|e| at(PROGRAM, e))?;
                    changed.push(PROGRAM.into());
                }
                if new_unit {
                    std::fs::write(unit_file, &unit).map_err(|e| at(&unit_file.display().to_string(), e))?;
                    changed.push(unit_file.display().to_string());
                }
                systemctl(&["daemon-reload"], &[])?;
            }
            Step::AddUser(name) => {
                let no_home = ["--system", "--no-create-home", "--home-dir", "/nonexistent", "--shell", "/usr/sbin/nologin"];
                done(Command::new("useradd").args(no_home).args(["--comment", MARK, &name]))?;
                changed.push(format!("user {name}"));
            }
            Step::RemoveUser(name) => {
                remove_user(&name)?;
                changed.push(format!("{name} is gone"));
            }
            Step::Start(name) => {
                systemctl(&["enable", "--quiet"], std::slice::from_ref(&name))?;
                systemctl(&["restart"], std::slice::from_ref(&name))?;
                changed.push(format!("{} started", name.trim_end_matches(".service")));
            }
        }
    }

    match changed.is_empty() {
        true => println!("Nothing to change"),
        false => println!("Changed: {}", changed.join(", ")),
    }
    sleep(Duration::from_secs(2)); // the checks of `sg runner start` need less
    if let Some(name) = (1..=places).map(place).find(|name| !is(name, "is-active")) {
        return Err(CliErr::generic(format!("{name} does not stay up: {}\nThen type the same line again", last_word(&name))));
    }
    println!("Places at work: {places}, {UNIT}1 and up, each with a build user of its own. A build runs: {}", command.join(" "));
    ask_server(&settings)?;
    println!(
        "Server and git let them in: they take jobs of {}\n\
        Not checked: whether the tools of your builds are here. The first build shows it\nLook: sg job list, and here journalctl -fu '{ALL_UNITS}'\n\
        The same line again repairs or updates; sg runner remove takes all of it away",
        settings.repo.as_deref().unwrap_or("every repository")
    );
    Ok(())
}

/// The users and places of a machine, before `install` changes anything.
#[derive(Default)]
struct Found {
    users: BTreeSet<String>,
    present: BTreeSet<String>,
    /// At work, and started with the machine. One that is only one of both may still have a build.
    up: BTreeSet<String>,
    /// Its access was changed after its start.
    stale: BTreeSet<String>,
}

#[derive(Debug, PartialEq)]
enum Step {
    /// Its builds end with their verdict, and it takes no new one.
    End(Vec<String>),
    /// Access, program and unit, as far as they are new.
    Files,
    AddUser(String),
    RemoveUser(String),
    Start(String),
}

/// Before anything changes the running builds end, on every place that the change is about. No other place notices.
fn install_steps(found: &Found, places: u16, new_files: bool) -> Vec<Step> {
    let wanted: Vec<u16> = (1..=places).collect();
    let is_wanted = |name: &String| wanted.iter().any(|number| place(*number) == *name);
    let to_end = |name: &&String| new_files || !is_wanted(name) || !found.up.contains(*name) || found.stale.contains(*name);
    let ending: Vec<String> = found.present.iter().filter(to_end).cloned().collect();
    let new_users = wanted.iter().map(|number| user(*number)).filter(|name| !found.users.contains(name));
    let old_users = found.users.iter().filter(|name| !is_wanted(&place_of(name))).cloned();
    let starting = wanted.iter().map(|number| place(*number)).filter(|name| ending.contains(name) || !found.up.contains(name));

    let mut steps = vec![Step::Files];
    steps.extend(new_users.map(Step::AddUser));
    steps.extend(old_users.map(Step::RemoveUser));
    steps.extend(starting.map(Step::Start));
    if !ending.is_empty() {
        steps.insert(0, Step::End(ending));
    }
    steps
}

pub fn remove(now: bool) -> Result<(), CliErr> {
    of_this_machine()?;
    let name = Settings::read(Path::new(ACCESS)).ok().and_then(|settings| settings.name);
    let places: Vec<String> = present_places()?.into_iter().collect();
    if places.is_empty() && !has_access(&ACCESSES) && !Path::new(UNIT_FILE).exists() && our_users()?.is_empty() {
        println!("There is no runner of `sg runner install` on this machine");
        return Ok(());
    }
    end(&places, now)?;
    // Whatever fails or is killed from here on, nobody finds them any more.
    take_secrets(&ACCESSES)?;
    let mut removed = places.clone();
    // The unit, what `systemctl edit` has put beside it, and the links that start the places with the machine.
    let started = std::fs::read_dir(Path::new(UNITS).join(STARTED)).into_iter().flatten();
    for entry in std::fs::read_dir(UNITS).map_err(|e| at(UNITS, e))?.chain(started).flatten() {
        if entry.file_name().to_string_lossy().starts_with(UNIT) {
            removed.extend(gone(&entry.path())?);
        }
    }
    systemctl(&["daemon-reload"], &[])?;
    // An error if none has run.
    let _ = systemctl(&["stop", r"system-servegit\x2drunner.slice"], &[]);
    for name in our_users()? {
        remove_user(&name)?;
        removed.push(format!("user {name}"));
    }
    removed.extend(gone(Path::new(NEW_PROGRAM))?);
    let mut left = vec![PROGRAM.to_string(), "git".into()];
    for (folder, is_ours) in FOLDERS {
        match clear(Path::new(folder), is_ours)? {
            Cleared::NotThere => {}
            Cleared::Gone => removed.push(folder.into()),
            Cleared::Left(what) => left.push(what),
        }
    }
    println!("{}", report(&removed, &left, name.as_deref()));
    Ok(())
}

/// `sg server retire` shows this too, and ends the login after it.
fn report(removed: &[String], left: &[String], name: Option<&str>) -> String {
    format!(
        "Removed: {}\nLeft: {}; and what the runners wrote into the journal\n\
        The login is ended at the server, not here: sg server retire does both; else, as an admin: sg principal disable {}",
        removed.join(", "),
        left.join("; "),
        name.unwrap_or("NAME")
    )
}

fn at(what: &str, e: std::io::Error) -> CliErr {
    CliErr::generic(format!("{what}: {e}"))
}

fn of_this_machine() -> Result<(), CliErr> {
    if !Path::new("/run/systemd/system").exists() {
        return Err(CliErr::generic("this machine does not run systemd; docs/runner.md says how to start runners without it"));
    }
    if !geteuid().is_root() {
        return Err(CliErr::generic("only root can do this"));
    }
    Ok(())
}

const SETTINGS: &str = "runner.toml";
/// The files of `sg runner add`.
const FILES: [&str; 5] = [SETTINGS, "token", "key", "key.pub", KNOWN_HOSTS];
const NEW_ACCESS: &str = "/etc/servegit-runner.new";
/// The second one is of an `install` that was killed.
const ACCESSES: [&str; 2] = [ACCESS, NEW_ACCESS];
const NEW_PROGRAM: &str = "/usr/local/bin/sg.new";
/// What is the runner's in its folders. The access goes last: by it `has_access` knows a machine that is half done.
const FOLDERS: [(&str, fn(&str) -> bool); 3] = [(WORK, is_number), (NEW_ACCESS, is_access), (ACCESS, is_access)];

/// `install` writes these files before all else, and `remove` takes the last of them at its end.
fn has_access(folders: &[&str]) -> bool {
    folders.iter().any(|folder| FILES.iter().any(|name| Path::new(folder).join(name).exists()))
}

fn take_secrets(folders: &[&str]) -> Result<(), CliErr> {
    for folder in folders {
        for name in ["token", "key"] {
            gone(&Path::new(folder).join(name))?;
        }
    }
    Ok(())
}

fn of_others(folder: &Path, is_ours: fn(&str) -> bool) -> Vec<String> {
    let inside = std::fs::read_dir(folder).into_iter().flatten().flatten();
    inside.map(|entry| entry.file_name().to_string_lossy().into_owned()).filter(|name| !is_ours(name)).collect()
}

struct Access(Vec<(&'static str, Vec<u8>)>);

impl Access {
    fn read(folder: &Path) -> Result<Self, CliErr> {
        let mut files = Vec::new();
        for name in FILES {
            let needed = name != "key.pub" && name != KNOWN_HOSTS;
            match std::fs::read(folder.join(name)) {
                Ok(text) => files.push((name, text)),
                Err(e) if e.kind() == NotFound && !needed => {}
                Err(e) => {
                    return Err(CliErr::usage(format!(
                        "{}: {e}. The folder comes from `sg runner add`, which an admin of the server runs", folder.join(name).display()
                    )));
                }
            }
        }
        Ok(Self(files))
    }

    fn write(&self) -> Result<(), CliErr> {
        let new = Path::new(NEW_ACCESS);
        // It is there already when an `install` was killed, and then it may hold what is of somebody else, see below.
        for name in FILES {
            gone(&new.join(name))?;
        }
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(new).map_err(|e| at(NEW_ACCESS, e))?;
        for (name, text) in &self.0 {
            let made = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(new.join(name));
            made.and_then(|mut file| file.write_all(text)).map_err(|e| at(name, e))?;
        }
        // What somebody else has put beside them stays.
        for other in std::fs::read_dir(ACCESS).into_iter().flatten().flatten() {
            if !FILES.iter().any(|name| other.file_name() == *name) {
                std::fs::rename(other.path(), new.join(other.file_name())).map_err(|e| at(&other.path().display().to_string(), e))?;
            }
        }
        clear(Path::new(ACCESS), is_access)?;
        std::fs::rename(new, ACCESS).map_err(|e| at(ACCESS, e))
    }
}

fn is_access(name: &str) -> bool {
    FILES.contains(&name)
}

fn is_number(name: &str) -> bool {
    name.parse::<u16>().is_ok()
}

#[derive(Debug, PartialEq)]
enum Cleared {
    NotThere,
    Gone,
    Left(String),
}

/// Takes what is ours out of a folder, and the folder itself if nothing else is in it. If the folder is a link, what is
/// ours goes from where it leads to, and the link.
fn clear(folder: &Path, is_ours: fn(&str) -> bool) -> Result<Cleared, CliErr> {
    let failed = |e: std::io::Error| at(&folder.display().to_string(), e);
    let is_link = match folder.symlink_metadata() {
        Ok(found) => found.is_symlink(),
        Err(e) if e.kind() == NotFound => return Ok(Cleared::NotThere),
        Err(e) => return Err(failed(e)),
    };
    let real = folder.canonicalize().unwrap_or(folder.into()); // of a link that leads nowhere there is no other
    let mut left = of_others(&real, is_ours);
    for entry in std::fs::read_dir(&real).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_ours(&name) && !delete(&entry.path()).map_err(failed)? {
            left.push(format!("{name} with a disk that is mounted there"));
        }
    }
    if is_link {
        std::fs::remove_file(folder).map_err(failed)?;
    } else if left.is_empty() && !delete(folder).map_err(failed)? {
        return Ok(Cleared::Left(format!("{}, empty, for a disk is mounted there", folder.display())));
    }
    left.sort();
    Ok(if left.is_empty() { Cleared::Gone } else { Cleared::Left(format!("in {}: {}", real.display(), left.join(", "))) })
}

/// Says whether something had to be changed for it.
fn only_for_root() -> Result<bool, CliErr> {
    let mut changed = false;
    let inside = std::fs::read_dir(ACCESS).map_err(|e| at(ACCESS, e))?.flatten().map(|entry| entry.path());
    for path in std::iter::once(PathBuf::from(ACCESS)).chain(inside) {
        let failed = |e| at(&path.display().to_string(), e);
        let found = path.symlink_metadata().map_err(failed)?;
        if found.is_symlink() {
            continue;
        }
        if found.uid() != 0 || found.mode() & 0o077 != 0 {
            chown(&path, Some(0), Some(0)).map_err(failed)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(found.mode() & 0o700)).map_err(failed)?;
            changed = true;
        }
    }
    Ok(changed)
}

fn only_root_writes(file: &Path) -> bool {
    file.metadata().is_ok_and(|found| found.uid() == 0 && found.mode() & 0o022 == 0)
}

fn user(number: u16) -> String {
    format!("build{number}")
}

fn place(number: u16) -> String {
    format!("{UNIT}{number}.service")
}

fn place_of(user: &str) -> String {
    format!("{UNIT}{}.service", user.trim_start_matches("build"))
}

fn our_users() -> Result<BTreeSet<String>, CliErr> {
    let accounts = std::fs::read_to_string("/etc/passwd").map_err(|e| at("/etc/passwd", e))?;
    let ours = |line: &str| {
        let fields: Vec<&str> = line.split(':').collect();
        let number = fields[0].strip_prefix("build")?;
        (number.parse::<u16>().is_ok() && *fields.get(4)? == MARK).then(|| fields[0].to_string())
    };
    Ok(accounts.lines().filter_map(ours).collect())
}

fn remove_user(name: &str) -> Result<(), CliErr> {
    done(Command::new("userdel").arg(name))?;
    let work = Path::new(WORK).join(name.trim_start_matches("build"));
    delete(&work).map_err(|e| at(&work.display().to_string(), e)).map(|_| ())
}

/// Its path, if it was there.
fn gone(path: &Path) -> Result<Option<String>, CliErr> {
    let name = path.display().to_string();
    if path.symlink_metadata().is_err_and(|e| e.kind() == NotFound) {
        return Ok(None);
    }
    match delete(path) {
        Ok(true) => Ok(Some(name)),
        Ok(false) => Err(at(&name, ResourceBusy.into())),
        Err(e) => Err(at(&name, e)),
    }
}

/// No if a disk is mounted there or below: that stays, and what is on it goes as far as the first such place.
fn delete(path: &Path) -> std::io::Result<bool> {
    let deleted = match path.symlink_metadata() {
        Ok(found) if found.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) => Err(e),
    };
    match deleted {
        Err(e) if e.kind() == ResourceBusy => Ok(false),
        Err(e) if e.kind() != NotFound => Err(e),
        _ => Ok(true),
    }
}

/// All places that systemd knows of or would start with the machine, whatever their number.
fn present_places() -> Result<BTreeSet<String>, CliErr> {
    let listed = systemctl(&["list-units", "--all", "--full", "--plain", "--no-legend", ALL_UNITS], &[])?;
    let mut names: BTreeSet<String> = listed.lines().filter_map(|line| line.split_whitespace().next()).map(String::from).collect();
    if let Ok(started) = std::fs::read_dir(Path::new(UNITS).join(STARTED)) {
        names.extend(started.flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()));
    }
    names.retain(|name| name.starts_with(UNIT));
    Ok(names)
}

/// Somebody has written into the files that a runner reads at its start only.
fn started_before_its_access(place: &str) -> bool {
    let written = |file: &str| Path::new(ACCESS).join(file).metadata().map_or(0, |found| found.mtime());
    // `--timestamp=unix` is of systemd 251.
    let show = ["show", "--value", "--property=ActiveEnterTimestamp", place];
    let started = done(Command::new("systemctl").env("TZ", "UTC").args(show));
    let started = started.and_then(|text| done(Command::new("date").args(["+%s", "-d", text.trim()])));
    started.is_ok_and(|text| text.trim().parse::<i64>().is_ok_and(|started| started < written(SETTINGS).max(written("token"))))
}

/// The places take no new job and are not started again; their builds end with their verdict, or `now` without one.
fn end(places: &[String], now: bool) -> Result<(), CliErr> {
    if places.is_empty() {
        return Ok(());
    }
    // Somebody may have deleted the unit. Then systemd says no to all of this, and what counts is that nothing runs.
    let is_there = Path::new(UNIT_FILE).exists();
    systemctl(&["disable", "--quiet"], places).map(|_| ()).or_else(|e| if is_there { Err(e) } else { Ok(()) })?;
    if !now {
        let_builds_end(places)?;
    }
    systemctl(&["stop"], places).map(|_| ()).or_else(|e| if places.iter().all(|name| is_down(name)) { Ok(()) } else { Err(e) })?;
    // An error if none of them has failed. One that has would stay in the list without its unit.
    let _ = systemctl(&["reset-failed"], places);
    Ok(())
}

fn is_down(place: &str) -> bool {
    let state = systemctl(&["show", "--value", "--property=ActiveState"], &[place.into()]);
    state.is_ok_and(|state| ["inactive", "failed"].contains(&state.trim()))
}

fn let_builds_end(places: &[String]) -> Result<(), CliErr> {
    let mut refused = 0;
    for waited in 0.. {
        let running: Vec<String> = places.iter().filter(|name| is(name, "is-active")).cloned().collect();
        if running.is_empty() {
            return Ok(());
        }
        // Again each time: one that was just starting did not hear it. An error if one has ended since the look, but not
        // each time. Before systemd 252 --kill-whom is unknown, and later ones know both.
        match systemctl(&["kill", "--kill-who=main", "--signal=USR1"], &running) {
            Ok(_) => refused = 0,
            Err(e) if refused == 5 => return Err(e),
            Err(_) => refused += 1,
        }
        if waited == 5 {
            println!("Waiting for places that are still at work: {}. Their builds end with their verdict; only `--now` at `sg runner remove` or `sg server retire` does not wait", running.len());
        }
        sleep(Duration::from_secs(1));
    }
    unreachable!("the row of numbers has no end")
}

fn is(place: &str, state: &str) -> bool {
    Command::new("systemctl").args([state, "--quiet", place]).status().is_ok_and(|end| end.success())
}

fn systemctl(what: &[&str], places: &[String]) -> Result<String, CliErr> {
    done(Command::new("systemctl").args(what).args(places))
}

fn done(command: &mut Command) -> Result<String, CliErr> {
    let program = command.get_program().to_string_lossy().into_owned();
    let out = command.output().map_err(|e| at(&program, e))?;
    match out.status.success() {
        true => Ok(String::from_utf8_lossy(&out.stdout).into_owned()),
        false => Err(CliErr::generic(format!("{program}: {}", String::from_utf8_lossy(&out.stderr).trim()))),
    }
}

/// What the runner itself said last, without the words of systemd about it.
fn last_word(place: &str) -> String {
    let said = done(Command::new("journalctl").args(["-n1", "-ocat", &format!("_SYSTEMD_UNIT={place}")]));
    said.map(|text| text.trim().to_string()).unwrap_or_else(|e| e.message)
}

/// A runner waits without end for a server that is away. Whoever sets it up wants to know now.
fn ask_server(settings: &Settings) -> Result<(), CliErr> {
    let folder = Path::new(ACCESS);
    let no = |what: &str, why: String| {
        Err(CliErr::generic(format!("But they get no work, {what}: {why}\nThey go on asking. The addresses are in {ACCESS}/runner.toml")))
    };
    let (Some(server), Some(git)) = (&settings.server, &settings.git) else {
        return no("an address is missing", "server or git".into());
    };
    let token = std::fs::read_to_string(folder.join("token")).map_err(|e| at("token", e))?;
    let keys = way::Keys::Of { key: folder.join("key"), known: folder.join(KNOWN_HOSTS) };
    let way_sock = if way::is_ssh(server) { Some(way::open(server, keys, false)?) } else { None };
    let near = if way_sock.is_some() { way::BASE_URL } else { server.as_str() };
    match who_am_i(near, way_sock.as_deref().map(way::WaySocket::path))?.bearer_auth(token.trim()).send() {
        Ok(answer) if answer.status().is_success() => {}
        Ok(answer) => return no("the server refuses their token", format!("{server} says {}. sg server retire first, then add", answer.status())),
        Err(e) => return no("the server does not answer", reason(&e)),
    }
    let Some(repo) = &settings.repo else { return Ok(()) };
    let mut ssh = ssh_with_key(folder, &folder.join("key"))?;
    ssh.push(" -o BatchMode=yes -o ConnectTimeout=10");
    let argv = ls_remote(&format!("{}/{repo}.git", git.trim_end_matches('/')));
    let mut git_asks = Command::new(&argv[0]);
    git_asks.args(&argv[1..]);
    git_asks.env("GIT_SSH_COMMAND", ssh).env("GIT_CONFIG_GLOBAL", "/dev/null").env("GIT_CONFIG_SYSTEM", "/dev/null");
    match done(&mut git_asks) {
        Ok(_) => Ok(()),
        Err(e) => no(&format!("git cannot read {git}"), e.message.lines().next().unwrap_or_default().into()),
    }
}

/// Before there is a login: the server refuses whoever has none, and by that it is known. Of git only the port is asked.
pub fn reach(server: &str, git: &str) -> Result<(), CliErr> {
    let no = |address: &str, why: String| Err(CliErr::generic(format!("{address}: {why}")));
    // Through its SSH port nobody gets to the server without a key: then that port is all there is to ask for.
    match who_am_i(if way::is_ssh(server) { "http://127.0.0.1" } else { server }, None)?.send() {
        _ if way::is_ssh(server) => {}
        Ok(answer) if answer.status() == reqwest::StatusCode::UNAUTHORIZED => {}
        Ok(answer) => return no(server, format!("something else answers there, with {}", answer.status())),
        Err(e) => return no(server, reason(&e)),
    }
    let url = reqwest::Url::parse(git).ok();
    let Some((host, url)) = url.as_ref().and_then(|url| Some((url.host_str()?, url))) else {
        return no(git, "not an address like ssh://git@HOST:2222".into());
    };
    let port = url.port_or_known_default().unwrap_or(22);
    let found = match format!("{host}:{port}").to_socket_addrs() {
        Ok(found) => found,
        Err(e) => return no(git, e.to_string()),
    };
    let mut why = "no such host".to_string();
    for address in found {
        match TcpStream::connect_timeout(&address, Duration::from_secs(10)) {
            Ok(_) => return Ok(()),
            Err(e) => why = e.to_string(),
        }
    }
    no(git, why)
}

fn who_am_i(server: &str, unix: Option<&Path>) -> Result<reqwest::blocking::RequestBuilder, CliErr> {
    let mut http = reqwest::blocking::Client::builder().timeout(ANSWER);
    if let Some(socket) = unix {
        http = http.unix_socket(socket.to_path_buf()).no_proxy();
    }
    let http = http.build().map_err(|e| CliErr::generic(e.to_string()))?;
    Ok(http.get(format!("{}/api/v1/principals/me", server.trim_end_matches('/'))))
}

/// The innermost reason: the outer ones say only that a request failed.
fn reason(e: &dyn std::error::Error) -> String {
    e.source().map_or_else(|| e.to_string(), reason)
}

/// The limits hold for a runner and its build together. `sg server list` finds the jobs of a builder by the --name.
fn unit(program: &Path, name: Option<&str>, places: u16, memory: u16, command: &[String]) -> String {
    let name = name.map_or("\"%H\"".into(), quoted);
    let name = name.strip_suffix('"').unwrap_or_default();
    let command: Vec<String> = command.iter().map(|word| quoted(word)).collect();
    format!(
        "# Written by `sg runner install`, which replaces it. Settings of your own: systemctl edit {UNIT}.service
[Unit]
Description=servegit runner %i
Wants=network-online.target
After=network-online.target

[Service]
ExecStart={} runner start {ACCESS} --name {name}-%i\" --work {WORK}/%i --build-user build%i -- {}
Restart=on-failure
RestartSec=10
# Only the runner gets the signal; it ends its build, which has ten seconds for it.
KillMode=mixed
TimeoutStopSec=30
PrivateTmp=yes
MemoryMax={}%
# A build that takes all the memory ends alone, and not the runner with it.
OOMPolicy=continue
TasksMax=4000

[Install]
WantedBy=multi-user.target
",
        program.display(),
        command.join(" "),
        (memory / places).max(1)
    )
}

/// One word for ExecStart, in which systemd replaces nothing.
fn quoted(word: &str) -> String {
    let mut text = String::from("\"");
    for c in word.chars() {
        match c {
            '\\' => text.push_str(r"\\"),
            '"' => text.push_str("\\\""),
            '\n' => text.push_str(r"\n"),
            '\r' => text.push_str(r"\r"),
            '%' => text.push_str("%%"),
            '$' => text.push_str("$$"),
            c => text.push(c),
        }
    }
    text + "\""
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers one request like this, at an address of its own.
    fn answering(status: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut peer, _) = listener.accept().unwrap();
            let _ = std::io::Read::read(&mut peer, &mut [0; 4096]);
            let _ = std::io::Write::write_all(&mut peer, format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\n\r\n").as_bytes());
        });
        address
    }

    #[test]
    fn the_report_of_remove_does_not_say_whether_the_login_is_valid() {
        let said = report(&["a".into(), "b".into()], &["git".into()], Some("builder1"));
        assert!(said.starts_with("Removed: a, b\nLeft: git;") && !said.contains("valid"), "{said}");
        assert!(said.contains("sg server retire does both") && said.ends_with("sg principal disable builder1"), "{said}");
    }

    #[test]
    fn a_new_machine_says_which_address_it_does_not_reach() {
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap(); // closed again at once
        let git = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let git = format!("ssh://git@{}", git.local_addr().unwrap());
        let server = || format!("http://{}", answering("401 Unauthorized"));
        let refused = |server: &str, git: &str| reach(server, git).unwrap_err().message;

        assert!(refused(&format!("http://{nobody}"), &git).starts_with(&format!("http://{nobody}: ")));
        assert!(refused(&format!("http://{}", answering("404 Not Found")), &git).contains("something else answers there"));
        assert!(refused(&server(), &format!("ssh://git@{nobody}")).starts_with(&format!("ssh://git@{nobody}: ")));
        assert!(refused(&server(), "git@host:").contains("not an address like"));
    }

    #[test]
    fn a_new_machine_that_reaches_both_addresses_is_let_on() {
        let git = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = format!("http://{}", answering("401 Unauthorized"));
        assert!(reach(&server, &format!("ssh://git@{}", git.local_addr().unwrap())).is_ok());
    }

    #[test]
    fn of_a_folder_only_what_is_ours_goes_and_the_folder_when_it_is_empty() {
        let folder = std::env::temp_dir().join(format!("servegit-clear-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("1")).unwrap();
        for name in ["1/log", "token", "note"] {
            std::fs::write(folder.join(name), "").unwrap();
        }
        let is_there = |name: &str| folder.join(name).exists();
        let path = folder.canonicalize().unwrap().display().to_string();
        assert_eq!(clear(&folder, is_access).ok(), Some(Cleared::Left(format!("in {path}: 1, note"))));
        assert!(!is_there("token") && is_there("1/log") && is_there("note"));

        let link = folder.with_extension("link");
        std::os::unix::fs::symlink(&folder, &link).unwrap();
        assert_eq!(clear(&link, is_number).ok(), Some(Cleared::Left(format!("in {path}: note"))));
        assert!(link.symlink_metadata().is_err() && !is_there("1") && is_there("note"));

        assert_eq!(clear(&folder, |name| name == "note").ok(), Some(Cleared::Gone));
        assert_eq!(clear(&folder, is_access).ok(), Some(Cleared::NotThere));
    }

    #[test]
    fn without_token_and_key_every_file_of_the_access_still_says_that_a_runner_was_here() {
        let folder = std::env::temp_dir().join(format!("servegit-access-test-{}", std::process::id()));
        let new = folder.join("new");
        std::fs::create_dir_all(&new).unwrap();
        let folders = [folder.to_str().unwrap(), new.to_str().unwrap()];
        for name in FILES {
            for place in [&folder, &new] {
                assert!(!has_access(&folders));
                std::fs::write(place.join(name), "").unwrap();
                assert!(has_access(&folders), "{name}");
                assert!(take_secrets(&folders).is_ok());
                assert_eq!(place.join(name).exists(), !["token", "key"].contains(&name), "{name}");
                std::fs::remove_file(place.join(name)).unwrap_or_default();
            }
        }
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn the_unit_hands_each_word_of_the_command_on_as_it_is() {
        let words = ["sh", "-c", "echo \"$HOME\" 100% \\ ;\r\nend"].map(String::from);
        let unit = unit(Path::new(PROGRAM), Some("builder1"), 4, 90, &words);
        assert!(unit.contains(" -- \"sh\" \"-c\" \"echo \\\"$$HOME\\\" 100%% \\\\ ;\\r\\nend\"\n"), "{unit}");
        assert!(unit.contains(" --name \"builder1-%i\" ") && unit.contains("MemoryMax=22%\n"), "{unit}");
    }
    fn names(numbers: &[u16], name: fn(u16) -> String) -> BTreeSet<String> {
        numbers.iter().map(|number| name(*number)).collect()
    }

    /// A machine with these places, all at work.
    fn at_work(numbers: &[u16]) -> Found {
        let present = names(numbers, place);
        Found { users: names(numbers, user), up: present.clone(), present, stale: BTreeSet::new() }
    }

    #[test]
    fn an_empty_machine_gets_a_user_and_a_runner_for_each_place() {
        let steps = install_steps(&Found::default(), 2, true);
        let users = [1, 2].map(|number| Step::AddUser(user(number)));
        let starts = [1, 2].map(|number| Step::Start(place(number)));
        assert_eq!(steps, [Step::Files].into_iter().chain(users).chain(starts).collect::<Vec<_>>());
    }

    #[test]
    fn the_same_line_again_stops_and_starts_nothing() {
        assert_eq!(install_steps(&at_work(&[1, 2]), 2, false), [Step::Files]);
    }

    #[test]
    fn before_new_files_every_build_ends() {
        let steps = install_steps(&at_work(&[1, 2]), 2, true);
        let ending = Step::End(vec![place(1), place(2)]);
        assert_eq!(steps, [ending, Step::Files, Step::Start(place(1)), Step::Start(place(2))]);
    }

    #[test]
    fn fewer_places_end_the_last_ones_before_their_users_go() {
        let steps = install_steps(&at_work(&[1, 2, 10]), 1, false);
        let ending = Step::End(vec![place(10), place(2)]);
        assert_eq!(steps, [ending, Step::Files, Step::RemoveUser(user(10)), Step::RemoveUser(user(2))]);
    }

    #[test]
    fn a_place_that_is_not_as_it_should_be_or_has_an_old_access_ends_its_build_before_it_starts() {
        let mut found = at_work(&[1, 2, 3]);
        found.up.remove(&place(1));
        found.stale.insert(place(3));
        let steps = install_steps(&found, 3, false);
        assert_eq!(steps, [Step::End(vec![place(1), place(3)]), Step::Files, Step::Start(place(1)), Step::Start(place(3))]);
    }
}
