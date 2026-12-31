"""kill -9 at random moments under load, and after each start a look from outside at what must hold.
usage: kill.py <servegitd> <empty folder> [kills, 200] [seed]     needs git, ssh and python3; exit 0: nothing was lost
Only the server is killed; the git processes it had started live on, as they would without a service manager.
The seed fixes what is drawn (kinds of PRs, moments of the kills), not how the threads interleave."""
import collections, http.client, json, os, random, socket, subprocess, sys, threading, time, traceback, urllib.request
from lab import Lab, run, until

binary, root = sys.argv[1:3]; KILLS = int(sys.argv[3]) if len(sys.argv) > 3 else 200
seed = int(sys.argv[4]) if len(sys.argv) > 4 else random.randrange(10**6)
print('seed', seed, 'kills', KILLS, flush=True)
AWAY = (OSError, http.client.HTTPException)  # no answer: the request may have been carried out or not
STAGES = ['quick', 'full']; P = 'repos/org/mono/pulls'
# What a PR does is written in its file, so what is right is known without asking the server.
KINDS = dict(ok=60, red=12, broken=8, shaky=8, shared=6, unapproved=6)
lock = threading.Lock(); over = threading.Event(); writers_over = threading.Event(); faults = []; n = collections.Counter()

def fault(text):
    with lock: faults.append(text)
    print('FAULT', text, flush=True)

def free_port():
    while True:
        port = random.SystemRandom().randrange(20000, 32000)
        try:
            for p in (port, port + 1):
                with socket.socket() as s: s.bind(('127.0.0.1', p))
            return port
        except OSError: pass

os.makedirs(root); mirror, plain = f'{root}/mirror.git', f'{root}/plain'
run('git', 'init', '-q', '-b', 'main', plain)
for i in range(50):
    with open(f'{plain}/f{i}.txt', 'w') as f: f.write(f'{i}\n' * 20)
run('git', 'add', '.', cwd=plain); run('git', 'commit', '-qm', 'start', cwd=plain); run('git', 'clone', '-q', '--bare', plain, mirror)
lab = Lab(binary, f'{root}/lab', mirror, port=free_port(), config=dict(
    approval_rules=[dict(path_glob='**', required_count=1)], lease_timeout_secs=10,
    queue=dict(max_batch_size=6, stages=[dict(name=s, profile=s) for s in STAGES])))
ws = [lab.writer(f'w{i}') for i in range(6)]; tok = lab.runner(); c = lab.work(); start = lab.main()
lab.api('POST', 'repos/org/mono/flaky-tests', dict(test_name='t::shaky', expires_in_secs=86400))
with open(lab.conf) as f: conf = f.read()

class PR:
    def __init__(self, k, kind, writer, parent):
        self.k, self.kind, self.w, self.parent = k, kind, writer, parent
        self.number = None; self.branch = f'w/{k}'; self.path = 'f0.txt' if kind == 'shared' else f'pr/{k}.txt'
        self.approved = set()  # the blobs an approval was asked for
        self.enqueued = self.conflict = False; self.end = None
blobs, by_number, pushed, green = {}, {}, {}, set()  # pushed: branch -> [answered, tried since]

def again(f, what):
    """until there is an answer"""
    t = time.time()
    while time.time() - t < 120:
        try: return f()
        except AWAY: n['unanswered calls'] += 1; time.sleep(.05)
    fault(f'no answer within 120 s: {what}'); raise SystemExit

def push(pr, commit):
    with lock: pushed.setdefault(pr.branch, [None, []])[1].append(commit)
    for _ in range(400):
        r = lab.push(pr.w, f'{commit}:refs/heads/{pr.branch}', cwd=c, ok=False)
        if r.returncode == 0:
            with lock: pushed[pr.branch] = [commit, []]
            n['pushes'] += 1; return
        n['push retries'] += 1; time.sleep(.1)
    fault(f'push of {pr.branch} never got through: {r.stderr[-300:]}'); raise SystemExit

