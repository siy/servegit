#!/usr/bin/env python3
"""servegit-runner: claim a build job, run one command on its commit, report the verdict.

servegit-runner.py --server http://127.0.0.1:8080 --git ssh://git@127.0.0.1:2222 \\
    --token-file FILE --ssh-key FILE --work DIR (--build-user USER | --command-isolates) \\
    [--repo ORG/NAME] [--name NAME] [--time-limit SECS] [--until TIME] -- COMMAND...

COMMAND runs in a new working copy of the commit. Its end is the verdict:
  0      green
  75     the machine is at fault, not the commit: the job goes to another runner
  other  red, and so is a build that passes the time limit
Its environment is PATH, HOME, LANG, SERVEGIT_JOB, SERVEGIT_KIND, SERVEGIT_PROFILE, SERVEGIT_BASE, SERVEGIT_COMMIT
and SERVEGIT_FAILED_TESTS, nothing else. For jobs with an expected failure it writes the failed tests, one name
per line, into the file $SERVEGIT_FAILED_TESTS, which is there already and cannot be replaced.

A build is code that nobody may have read, and the token of this program can report any verdict. So one of these
has to be said:
  --build-user USER    This program is started by root; COMMAND, and git in the working copy, run as USER, who can
                       neither read the token or the SSH key nor touch this program. It does not start if USER can,
                       or if USER may use a container engine, for that is to be root. USER is there for builds only:
                       EVERY process of USER is killed before and after each build. Two runners on one machine need
                       two of them.
  --command-isolates   Your word that COMMAND itself keeps the build away; nothing is checked. If it does not, or
                       if the build itself may use a container engine, a build can read the credentials of this
                       machine: the token of this runner must then never carry the kind queue_stage.
git goes over ssh with the key --ssh-key and no other; $GIT_SSH_COMMAND may say more about how.

SIGTERM ends the present build without a verdict, and its job goes to another runner. SIGUSR1, and the moment --until
(2030-01-31T18:00, local time unless it says another), let the present job end with its verdict and take no new one.
All three end this program with exit code 0.

One process builds one job at a time; start as many as the machine can bear, each with a --work of its own.
Linux only. No process of a build outlives it, even when this program is killed: a build that starts
something elsewhere (a container, say) has to end it on SIGTERM, for which it gets 10 seconds.
"""

import argparse
import ctypes
import datetime
import fcntl
import json
import os
import pathlib
import pwd
import re
import select
import shlex
import signal
import socket
import stat
import subprocess
import sys
import time
import urllib.error
import urllib.request

POLL_SECS = 2
BEAT_SECS = 10
GRACE_SECS = 10
GIT_LIMIT_SECS = 1800
REPORT_FOR_SECS = 600
LOG_BYTES = 8 * 1024 * 1024
MACHINE_FAULT = 75


class Stop(Exception):
    """The build ends without a verdict; the text says why."""


class MachineFault(Stop):
    """Another runner should try."""


class Cancelled(Stop):
    pass


class Lost(Stop):
    """The job is no longer ours."""


def say(text):
    print(text, flush=True)


# ---- processes: nothing of a build is left behind -------------------------------------------


def adopt_orphans():
    """Make this process the parent of every descendant whose own parent has ended."""
    pr_set_child_subreaper = 36
    if ctypes.CDLL(None, use_errno=True).prctl(pr_set_child_subreaper, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "prctl")


def left_behind(user):
    """The descendants of this process, and every process of the build user."""
    children, found = {}, set()
    for status in pathlib.Path("/proc").glob("[0-9]*/status"):
        try:
            field = dict(line.split(":", 1) for line in status.read_text(errors="replace").splitlines())
            pid, parent, uids, state = int(status.parent.name), int(field["PPid"]), field["Uid"].split(), field["State"]
        except (OSError, KeyError, ValueError):
            continue
        children.setdefault(parent, []).append(pid)
        if user and str(user.pw_uid) in uids and state.split()[0] != "Z":
            found.add(pid)
    todo = [os.getpid()]
    while todo:
        new = children.get(todo.pop(), [])
        found.update(new)
        todo += new
    return found


def kill_left_behind(user=None):
    while found := left_behind(user):
        try:
            helper = os.fork() if user else None
        except OSError:
            helper = None  # too many processes, the loop below makes room
        if helper == 0:
            # All at once, so that no process can fork itself away. The kernel lets nobody look into
            # this child: it has changed its user and started no program since.
            try:
                os.setuid(user.pw_uid)
                os.kill(-1, signal.SIGKILL)
            finally:
                os._exit(0)
        if helper:
            # Until it has ended, or the next look would find it. A build could stop it: then it is killed.
            end = time.monotonic() + 1
            while not os.waitpid(helper, os.WNOHANG)[0]:
                if time.monotonic() > end:
                    os.kill(helper, signal.SIGKILL)
                time.sleep(0.001)
        for pid in found:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
        try:
            while os.waitpid(-1, os.WNOHANG)[0]:
                pass
        except ChildProcessError:
            pass
        time.sleep(0.02)


