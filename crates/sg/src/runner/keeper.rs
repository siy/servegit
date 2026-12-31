//! The processes of a build: started apart from the runner, and none of them left behind.
//!
//! Between the runner and each program stands a keeper: this program once more, as `sg runner keep`. It ends the build
//! also when the runner is killed. It is started afresh, so the token was never in its memory.

use super::start::Stop;
use crate::*;
use nix::errno::Errno;
use nix::sys::prctl;
use nix::sys::signal::{SigSet, Signal, kill};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::{ForkResult, Gid, Pid, Uid, User, fork, setgid, setgroups, setsid, setuid};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::Stdio;
use std::thread::sleep;
use std::time::{Duration, Instant};

const GRACE: Duration = Duration::from_secs(10);

/// What tells the runner to end. A keeper never hears them: the runner decides.
pub fn signals() -> SigSet {
    [Signal::SIGTERM, Signal::SIGINT, Signal::SIGHUP, Signal::SIGUSR1].into_iter().collect()
}

/// Make this process the parent of every descendant whose own parent has ended.
pub fn adopt_orphans() -> nix::Result<()> {
    prctl::set_child_subreaper(true)
}

/// Start `command` as the user: with these groups only, and no way back.
pub fn become_user(command: &mut Command, user: &User, groups: Vec<Gid>) {
    let (uid, gid) = (user.uid, user.gid);
    let change = move || {
        setgroups(&groups)?;
        setgid(gid)?;
        setuid(uid)?;
        // No program started from here on gets another user or group by its set-user-ID bit (sudo, crontab).
        prctl::set_no_new_privs()?;
        Ok(())
    };
    // SAFETY: runs in the child between fork and exec; four system calls, no memory is taken and no lock.
    unsafe { command.pre_exec(change) };
}

/// The descendants of this process, and every process of the build user. The dead do not count.
pub fn left_behind(user: Option<Uid>) -> HashSet<Pid> {
    let (mut children, mut found) = (HashMap::<i32, Vec<i32>>::new(), HashSet::new());
    // Without /proc nobody can say that nothing is left: rather end than go on.
    for entry in std::fs::read_dir("/proc").expect("/proc is readable").flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        let Ok(status) = std::fs::read(entry.path().join("status")) else { continue };
        let status = String::from_utf8_lossy(&status);
        let field = |name: &str| status.lines().find_map(|l| l.strip_prefix(name)).unwrap_or_default().trim();
        if is_dead(&status) {
            continue;
        }
        let Ok(parent) = field("PPid:").parse() else { continue };
        children.entry(parent).or_default().push(pid);
        let of_user = |uid: Uid| field("Uid:").split_whitespace().any(|u| u == uid.to_string());
        if user.is_some_and(of_user) {
            found.insert(Pid::from_raw(pid));
        }
    }
    let mut todo = vec![std::process::id() as i32];
    while let Some(parent) = todo.pop() {
        let new = children.remove(&parent).unwrap_or_default();
        found.extend(new.iter().map(|pid| Pid::from_raw(*pid)));
        todo.extend(new);
    }
    found
}

/// One whose first thread has ended looks dead too, but its other threads run on.
fn is_dead(status: &str) -> bool {
    status.contains("\nState:\tZ") && status.contains("\nThreads:\t1\n")
}

/// Is a process of this user alive? Quicker than `left_behind`: the owner of its folder tells the user of a process, and
/// only with a user's own processes it reads on. A machine can have thousands of others, dead ones too.
fn is_active(uid: Uid) -> bool {
    std::fs::read_dir("/proc").expect("/proc is readable").flatten().any(|entry| {
        entry.metadata().is_ok_and(|folder| folder.uid() == uid.as_raw())
            && std::fs::read(entry.path().join("status")).is_ok_and(|status| !is_dead(&String::from_utf8_lossy(&status)))
    })
}

/// Kill all of them, and return when they are dead.
pub fn kill_left_behind(user: Option<Uid>) {
    loop {
        if let Some(uid) = user {
            kill_all_of(uid);
        }
        // Whoever loses its parent becomes a child of ours: without a child there is no descendant either.
        let no_child = loop {
            match waitpid(None, Some(WaitPidFlag::WNOHANG | WaitPidFlag::__WALL)) {
                Ok(WaitStatus::StillAlive) => break false,
                Err(Errno::ECHILD) => break true,
                _ => {}
            }
        };
        if no_child && !user.is_some_and(is_active) {
            return;
        }
        for pid in left_behind(user) {
            let _ = kill(pid, Signal::SIGKILL);
        }
        sleep(Duration::from_millis(20));
    }
}