def open_pr(pr):
    body = dict(title=f'feat: {pr.kind} {pr.k}', head_branch=pr.branch, base_branch='main', depends_on_pr=pr.parent and pr.parent.number)
    def once():
        there = lab.api('GET', f'{P}?head_branch={pr.branch}', token=pr.w['token'])
        if there: return there[0]
        new = lab.api('POST', P, body, pr.w['token'], ok=False)
        # the parent may have landed since: then the PR is one for main like any other
        return lab.api('POST', P, dict(body, depends_on_pr=None), pr.w['token']) if isinstance(new, tuple) else new
    pr.number = again(once, 'open a PR')['number']
    with lock: by_number[pr.number] = pr

def approve(pr, commit, blob, rnd):
    with lock: pr.approved.add(blob)
    who = rnd.choice([w for w in ws if w is not pr.w])
    for _ in range(100):
        r = again(lambda: lab.api('POST', f'{P}/{pr.number}/approve', dict(expected_head_oid=commit), who['token'], ok=False), 'approve')
        if not isinstance(r, tuple): n['approvals'] += 1; return True
        now = again(lambda: lab.api('GET', f'{P}/{pr.number}', token=pr.w['token']), 'read a PR')
        if now['state'] == 'merged': return False
        commit = now.get('restacked_oid') or commit  # its parent landed: the server moved it, and takes an approval of the new head only
        time.sleep(.1)
    fault(f'approval of #{pr.number} ({pr.kind}) refused: {r}'); return False

def lab_state(pr): return again(lambda: lab.api('GET', f'{P}/{pr.number}', token=pr.w['token']), 'read a PR')['state']

def version(pr, parent_commit, v):
    text = f'{pr.kind} {pr.k} {v}\n' + ('' if pr.path != 'f0.txt' else '0\n' * 19)
    commit = lab.commit(c, parent_commit, {pr.path: text}, f'{pr.kind} {pr.k} {v}')
    blob = run('git', 'rev-parse', f'{commit}:{pr.path}', cwd=c)
    with lock: blobs[blob] = pr
    return commit, blob

numbers = iter(range(10**9))
def write(i):
    rnd = random.Random(seed * 1000 + i); last = None
    while not writers_over.is_set():
        with lock: waiting = sum(1 for p in by_number.values() if p.enqueued and not p.end and p.kind != 'unapproved'); k = next(numbers)
        if waiting > 30: time.sleep(.2); continue
        kind = rnd.choices(list(KINDS), KINDS.values())[0]
        parent = last if last and not last[0].end and last[0].kind != 'shared' and rnd.random() < .15 else None
        pr = PR(k, kind, ws[i], parent and parent[0])
        commit, blob = version(pr, parent[1] if parent else start, 1)
        push(pr, commit); open_pr(pr)
        ok = kind == 'unapproved' or approve(pr, commit, blob, rnd)
        if ok:
            r = again(lambda: lab.api('POST', f'{P}/{pr.number}/enqueue', dict(priority=rnd.choice([0, 0, 0, 5])), pr.w['token'], ok=False), 'enqueue')
            if not isinstance(r, tuple): n['enqueues'] += 1; pr.enqueued = True
            elif lab_state(pr) != 'merged': fault(f'enqueue of #{pr.number} refused: {r}')
        last = (pr, commit)
        if kind == 'ok' and rnd.random() < .15:  # another head: the approval falls and is given again
            commit, blob = version(pr, commit, 2); push(pr, commit)
            if lab_state(pr) != 'merged': approve(pr, commit, blob, rnd)
            last = None
        time.sleep(rnd.random() * .6)

def work(i):
    """a runner; its verdict comes from the files in the tree"""
    rnd = random.Random(seed * 1000 + 100 + i)
    while not over.is_set():
        try: b = lab.claim(tok)
        except AWAY: time.sleep(.05); continue
        if not b: time.sleep(.05); continue
        if rnd.random() < .02: n['runners gone'] += 1; continue
        time.sleep(rnd.random() * .3)
        job = b['job']; commit = job['variants'][0]['commit_oid']; meta = job['meta']
        prs = [blobs[x.split()[2]] for x in run('git', 'ls-tree', '-r', commit, 'pr/', cwd=lab.repo).splitlines()]
        failed = [f't::{p.k}' for p in prs if p.kind == 'red']; errors = [f'error: {p.path}: does not compile' for p in prs if p.kind == 'broken']
        if any(p.kind == 'shaky' and p.number in meta['prs'] for p in prs) and not meta['flaky_retry']: failed.append('t::shaky')
        last = not failed and not errors and meta['stage'] == len(STAGES) - 1
        if last:
            with lock: green.add(commit)
        n['red verdicts' if failed or errors else 'green verdicts'] += 1
        again(lambda: lab.report(tok, b, failed, errors, ok=False), 'report')

