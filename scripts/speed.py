"""Speed with our size. usage: speed.py <servegitd> <empty folder> <mirror.git> [waiting PRs, 200]"""
import sys, threading, time
from lab import Lab, run, show, timed, together
binary, root, mirror = sys.argv[1:4]; N = int(sys.argv[4]) if len(sys.argv) > 4 else 200
lab = Lab(binary, root, mirror, config=dict(approval_rules=[dict(path_glob='**', required_count=1)]))
print('refs', len(run('git', 'for-each-ref', cwd=lab.repo).split('\n')), 'start', round(lab.up, 2), 's', flush=True)
ws = [lab.writer(f'w{i}') for i in range(25)]; reader = lab.writer('reader')
c = lab.work(); main = run('git', 'rev-parse', 'refs/heads/main', cwd=c)
heads = together(8, lambda i: lab.commit(c, main, {f'probe/p{i}.txt': f'{i}\n'}, f'feat: probe {i}'), range(N))
P = 'repos/org/mono/pulls'
def push(i): return timed(lab.push, ws[i % 25], f'{heads[i]}:refs/heads/probe/{i}', cwd=c)[0]
def fetch(i):
    d = f'{root}/fetch{i}'; run('git', 'init', '-q', '--bare', d)
    return timed(run, 'git', 'fetch', '-q', '--depth', '1', lab.url, 'refs/heads/main', cwd=d, env=lab.git_ssh(reader))[0]
show('push, one alone', [push(i) for i in range(5)])
box = {}
t = threading.Thread(target=lambda: box.update(f=together(16, fetch, range(16)))); t.start()
show('push, 25 writers, 16 fetches beside', together(25, push, range(5, N))); t.join(); show('fetch depth 1, 16 at once', box['f'])
def opened(i): return timed(lab.api, 'POST', P, dict(title=f'feat: probe {i}', body='', head_branch=f'probe/{i}', base_branch='main'), ws[i % 25]['token'])
o = together(4, opened, range(N)); show('open a PR, 4 at once', [x[0] for x in o]); nums = [x[1]['number'] for x in o]
show('approve, 4 at once', [x[0] for x in together(4, lambda i: timed(lab.api, 'POST', f'{P}/{nums[i]}/approve', dict(expected_head_oid=heads[i]), reader['token']), range(N))])
lat = [timed(lab.api, 'POST', f'{P}/{nums[i]}/enqueue', dict(priority=0), ws[i % 25]['token'])[0] for i in range(N)]
show('enqueue, one by one, all', lat); show('enqueue, the last 20', lat[-20:])
show('approve again with all waiting', [timed(lab.api, 'POST', f'{P}/{nums[-i]}/approve', dict(expected_head_oid=heads[-i]), reader['token'])[0] for i in range(1, 11)])
show('queue status', [timed(lab.api, 'GET', 'repos/org/mono/queue?branch=main')[0] for _ in range(10)])
show('push with all waiting', [timed(lab.push, ws[0], f'{heads[0]}:refs/heads/again/{k}', cwd=c)[0] for k in range(5)])
lab.stop()