def no_new_privileges():
    """No program started from here on gets another user or group by its set-user-ID bit (sudo, crontab)."""
    pr_set_no_new_privs = 38
    if ctypes.CDLL(None, use_errno=True).prctl(pr_set_no_new_privs, 1, 0, 0, 0) != 0:
        raise OSError(ctypes.get_errno(), "prctl")


def become(user):
    """What Popen needs to start a program as the build user: its own group only, no way back."""
    if user is None:
        return {}
    return {"user": user.pw_uid, "group": user.pw_gid, "extra_groups": [], "preexec_fn": no_new_privileges}


def keep(link, argv, cwd, env, log, limit, user):
    """The keeper: runs argv until it ends, the limit passes, or the runner hangs up or dies."""
    os.setsid()
    for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP, signal.SIGUSR1):
        signal.signal(sig, lambda *_: None)  # the runner decides; argv gets the default back
    adopt_orphans()
    try:
        child = subprocess.Popen(
            argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log, **become(user)
        )
    except OSError as e:
        link.send(f"cannot start {argv[0]}: {e}".encode())
        return
    end = time.monotonic() + limit
    word = None
    while word is None:
        if select.select([link], [], [], 0.1)[0]:
            word = "stopped"
        elif child.poll() is not None:
            word = str(child.returncode)
        elif time.monotonic() > end:
            word = "limit"
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(GRACE_SECS)
        except subprocess.TimeoutExpired:
            pass
    kill_left_behind(user)
    try:
        link.send(word.encode())
    except OSError:
        pass  # the runner is dead


def run(argv, cwd, env, log, limit, while_waiting, user=None):
    """Run argv under a keeper, as `user` or as ourselves. Returns its exit code, or None when the limit passed."""
    ours, theirs = socket.socketpair()
    if os.fork() == 0:
        try:
            ours.close()
            keep(theirs, argv, cwd, env, log, limit, user)
        finally:
            os._exit(0)
    theirs.close()
    try:
        while not select.select([ours], [], [], 0.5)[0]:
            while_waiting()
        word = ours.recv(4096).decode()
    except BaseException:
        ours.shutdown(socket.SHUT_WR)
        ours.recv(4096)  # until the keeper has cleared up
        raise
    finally:
        ours.close()
        kill_left_behind(user)  # the keeper itself, and its children if it was killed
    if word == "limit":
        return None
    if word.lstrip("-").isdigit():
        return int(word)
    raise MachineFault(word or "the keeper of the build was killed")


# ---- the server -----------------------------------------------------------------------------