def save():
    while not over.is_set():
        time.sleep(1)
        ask = urllib.request.Request(f'http://127.0.0.1:{lab.http}/api/v1/backup', method='POST', headers={'Authorization': 'Bearer ' + lab.admin})
        try:
            with urllib.request.urlopen(ask, timeout=60) as r, open(f'{root}/part.tar', 'wb') as f:
                while x := r.read(1 << 16): f.write(x)
            os.replace(f'{root}/part.tar', f'{root}/backup.tar'); n['backups'] += 1
        except AWAY: n['backups cut off'] += 1

seen, tip, landed = 0, start, []
def read_events():
    global seen, tip
    while events := lab.api('GET', f'events?since={seen}&limit=500&repo=org/mono'):
        for e in events:
            seen, d = e['seq'], e['payload']
            if e['event_type'] == 'branch.landed':
                if d['old_oid'] != tip: fault(f'the landing record jumps: {tip} to {d}')
                tip = d['new_oid']; landed.append(d); n['landings'] += 1; look_at_landing(d)
            elif e['event_type'] == 'queue.evicted':
                pr = by_number[d['pr_number']]; pr.end = 'evicted'; n['evicted'] += 1
                if 'no verdict after' in json.dumps(d['details']): n['evicted, no verdict'] += 1
                elif not (pr.kind in ('red', 'broken') or (pr.kind == 'shared' and d['reason'] == 'merge_conflict')):
                    fault(f'#{pr.number} ({pr.kind}) was put out: {d}')
            elif e['event_type'] == 'pr.restack_conflict': by_number[int(e['entity_id'])].conflict = True  # its author's turn
            elif e['event_type'] == 'queue.dequeued': fault(f'left the queue: {d}')

def look_at_landing(d):
    git = lambda *a: run('git', *a, cwd=lab.repo)
    if d['new_oid'] not in green: fault(f'main became {d["new_oid"]}, whose last stage was not reported green')
    commits = git('rev-list', '--reverse', '--first-parent', f'{d["old_oid"]}..{d["new_oid"]}').split()
    if len(commits) != len(d['merged_prs']): fault(f'{len(commits)} commits for {d}')
    for commit, number in zip(commits, d['merged_prs']):
        changed = [x.split() for x in git('diff-tree', '-r', f'{commit}~1', commit).splitlines()]
        pr = blobs.get(changed[0][3]) if len(changed) == 1 else None
        if not pr: fault(f'commit {commit} of #{number} is not the change of one PR: {changed}'); continue
        if changed[0][3] not in pr.approved: fault(f'#{number} ({pr.kind}) landed without an approval of this content')
        if pr.kind in ('red', 'broken', 'unapproved'): fault(f'#{number} ({pr.kind}) landed')
        pr.end = 'merged'; n['merged'] += 1

def check():
    with lock:
        answered = {b: x[0] for b, x in pushed.items() if x[0]}
        waiting = [p for p in by_number.values() if p.enqueued and not p.end]
    refs = dict(x.split()[::-1] for x in run('git', 'for-each-ref', '--format=%(objectname) %(refname:lstrip=2)', 'refs/heads', cwd=lab.repo).splitlines())
    with lock: later = {b: x[1] + [x[0]] for b, x in pushed.items()}
    for b, oid in answered.items():
        if refs.get(b) != oid and refs.get(b) not in later[b]: fault(f'an answered push is lost: {b} should be {oid}, is {refs.get(b)}')
    row = {e['pr_number'] for e in lab.api('GET', 'repos/org/mono/queue?branch=main')['entries']}
    def agree():
        now = lab.main(); read_events(); return tip == now
    try: until(agree, 'the landing record names main', 20)
    except RuntimeError as e: fault(f'{e}: record {tip}, main {lab.main()}')
    for p in waiting:
        if p.number not in row and not p.end: fault(f'an answered enqueue is lost: #{p.number} ({p.kind})')
    for i in range(3):  # beside a running repack fsck may miss a file that was just moved into a pack
        r = run('git', 'fsck', '--full', '--no-dangling', cwd=lab.repo, ok=False)
        if r.returncode == 0: break
        n['fsck again'] += 1; print('fsck is asked again, it said:', (r.stdout + r.stderr)[-300:], flush=True); time.sleep(1)
    else: fault(f'fsck: {(r.stdout + r.stderr)[-600:]}')