/// All at once, so that no process can fork itself away.
fn kill_all_of(uid: Uid) {
    // SAFETY: the child makes three system calls and ends; it takes no memory and no lock. It is a fork and no program,
    // because the kernel lets nobody look into it: it has changed its user and started no program since.
    let helper = match unsafe { fork() } {
        Ok(ForkResult::Child) => {
            // Only as that user: root would kill the machine.
            if setuid(uid).is_ok() {
                let _ = kill(Pid::from_raw(-1), Signal::SIGKILL);
            }
            // SAFETY: ends this child without the clearing up that belongs to its parent.
            unsafe { nix::libc::_exit(0) }
        }
        Ok(ForkResult::Parent { child }) => child,
        Err(_) => return, // too many processes, the caller makes room
    };
    // Until it has ended, or the next look would find it. A build could stop it: then it is killed.
    let start = Instant::now();
    while waitpid(helper, Some(WaitPidFlag::WNOHANG)) == Ok(WaitStatus::StillAlive) {
        if start.elapsed() > Duration::from_secs(1) {
            let _ = kill(helper, Signal::SIGKILL);
        }
        sleep(Duration::from_millis(1));
    }
}

/// `sg runner keep`: runs argv until it ends, the limit passes, or the runner hangs up or dies.
pub fn keep(limit: Duration, log: &Path, user: Option<&str>, argv: &[OsString]) -> Result<(), CliErr> {
    let failed = |e: std::io::Error| CliErr::generic(format!("this command is for the runner itself: {e}"));
    let mut link = UnixStream::from(std::io::stdin().as_fd().try_clone_to_owned().map_err(failed)?);
    link.set_read_timeout(Some(Duration::from_millis(100))).map_err(failed)?;
    let word = attend(&mut link, limit, log, user, argv).unwrap_or_else(|e| e.to_string());
    let _ = link.write_all(word.as_bytes()); // the runner may be dead
    Ok(())
}

fn attend(link: &mut UnixStream, limit: Duration, log: &Path, user: Option<&str>, argv: &[OsString]) -> std::io::Result<String> {
    setsid()?;
    adopt_orphans()?;
    let user = match user {
        Some(name) => Some(User::from_name(name)?.ok_or(ErrorKind::NotFound)?),
        None => None,
    };
    let log = File::options().append(true).open(log)?;
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    if let Some(user) = &user {
        become_user(&mut command, user, vec![]);
    }
    let heard = signals();
    // SAFETY: runs in the child between fork and exec; one system call, no memory is taken and no lock. Without it the
    // build would be as deaf as its keeper, and never learn that it has to end.
    unsafe { command.pre_exec(move || Ok(heard.thread_unblock()?)) };
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => return Ok(format!("cannot start {}: {e}", argv[0].display())),
    };
    let start = Instant::now();
    let word = loop {
        // It never says anything: bytes, an end and an error all mean that the runner is through with this build.
        if !link.read(&mut [0]).is_err_and(|e| nothing_yet(&e)) {
            break "stopped".into();
        } else if let Some(end) = child.try_wait()? {
            break end.code().unwrap_or_else(|| -end.signal().unwrap_or(0)).to_string();
        } else if start.elapsed() > limit {
            break "limit".into();
        }
    };
    if child.try_wait()?.is_none() {
        let _ = kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
        let asked = Instant::now();
        while asked.elapsed() < GRACE && child.try_wait()?.is_none() {
            sleep(Duration::from_millis(50));
        }
    }
    kill_left_behind(user.map(|u| u.uid));
    Ok(word)
}

fn nothing_yet(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
}

/// What the keepers of one runner have in common.
pub struct Keepers {
    pub log: PathBuf,
    pub user: Option<User>,
    /// Held as long as the runner or a keeper of it lives: nobody else works in its folder,
    pub folder: File,
    /// and nobody else has its build user.
    pub build_user: Option<UnixListener>,
}

/// Asked twice a second while a program runs; an error ends the program.
pub type WhileWaiting<'a> = &'a mut dyn FnMut() -> Result<(), Stop>;

pub struct Program<'a> {
    pub argv: Vec<OsString>,
    pub cwd: &'a Path,
    pub env: Vec<(OsString, OsString)>,
    pub limit: Duration,
    pub as_build_user: bool,
}

