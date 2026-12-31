"""A servegit under test: starts it on a copy of a mirror, with made-up writers. Used by speed.py and day.py. Runs inside the build container."""
import atexit, concurrent.futures as cf, json, os, signal, subprocess, time, urllib.error, urllib.request

ENV = dict(os.environ, GIT_CONFIG_GLOBAL='/dev/null', GIT_CONFIG_NOSYSTEM='1', GIT_TERMINAL_PROMPT='0')
for w in ('AUTHOR', 'COMMITTER'): ENV[f'GIT_{w}_NAME'] = 'lab'; ENV[f'GIT_{w}_EMAIL'] = 'lab@localhost'

def run(*a, cwd=None, env=None, ok=True, data=None):
    r = subprocess.run(a, cwd=cwd, env={**ENV, **(env or {})}, input=data, capture_output=True, text=True)
    if ok and r.returncode: raise RuntimeError(f'{" ".join(a)[:200]}: {r.returncode}: {r.stderr[-600:]}')
    return r.stdout.strip() if ok else r

class Lab:
    def __init__(self, binary, root, mirror, port=18080, config=None):
        self.bin, self.root, self.mirror, self.http, self.ssh = binary, root, mirror, port, port + 1
        self.data, self.conf, self.d = f'{root}/data', f'{root}/conf.toml', None
        os.makedirs(root); atexit.register(lambda: self.d and self.d.poll() is None and self.d.kill())
        with open(self.conf, 'w') as f:
            f.write(f'data_dir = "{self.data}"\nhttp_addr = "127.0.0.1:{self.http}"\nssh_addr = "127.0.0.1:{self.ssh}"\ndefault_org = "org"\nreconcile_interval_secs = 5\n')
        out = run(self.bin, '--config', self.conf, 'init-admin')
        self.admin = json.loads(out[out.index('{'):])['token']
        self.start()
        self.api('POST', 'repos', dict(name='mono', config=config or {}))
        self.stop()
        self.repo = run('sh', '-c', f'ls -d {self.data}/repos/org/mono.git {self.data}/*/org/mono.git 2>/dev/null | head -1')
        # every ref of the mirror, the old pull refs out of the way of our own
        run('git', 'fetch', '-q', '--no-tags', mirror, '+refs/heads/*:refs/heads/*', '+refs/tags/*:refs/tags/*', '+refs/pull/*:refs/archive/pull/*', cwd=self.repo)
        run('git', 'pack-refs', '--all', cwd=self.repo)
        self.start()

    def start(self):
        self.log = open(f'{self.root}/server.log', 'ab')
        self.d = subprocess.Popen([self.bin, '--config', self.conf, 'serve'], stdout=self.log, stderr=self.log, env={**ENV, 'RUST_LOG': 'warn'})
        t = time.time()
        while time.time() - t < 120:
            try: urllib.request.urlopen(f'http://127.0.0.1:{self.http}/healthz', timeout=2).read(); self.up = time.time() - t; return
            except OSError: time.sleep(.05)
            if self.d.poll() is not None: raise RuntimeError('the server ended: see server.log')
        raise RuntimeError('the server does not answer')

    def stop(self, how=signal.SIGINT):
        self.d.send_signal(how); return self.d.wait(60)

    def api(self, method, path, body=None, token=None, ok=True, timeout=120):
        q = urllib.request.Request(f'http://127.0.0.1:{self.http}/api/v1/{path}', method=method, data=None if body is None else json.dumps(body).encode(),
                                   headers={'Authorization': 'Bearer ' + (token or self.admin), 'Content-Type': 'application/json'})
        try:
            with urllib.request.urlopen(q, timeout=timeout) as r: b = r.read(); return json.loads(b) if b else None
        except urllib.error.HTTPError as e:
            b = e.read().decode()
            if ok: raise RuntimeError(f'{method} {path}: {e.code} {b[:300]}')
            return e.code, b

    def writer(self, name, role='write', scopes=None):
        self.api('POST', 'principals', dict(name=name, kind='agent', is_admin=False))
        key = f'{self.root}/{name}.key'
        run('ssh-keygen', '-q', '-t', 'ed25519', '-N', '', '-f', key)
        self.api('POST', f'principals/{name}/ssh-keys', dict(title=name, public_key=open(key + '.pub').read().strip()))
        self.api('PUT', f'repos/org/mono/members/{name}', dict(role=role))
        tok = self.api('POST', f'principals/{name}/tokens', dict(name='lab', scopes=scopes or ['repo:read', 'repo:write']))['token']
        return dict(name=name, key=key, token=tok)

    def git_ssh(self, w): return {'GIT_SSH_COMMAND': f'ssh -i {w["key"]} -p {self.ssh} -o IdentitiesOnly=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR'}
    url = 'ssh://git@127.0.0.1/org/mono.git'
    def push(self, w, *specs, cwd, ok=True): return run('git', 'push', '-q', self.url, *specs, cwd=cwd, env=self.git_ssh(w), ok=ok)

    def work(self):
        """a bare clone that borrows the mirror's objects: made-up commits come from here"""
        c = f'{self.root}/work.git'; run('git', 'clone', '-q', '--bare', '--shared', self.mirror, c); return c

    def commit(self, c, parent, files, msg):
        idx = {'GIT_INDEX_FILE': f'{self.root}/idx-{os.getpid()}-{time.time_ns()}'}
        run('git', 'read-tree', parent, cwd=c, env=idx)
        for p, text in files.items():
            run('git', 'update-index', '--add', '--cacheinfo', f'100644,{run("git", "hash-object", "-w", "--stdin", cwd=c, data=text)},{p}', cwd=c, env=idx)
        tree = run('git', 'write-tree', cwd=c, env=idx); os.unlink(idx['GIT_INDEX_FILE'])
        return run('git', 'commit-tree', tree, '-p', parent, '-m', msg, cwd=c)

def timed(f, *a, **k):
    t = time.time(); r = f(*a, **k); return time.time() - t, r

def show(name, xs, **more):
    xs = sorted(xs); print(json.dumps(dict(step=name, n=len(xs), median=round(xs[len(xs) // 2], 3), p95=round(xs[int(len(xs) * .95)], 3), max=round(xs[-1], 3), **more)), flush=True)

def together(n, f, items):
    with cf.ThreadPoolExecutor(n) as ex: return list(ex.map(f, items))