class Server:
    def __init__(self, url, token):
        self.url, self.token = url.rstrip("/"), token

    def post(self, path, body):
        """Returns (status, answer). Raises OSError when the server cannot be reached."""
        req = urllib.request.Request(
            f"{self.url}/api/v1/jobs/{path}",
            data=json.dumps(body).encode(),
            headers={"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                text = resp.read()
                return resp.status, json.loads(text) if text else None
        except urllib.error.HTTPError as e:
            if e.code >= 500:
                raise
            return e.code, e.read().decode(errors="replace")


class Runner:
    def __init__(self, args):
        self.args = args
        self.server = Server(args.server, args.token_file.read_text().strip())
        self.user = args.build_user
        self.copy = args.work / "copy"
        self.log_file = args.work / "log"
        self.failed_file = args.work / "failed-tests"
        self.stopping = False
        self.last_job = False

    def stop(self, *_):
        self.stopping = True

    def drain(self, *_):
        self.last_job = True

    def serve(self):
        while not (self.stopping or self.last_job or time.time() >= self.args.until):
            try:
                status, claimed = self.server.post("claim", {"worker_id": self.args.name, "repo": self.args.repo})
            except OSError as e:
                say(f"server not reached: {e}")
                status = None
            if status == 200:
                self.do_job(claimed)
            else:
                if status not in (204, None):
                    say(f"claim refused: {status} {claimed}")
                time.sleep(POLL_SECS)

    def do_job(self, claimed):
        job = claimed["job"]
        who = {"worker_id": self.args.name, "lease_token": claimed["lease_token"]}
        say(f"job {job['id']}: {job['repo']} {job['head_oid']}")
        report = {"outcome": "completed", "variant_results": []}
        with open(self.log_file, "wb") as log:
            try:
                for variant in job["variants"]:
                    report["variant_results"].append(self.build(job, who, variant, log))
            except Lost as e:
                say(f"job {job['id']}: given up, {e}")
                return
            except Cancelled:
                report = {"outcome": "cancelled"}
            except (MachineFault, OSError, subprocess.SubprocessError) as e:
                report = {"outcome": "infra_error", "first_error": str(e)}
        self.report(job["id"], {**who, **report, "log": self.log_tail()})

    def build(self, job, who, variant, log):
        def write(text):
            log.write(f"==> {text}\n".encode())
            log.flush()

        next_beat = 0

        def alive():
            nonlocal next_beat
            if self.stopping:
                raise MachineFault("the runner was stopped")
            if time.monotonic() < next_beat:
                return
            next_beat = time.monotonic() + BEAT_SECS
            try:
                status, answer = self.server.post(f"{job['id']}/heartbeat", who)
            except OSError as e:
                say(f"job {job['id']}: no answer to a heartbeat: {e}")
                return
            if status != 200:
                raise Lost(answer)
            if answer["cancelled"]:
                raise Cancelled("cancelled")

        def step(what, argv, cwd=None, env=None, user=None):
            if run(argv, cwd, env, log, GIT_LIMIT_SECS, alive, user) != 0:
                raise MachineFault(f"{what} failed")

        commit = variant["commit_oid"]
        write(f"{variant['name']}: {commit}")
        kill_left_behind(self.user)

        # Our own copy of the repository. No build can write to it, and only here the runner's keys are used.
        # `gc` at the end of a fetch has to stay in it: what is left behind gets killed.
        bare = self.args.work / "repos" / f"{job['repo']}.git"
        git = ["git", "-C", bare, "-c", "gc.autoDetach=false", "-c", "maintenance.autoDetach=false"]
        subprocess.run(["git", "init", "-q", "--bare", bare], check=True)
        for lock in bare.rglob("*.lock"):
            lock.unlink()  # of a run that was killed; this copy is ours alone
        url = f"{self.args.git}/{job['repo']}.git"
        fetch = [*git, "fetch", "-q", "--no-tags", url, f"+{variant['target_ref']}:refs/job"]
        ssh = f"{os.environ.get('GIT_SSH_COMMAND', 'ssh')} -o IdentitiesOnly=yes -i {shlex.quote(str(self.args.ssh_key))}"
        step("git fetch", fetch, env={**os.environ, "GIT_SSH_COMMAND": ssh})
        argv = [*git, "rev-parse", "--verify", f"{commit}^{{tree}}"]
        tree = subprocess.run(argv, check=True, capture_output=True, text=True).stdout.strip()

        # The working copy is new for each build, so no hook or setting of an earlier one is in it.
        env = {
            "PATH": os.environ["PATH"],
            "HOME": self.user.pw_dir if self.user else os.path.expanduser("~"),
            "LANG": os.environ.get("LANG", "C.UTF-8"),
            "SERVEGIT_JOB": str(job["id"]),
            "SERVEGIT_KIND": job["kind"],
            "SERVEGIT_PROFILE": job["profile"],
            "SERVEGIT_BASE": job["base_oid"],
            "SERVEGIT_COMMIT": commit,
            "SERVEGIT_FAILED_TESTS": str(self.failed_file),
        }
        step("removing the last working copy", ["rm", "-rf", self.copy])
        self.copy.mkdir()
        # It lies in a folder of ours: the build can write into it, but not put a link to another file there.
        self.failed_file.unlink(missing_ok=True)
        self.failed_file.touch()
        if self.user:
            for path in (self.copy, self.failed_file):
                os.chown(path, self.user.pw_uid, self.user.pw_gid)
        script = 'git init -q . && echo "$1" > .git/objects/info/alternates && git checkout -q --detach "$2"'
        argv = ["sh", "-c", script, "sh", bare / "objects", commit]
        step("git checkout", argv, self.copy, {**env, "GIT_CONFIG_GLOBAL": "/dev/null"}, self.user)

        start = time.monotonic()
        code = run(self.args.command, self.copy, env, log, self.args.time_limit, alive, self.user)
        end = f"time limit of {self.args.time_limit} s passed" if code is None else f"exit code {code}"
        write(f"{end}, after {time.monotonic() - start:.0f} s")
        if self.stopping and code != 0:
            raise MachineFault("the runner was stopped")  # and maybe the build by the same signal
        if code == MACHINE_FAULT:
            raise MachineFault("the build says that the machine is at fault")
        with open(self.failed_file, errors="replace") as f:
            failed = [name.strip() for name in f.read(LOG_BYTES).split("\n") if name.strip()]
        # Red without a list of failed tests means: they did not all run.
        completed = code == 0 or (code is not None and bool(failed))
        return {
            "index": variant["index"],
            "commit_oid": commit,
            "tree_oid": tree,
            "test_runner_completed": completed,
            "failed_tests": failed,
            "first_error": None if code == 0 else end,
        }

    def log_tail(self):
        with open(self.log_file, "rb") as f:
            cut = max(0, f.seek(0, os.SEEK_END) - LOG_BYTES)
            f.seek(cut)
            text = f.read().decode(errors="replace")
        return f"[the first {cut} bytes are left out]\n{text}" if cut else text

    def report(self, job_id, body):
        end = time.monotonic() + REPORT_FOR_SECS
        while True:
            try:
                status, answer = self.server.post(f"{job_id}/report", body)
                say(f"job {job_id}: {answer['state'] if status == 200 else f'verdict refused: {answer}'}")
                return
            except OSError as e:
                say(f"job {job_id}: verdict not delivered: {e}")
                if self.stopping or time.monotonic() > end:
                    return
                time.sleep(POLL_SECS)


def engine_sockets():
    """The sockets on which a container engine listens, by their names."""
    engine = re.compile("docker|podman|containerd|crio|buildkit|lxd|incus")
    lines = pathlib.Path("/proc/net/unix").read_text(errors="replace").splitlines()[1:]
    paths = {line.split(None, 7)[7] for line in lines if line.count("/")}
    return sorted(path for path in paths if path.startswith("/") and engine.search(path))


def check_build_user(name, secrets, work):
    """The account of the build user, or the end of this program if it could reach one of the secrets."""
    if os.geteuid() != 0:
        sys.exit("--build-user needs a runner that is started by root")
    try:
        user = pwd.getpwnam(name)
    except KeyError:
        sys.exit(f"there is no user {name}")
    if user.pw_uid == 0:
        sys.exit("root cannot be the build user")

    def may(how, path, groups=()):
        as_user = {**become(user), "extra_groups": groups}
        return subprocess.run(["test", how, path], **as_user).returncode == 0

    for secret in secrets:
        if may("-r", secret) or secret.stat().st_uid == user.pw_uid:
            sys.exit(f"{name} can read {secret}")
    for path in engine_sockets():
        # With all groups of the account. A build has only the first of them, but who is in such a group is root.
        if may("-w", path, os.getgrouplist(name, user.pw_gid)):
            sys.exit(f"{name} can use the container engine at {path}, and with it be root on this machine")
    for folder in (work, *work.parents):
        st = folder.stat()
        if st.st_uid == user.pw_uid or (may("-w", folder) and not st.st_mode & stat.S_ISVTX):
            sys.exit(f"{name} can change {folder}, choose another --work")
    if not may("-x", work):
        sys.exit(f"{name} cannot enter {work}")
    # Held as long as this program or the keeper of its build lives.
    check_build_user.held = socket.socket(socket.AF_UNIX)
    try:
        check_build_user.held.bind(f"\0servegit-runner-build-user-{user.pw_uid}")
    except OSError:
        sys.exit(f"{name} is the build user of another runner on this machine")
    if left_behind(user):
        sys.exit(f"{name} has running processes; a build user is for builds only, each of its processes gets killed")
    return user


def moment(text):
    return datetime.datetime.fromisoformat(text).timestamp()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--server", required=True)
    p.add_argument("--git", required=True)
    p.add_argument("--token-file", required=True, type=pathlib.Path)
    p.add_argument("--ssh-key", required=True, type=pathlib.Path)
    p.add_argument("--work", required=True, type=pathlib.Path)
    how = p.add_mutually_exclusive_group(required=True)
    how.add_argument("--build-user")
    how.add_argument("--command-isolates", action="store_true")
    p.add_argument("--repo")
    p.add_argument("--name", default=f"{socket.gethostname()}-{os.getpid()}")
    p.add_argument("--time-limit", type=int, default=3600)
    p.add_argument("--until", type=moment, default=float("inf"))
    p.add_argument("command", nargs="+")
    args = p.parse_args()
    os.umask(0o022)  # the build user reads our copy of the repository
    args.work, args.token_file, args.ssh_key = (p.resolve() for p in (args.work, args.token_file, args.ssh_key))
    args.work.mkdir(parents=True, exist_ok=True)
    lock = open(args.work / "lock", "w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(f"{args.work} belongs to a runner that is alive")
    adopt_orphans()
    if args.build_user:
        args.build_user = check_build_user(args.build_user, (args.token_file, args.ssh_key), args.work)
    runner = Runner(args)
    for sig in (signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, runner.stop)
    signal.signal(signal.SIGUSR1, runner.drain)
    runner.serve()


if __name__ == "__main__":
    main()