impl Keepers {
    /// Run a program under a keeper. Returns its exit code, or None when the limit passed.
    pub fn run(&self, program: Program, while_waiting: WhileWaiting) -> Result<Option<i32>, Stop> {
        let user = self.user.as_ref().filter(|_| program.as_build_user);
        let (mut link, theirs) = UnixStream::pair()?;
        link.set_read_timeout(Some(Duration::from_millis(500)))?;
        let mut keeper = Command::new("/proc/self/exe"); // the same program, even if its file was replaced meanwhile
        keeper.arg0("sg").args(["runner", "keep"]).arg(program.limit.as_secs().to_string()).arg(&self.log);
        if let Some(user) = user {
            keeper.args(["--build-user", &user.name]);
        }
        keeper.arg("--").args(program.argv).current_dir(program.cwd).env_clear().envs(program.env);
        // Its output is nothing but the two locks: so they are held until it has cleared up, and no build gets them.
        keeper.stdin(OwnedFd::from(theirs)).stderr(self.folder.try_clone()?);
        keeper.stdout(match &self.build_user {
            Some(lock) => Stdio::from(OwnedFd::from(lock.try_clone()?)),
            None => Stdio::null(),
        });
        let deaf = signals();
        // SAFETY: runs in the child between fork and exec; one system call, no memory is taken and no lock.
        unsafe { keeper.pre_exec(move || Ok(deaf.thread_block()?)) };
        let started = keeper.spawn();
        drop(keeper); // and with it our copy of the keeper's end of the link
        let mut keeper = started?;

        let mut word = [0; 4096];
        let end = loop {
            match link.read(&mut word) {
                Ok(n) => break Ok(String::from_utf8_lossy(&word[..n]).into_owned()),
                Err(e) if !nothing_yet(&e) => break Err(e.into()),
                Err(_) => {
                    if let Err(stop) = while_waiting() {
                        break Err(stop);
                    }
                }
            }
        };
        if end.is_err() {
            let _ = link.shutdown(std::net::Shutdown::Write);
            let _ = link.set_read_timeout(None);
            let _ = link.read(&mut word); // until the keeper has cleared up
        }
        let _ = (keeper.kill(), keeper.wait()); // it has said its last word
        let end = end.map(|word| (word.parse(), word));
        let cleared_up = matches!(&end, Ok((code, word)) if code.is_ok() || word == "limit");
        kill_left_behind(user.map(|u| u.uid).filter(|_| !cleared_up));
        let (code, word) = end?;
        match code {
            Ok(code) => Ok(Some(code)),
            Err(_) if word == "limit" => Ok(None),
            Err(_) if word.is_empty() => {
                let why = "the keeper of the build was killed".into();
                Err(if program.as_build_user { Stop::NoVerdict(why) } else { Stop::Fault(why) })
            }
            Err(_) => Err(Stop::Fault(word)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// In a process of its own: what the tests beside it start is left behind too, and would be killed.
    #[test]
    fn the_dead_do_not_count_but_a_process_without_its_first_thread_does() {
        let alone = Command::new(std::env::current_exe().unwrap()).args(["--ignored", "--exact", "runner::keeper::tests::alone"]).output();
        let said = String::from_utf8(alone.unwrap().stdout).unwrap();
        assert!(said.contains("1 passed"), "{said}");
    }

    #[test]
    #[ignore = "started by the test above"]
    #[expect(clippy::zombie_processes, reason = "`kill_left_behind` has to reap them")]
    fn alone() {
        let two_threads = "import ctypes, threading, time
threading.Thread(target=time.sleep, args=(98769,)).start()
ctypes.CDLL(None).pthread_exit(None)";
        let looks_dead = Command::new("python3").args(["-c", two_threads]).spawn().unwrap();
        let dead = Command::new("true").spawn().unwrap();
        let state = |of: &std::process::Child| {
            let status = std::fs::read_to_string(format!("/proc/{}/status", of.id())).unwrap();
            status.lines().find_map(|l| l.strip_prefix("State:")).unwrap().trim().to_string()
        };
        while !(state(&looks_dead).starts_with('Z') && state(&dead).starts_with('Z')) {
            sleep(Duration::from_millis(10));
        }
        assert_eq!(left_behind(None), HashSet::from([Pid::from_raw(looks_dead.id() as i32)]));
        let status = |of: &std::process::Child| std::fs::read_to_string(format!("/proc/{}/status", of.id())).unwrap();
        assert!(is_dead(&status(&dead)) && !is_dead(&status(&looks_dead)));

        kill_left_behind(None);
        assert_eq!(waitpid(None, Some(WaitPidFlag::WNOHANG)), Err(Errno::ECHILD));
    }
}