def boot():
    """as a service manager would: again until it stays"""
    with open(lab.conf, 'w') as f: f.write(conf + f'repack_hour_utc = {time.gmtime().tm_hour}\n')  # each start repacks at once
    t = time.time()
    while True:
        try: lab.start(); break
        except RuntimeError as e:
            n['starts refused'] += 1; time.sleep(.1)
            if time.time() - t > 60: fault(f'no start within 60 s: {e}'); raise
    n['longest until up, ms'] = max(n['longest until up, ms'], int((time.time() - t) * 1000))

def loop(f, *a):
    try: f(*a)
    except Exception: fault(f'{f.__name__}: {traceback.format_exc()[-900:]}')

threads = [threading.Thread(target=loop, args=(f, *a), daemon=True) for f, a in [(write, (i,)) for i in range(6)] + [(work, (i,)) for i in range(3)] + [(save, ())]]
lab.d.kill(); lab.d.wait(); boot()
for t in threads: t.start()
rnd = random.Random(seed); began = time.time()
for k in range(1, KILLS + 1):
    time.sleep(rnd.random() * 1.5); lab.d.kill(); lab.d.wait()
    if rnd.random() < .2 and k < KILLS:  # also while it starts
        with open(lab.log.name, 'ab') as log:
            d = subprocess.Popen([lab.bin, '--config', lab.conf, 'serve'], stdout=log, stderr=log); time.sleep(rnd.random() * .3); d.kill(); d.wait(); n['kills while starting'] += 1
    boot(); check()
    if k % 20 == 0: print(k, 'kills', round(time.time() - began), 's', dict(n), flush=True)
    if len(faults) > 5: break
writers_over.set()
for t in threads[:6]: t.join(130)

def left():
    """who may wait for ever: a PR without approval, one in conflict with what its parent became, one whose parent does not land"""
    read_events(); out = []
    for e in lab.api('GET', 'repos/org/mono/queue?branch=main')['entries']:
        p = by_number[e['pr_number']]; q = p.parent
        fine = ((p.kind == 'unapproved' or p.conflict) and e.get('waiting_reason') == 'approval_required') or (q and not_landing(q))
        if not fine: out.append((p.number, p.kind, e['state'], e.get('waiting_reason')))
    return out
def not_landing(p):  # a child waits with its parent
    return p.kind == 'unapproved' or p.conflict or bool(p.end and p.end != 'merged') or bool(p.parent and not_landing(p.parent))
try: until(lambda: not left(), 'the queue is empty', 180, .3)
except RuntimeError as e: fault(f'{e}: {left()[:10]}')
over.set()
for t in threads[6:]: t.join(70)
check()
main = run('git', 'rev-list', '--first-parent', f'{start}..{lab.main()}', cwd=lab.repo).split()
states = {}
for number, pr in by_number.items():
    p = lab.api('GET', f'{P}/{number}'); states[number] = p['state']
    if (p['state'] == 'merged') != (p.get('merged_commit_oid') in main): fault(f'#{number} is {p["state"]}, its commit {p.get("merged_commit_oid")}')
if len(main) != list(states.values()).count('merged') or len(main) != n['merged']: fault(f'{len(main)} commits on main, {n["merged"]} PRs in the record')
if n['backups']:
    r = run(binary, 'backup', 'verify', '--archive', f'{root}/backup.tar', ok=False)
    if r.returncode: fault(f'the last whole backup: {(r.stdout + r.stderr)[-400:]}')
lab.stop()
print(json.dumps(dict(seed=seed, kills=KILLS, secs=round(time.time() - began), PRs=len(by_number), faults=len(faults), **n)), flush=True)
sys.exit(bool(faults))
