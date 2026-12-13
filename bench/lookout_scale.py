"""How the lookout and the approver scale with the number of bots.

One socket daemon on a streaming synthetic model, P projects of T tasks
each (every project's lead subscribed to its tasks, as Sonny does), and the
companions in a bot's path: `sonny lookout` and `sonny approver`. Phases:

- idle: the lookout's start (until every lead is seated), RSS and CPU idle;
- load: every task runs back-to-back turns that stream K deltas MS apart;
  lookout and daemon CPU, how late each lead hears that a turn ended, and
  whether the daemon dropped the lookout for falling behind;
- restart: the lookout started again over the whole log, until it is live;
  with `--under-way`, one more task of the first project runs one turn
  from before the load until after the restart, so a lookout that starts
  again behind it has everything since to take up (as a turn left waiting
  on the person does);
- approver: every task makes one gated shell call at once; how many the
  approver allowed, and how many timed out, at a judge that takes J ms.

Run from the repo root after `cargo build --release --workspace --bins`:
    python3 -m bench.lookout_scale --projects 10 --tasks 10 --out /tmp/x
The model runs as its own process (`--model PORTFILE`), so its CPU is not
counted against the companions. macOS CPU and RSS sampling uses psutil.
Only Linux reports changes in the set of socket descriptors.
"""
import argparse
import asyncio
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.events import nearest_rank, percentiles  # noqa: E402

TICK = os.sysconf('SC_CLK_TCK')
PAGE = os.sysconf('SC_PAGE_SIZE')


# The model -----------------------------------------------------------------

def fnv(text):
    """FNV-1a, 64-bit, as the lookout keys its notes."""
    value = 0xcbf29ce484222325
    for byte in text.encode():
        value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    return f'{value:016x}'


def user_text(request):
    users = [i for i in request.get('input', []) if i.get('role') == 'user']
    if not users:
        return ''
    content = users[-1]['content']
    if isinstance(content, str):
        return content
    return ''.join(part.get('text', '') for part in content)


async def respond(request, writer, judge_ms):
    text = user_text(request)
    last = (request.get('input') or [{}])[-1]
    after_tool = last.get('type') == 'function_call_output'
    deltas, gap, output = ['ok'], 0.0, None
    if text.startswith('{"state"'):
        await asyncio.sleep(judge_ms / 1000)
        # The verdict's schema: one assessment per call asked. The state
        # comes first, the words that ask for the verdict after it.
        state, _ = json.JSONDecoder().raw_decode(text)
        answer = json.dumps({'assessments': [
            {'id': id, 'risk_level': 'low', 'user_authorization': 'unknown', 'outcome': 'allow',
             'rationale': ''} for id in state['assess']]})
        deltas = [answer]
    elif re.match(r'stream:\d+:\d+', text) and not after_tool:
        count, ms = re.match(r'stream:(\d+):(\d+)', text).groups()
        deltas, gap = ['word '] * int(count), int(ms) / 1000
    elif text.startswith('detach:') and not after_tool:
        # A command left running past its turn, as a lead's standing loop.
        deltas = []
        output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'detach-1',
                   'arguments': json.dumps({'command': text[7:], 'detach': True})}]
    elif re.match(r'shell(@\d+)?:', text) and not after_tool:
        # `shell@<ms>:` sets the command's timeout; plain `shell:` gives 5 s.
        timeout, command = re.match(r'shell(?:@(\d+))?:(.*)', text, re.S).groups()
        deltas = []
        output = [{'type': 'function_call', 'name': 'shell', 'call_id': 'sh-1',
                   'arguments': json.dumps({'command': command,
                                            'timeout_ms': int(timeout or 5000)})}]
    # A lead's turn on the lookout's note takes as long as a real model's
    # answer would, `--lead-ms`, so notes batch as they would behind it.
    lead_ms = int(os.environ.get('LS_LEAD_MS') or 0)
    if lead_ms and not after_tool and text.startswith(('[', 'Task updates', 'From your sources')):
        await asyncio.sleep(lead_ms / 1000)
    if os.environ.get('LS_MODEL_LOG'):
        with open(os.environ['LS_MODEL_LOG'], 'a') as log:
            log.write(json.dumps({'text': text[:200], 'last': str(last)[:200],
                                  'tools': [t.get('name') for t in request.get('tools', [])]}) + '\n')
    whole = ''.join(deltas)
    if output is None:
        output = [{'type': 'message', 'role': 'assistant',
                   'content': [{'type': 'output_text', 'text': whole}]}]
    writer.write(b'HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n'
                 b'Transfer-Encoding: chunked\r\n\r\n')

    async def frame(event):
        data = ('data: ' + json.dumps(event) + '\n\n').encode()
        writer.write(f'{len(data):x}\r\n'.encode() + data + b'\r\n')
        await writer.drain()

    await frame({'type': 'response.created', 'response': {'id': 'r'}})
    for delta in deltas:
        if gap:
            await asyncio.sleep(gap)
        await frame({'type': 'response.output_text.delta', 'delta': delta})
    await frame({'type': 'response.completed', 'response': {
        'status': 'completed', 'output': output,
        'usage': {'input_tokens': 1, 'output_tokens': 1,
                  'input_tokens_details': {'cached_tokens': 0}}}})
    writer.write(b'0\r\n\r\n')
    await writer.drain()


async def connection(reader, writer, judge_ms):
    try:
        while True:
            line = await reader.readline()
            if not line:
                return
            headers = {}
            while True:
                header = await reader.readline()
                if header in (b'\r\n', b'\n', b''):
                    break
                key, _, value = header.decode().partition(':')
                headers[key.strip().lower()] = value.strip()
            body = await reader.readexactly(int(headers.get('content-length', 0)))
            if not line.startswith(b'POST'):
                writer.write(b'HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n')
                continue
            await respond(json.loads(body), writer, judge_ms)
    except (ConnectionError, asyncio.IncompleteReadError, json.JSONDecodeError):
        pass
    finally:
        writer.close()


def model_main(port_file, judge_ms):
    async def main():
        server = await asyncio.start_server(
            lambda r, w: connection(r, w, judge_ms), '127.0.0.1', 0, backlog=4096)
        Path(port_file).write_text(str(server.sockets[0].getsockname()[1]))
        await server.serve_forever()
    asyncio.run(main())


# The daemon ----------------------------------------------------------------

class Conn:
    """One socket session: pipelined requests, replies matched by id."""

    def __init__(self, path):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(str(path))
        self.reader = self.sock.makefile('r')
        self.replies, self.events, self.live = {}, 0, 0
        self.cond = threading.Condition()
        self.next_id = 0
        self.ready = threading.Event()
        threading.Thread(target=self.read, daemon=True).start()
        self.ready.wait(10)

    def read(self):
        try:
            for line in self.reader:
                message = json.loads(line)
                if message.get('event') == 'ready':
                    self.ready.set()
                if 'id' in message and ('result' in message or 'error' in message):
                    with self.cond:
                        self.replies[message['id']] = message
                        self.cond.notify_all()
                else:
                    with self.cond:
                        self.events += 1
                        if message.get('event') == 'follow_live':
                            self.live += 1
                            self.cond.notify_all()
        except (OSError, ValueError):
            pass

    def many(self, requests, timeout=120):
        ids, lines = [], []
        for op, params in requests:
            self.next_id += 1
            ids.append(self.next_id)
            lines.append(json.dumps({'id': self.next_id, 'op': op, **params}))
        for at in range(0, len(lines), 256):
            self.sock.sendall(('\n'.join(lines[at:at + 256]) + '\n').encode())
        deadline = time.monotonic() + timeout
        with self.cond:
            while not all(i in self.replies for i in ids):
                if not self.cond.wait(deadline - time.monotonic()):
                    raise TimeoutError(f'{sum(i not in self.replies for i in ids)} replies missing')
            return [self.replies.pop(i) for i in ids]

    def request(self, op, **params):
        return self.many([(op, params)])[0]


def cpu_seconds(pid):
    if sys.platform != 'linux':
        import psutil
        times = psutil.Process(pid).cpu_times()
        return times.user + times.system
    try:
        fields = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()
        return (int(fields[11]) + int(fields[12])) / TICK
    except (FileNotFoundError, ProcessLookupError):
        return 0.0


def rss_mib(pid):
    if sys.platform != 'linux':
        import psutil
        return psutil.Process(pid).memory_info().rss / 2**20
    try:
        return int(Path(f'/proc/{pid}/statm').read_text().split()[1]) * PAGE / 2**20
    except (FileNotFoundError, ProcessLookupError):
        return 0.0


def sockets(pid):
    found = set()
    try:
        for fd in os.listdir(f'/proc/{pid}/fd'):
            try:
                link = os.readlink(f'/proc/{pid}/fd/{fd}')
            except OSError:
                continue
            if link.startswith('socket:'):
                found.add(link)
    except OSError:
        pass
    return found


class Sampler:
    """CPU seconds and peak RSS of a process over a window, and every
    socket it held: more than it started with means it connected again."""

    def __init__(self, pid):
        self.pid, self.peak, self.stop = pid, 0.0, threading.Event()
        self.start_cpu, self.start = cpu_seconds(pid), time.monotonic()
        self.first = sockets(pid) if sys.platform == 'linux' else None
        self.seen = set()
        threading.Thread(target=self.watch, daemon=True).start()

    def watch(self):
        while not self.stop.wait(.25):
            self.peak = max(self.peak, rss_mib(self.pid))
            if self.first is not None:
                self.seen |= sockets(self.pid)

    def done(self):
        self.stop.set()
        elapsed = time.monotonic() - self.start
        cpu = cpu_seconds(self.pid) - self.start_cpu
        return {'cpu_s': round(cpu, 2), 'cpu_pct': round(100 * cpu / elapsed, 1),
                'peak_rss_mib': round(max(self.peak, rss_mib(self.pid)), 1),
                'seconds': round(elapsed, 1),
                'new_sockets': len(self.seen - self.first) if self.first is not None else None}


class Bench:
    def __init__(self, args):
        self.args = args
        root = Path(__file__).resolve().parents[1]
        self.agent = Path(getattr(args, 'agent', None) or root / '.local/target/release/agent').resolve()
        self.sonny = Path(getattr(args, 'sonny', None) or root / '.local/target/release/sonny').resolve()
        self.out = Path(args.out).resolve()
        self.out.mkdir(parents=True, exist_ok=True)
        if any(self.out.iterdir()):
            raise FileExistsError(f'benchmark output directory must be empty: {self.out}')
        self.home = self.out / 'home'
        self.home.mkdir()
        (self.home / '.agent').mkdir()
        self.store = self.out / 'state.sqlite'
        self.tmp = Path(tempfile.mkdtemp(prefix='ls-', dir='/tmp'))
        self.socket = self.tmp / 'd.sock'
        port_file = self.tmp / 'port'
        self.model = subprocess.Popen(
            [sys.executable, '-m', 'bench.lookout_scale', '--model', str(port_file),
             '--judge-ms', str(args.judge_ms)], cwd=root, start_new_session=True)
        while not port_file.exists() or not port_file.read_text():
            if self.model.poll() is not None:
                raise RuntimeError("model did not start")
            time.sleep(.05)
        self.url = f'http://127.0.0.1:{port_file.read_text()}/v1'
        self.env = {'PATH': os.environ['PATH'], 'HOME': str(self.home)}
        self.daemon = subprocess.Popen(
            [str(self.agent), 'serve', '--store', str(self.store), '--provider',
             f'openai=responses,{self.url}', '--socket', str(self.socket),
             *(['--max-readers', str(args.readers)] if getattr(args, 'readers', None) else []),
             *getattr(args, 'daemon_flags', ())],
            stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
            stderr=open(self.out / 'daemon.err', 'w'), env=self.env, start_new_session=True)
        deadline = time.monotonic() + 10
        while True:
            try:
                self.control = Conn(self.socket)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                if time.monotonic() > deadline:
                    raise
                time.sleep(.05)
        self.lookout = None
        self.results = {'projects': args.projects, 'tasks': args.tasks,
                        'bots': args.projects * (args.tasks + 1)}

    def leads(self):
        return [f'p{p}.lead' for p in range(self.args.projects)]

    def tasks(self):
        return [f'p{p}.t{t}' for p in range(self.args.projects) for t in range(self.args.tasks)]

    def create(self, names, tools=('echo',), **extra):
        made = self.control.many([('create', {
            'bot': name, 'workspace': str(self.out), 'model': 'openai/synthetic-model',
            'instructions': 'Bench agent.', 'tools': list(tools), **extra}) for name in names])
        bad = [m for m in made if 'error' in m]
        assert not bad, bad[:3]

    def setup(self):
        started = time.monotonic()
        self.create(self.leads())
        self.create(self.tasks())
        folder = Path(str(self.store) + '.lookout')
        folder.mkdir(exist_ok=True)
        for p in range(self.args.projects):
            tasks = {'name': 'tasks', 'tasks_of': [f'p{p}.lead'], 'agents': [f'p{p}.*']}
            # Benches that set up through this one may say nothing of rules.
            if getattr(self.args, 'rules', False):
                # Every event built and matched, none held or dropped: the
                # rules' own cost, with the notes going as they would.
                tasks['filter'] = {'type': [{'anything-but': 'margin'}]}
                tasks['steer'] = {'status': ['never']}
            (folder / f'p{p}.lead.json').write_text(json.dumps({'subscriptions': [tasks]}))
        # One finished turn each lead's messages to its tasks come from: what
        # a lead writes in its tasks is no news to it, only how they end.
        firsts = self.control.many([('submit', {'bot': lead, 'request_id': 'first', 'prompt': 'hi', 'delivery': 'reject'})
                                    for lead in self.leads()])
        self.from_turn = {lead: r['result']['turn'] for lead, r in zip(self.leads(), firsts)}
        while self.busy_tasks():
            time.sleep(.2)
        if getattr(self.args, 'under_way', False):
            # Its own name, so the load's rounds never wait on it: a turn
            # streaming a word a second for a day.
            self.create(['p0.long'])
            self.control.request('submit', bot='p0.long', request_id='long', prompt='stream:86400:1000',
                                 delivery='reject', **{'from': {'bot': 'p0.lead', 'turn': self.from_turn['p0.lead']}})
        self.results['create_s'] = round(time.monotonic() - started, 2)

    def log_lines(self):
        path = Path(str(self.store) + '.lookout.jsonl')
        if not path.exists():
            return []
        # The lookout may be writing its last line as this reads: only
        # lines it has ended are whole.
        whole = path.read_text().rpartition('\n')[0]
        return [json.loads(line) for line in whole.splitlines() if line.strip()]

    def start_lookout(self, phase):
        log = open(self.out / f'lookout-{phase}.out', 'w')
        started = time.monotonic()
        before = len(self.log_lines())
        self.lookout = subprocess.Popen(
            [str(self.sonny), 'lookout', '--store', str(self.store), '--socket', str(self.socket)],
            stdin=subprocess.DEVNULL, stdout=log, stderr=log, env=self.env, start_new_session=True)
        sampler = Sampler(self.lookout.pid)
        # Seated: every lead has a lookout. Live: its cursor file moved, or a
        # quiet second passed with all seated.
        want = self.args.projects
        while time.monotonic() - started < 600:
            seated = sum(1 for line in self.log_lines()[before:] if line.get('seated'))
            if seated >= want:
                break
            time.sleep(.1)
        seated_s = time.monotonic() - started
        # Live once its CPU settles: a replay keeps it busy.
        last = cpu_seconds(self.lookout.pid)
        while time.monotonic() - started < 600:
            time.sleep(.5)
            now = cpu_seconds(self.lookout.pid)
            if now - last < .02:
                break
            last = now
        stats = sampler.done()
        return {'seated_s': round(seated_s, 2), 'busy_until_s': round(time.monotonic() - started - .5, 2),
                'start_cpu_s': stats['cpu_s'], 'start_peak_rss_mib': stats['peak_rss_mib']}

    def idle(self, seconds):
        sampler = Sampler(self.lookout.pid)
        daemon = Sampler(self.daemon.pid)
        time.sleep(seconds)
        return {'lookout': sampler.done(), 'daemon': daemon.done()}

    def load(self, seconds, with_lookout=True, rounds=None, batch_done=None):
        """Every task runs turns back to back for `seconds`, or for exactly
        `rounds` rounds when given, so two builds face the same work."""
        self.phase = getattr(self, 'phase', 0) + 1
        count, ms = self.args.deltas, self.args.delta_ms
        tasks = self.tasks()
        lookout = Sampler(self.lookout.pid) if with_lookout else None
        daemon = Sampler(self.daemon.pid)
        asked = self.lookout_requests()
        started = time.monotonic()
        submitted, n = 0, 0
        stop = started + seconds
        # Rounds: every task runs one turn, then the next round starts once
        # all have ended.
        while (n < rounds) if rounds else (time.monotonic() < stop):
            batch = [('submit', {'bot': task, 'request_id': f'{self.phase}r{n}-{task}',
                                 'prompt': f'stream:{count}:{ms}', 'delivery': 'reject',
                                 'from': {'bot': task.split('.')[0] + '.lead',
                                          'turn': self.from_turn[task.split('.')[0] + '.lead']}})
                     for task in tasks]
            n += 1
            if batch_done:
                offered_at = time.monotonic_ns()
            replies = self.control.many(batch)
            accepted = sum('result' in r for r in replies)
            submitted += accepted
            time.sleep(count * ms / 1000 * .8)
            deadline = (time.monotonic() if rounds else stop) + 600
            while (busy := self.running_tasks()) and time.monotonic() < deadline:
                time.sleep(.2)
            if batch_done:
                batch_done(offered_at, time.monotonic_ns(), len(batch), accepted, not busy)
        ran = time.monotonic() - started
        time.sleep(self.args.settle)
        result = {'submitted_turns': submitted, 'ran_s': round(ran, 1),
                  'daemon': daemon.done(),
                  'deltas_per_s': round(submitted * count / ran)}
        if lookout:
            result['lookout'] = lookout.done()
            result['lookout_alive'] = self.lookout.poll() is None
            # What the lookout asked of the daemon meanwhile (its reads,
            # notes and listings), and how long they waited there to be
            # served, as the daemon's `stats` counts the lookout's program.
            now = self.lookout_requests()
            count = now['count'] - asked['count']
            result['lookout_requests'] = {
                'count': count, 'per_s': round(count / (ran + self.args.settle), 1),
                'waited_ms': now['waited_ms'] - asked['waited_ms'],
                'waited_ms_mean': round((now['waited_ms'] - asked['waited_ms']) / count, 2)
                if count else None}
        return result

    def lookout_requests(self):
        """The requests the lookout's program made of the daemon so far, and
        how long they waited there, summed."""
        programs = self.control.request('stats')['result'].get('programs', {})
        row = programs.get('lookout', {})
        return {'count': row.get('count', 0), 'waited_ms': row.get('waited_ms', 0)}

    def running_tasks(self):
        """Tasks with a turn running or queued, as the daemon lists them."""
        busy, after = 0, None
        while True:
            page = self.control.request('bots', limit=256, after=after)['result']
            busy += sum(1 for b in page['bots'] if '.t' in b['name']
                        and (b.get('running_turn') is not None or b.get('status') in ('running', 'queued')))
            after = page.get('next_after')
            if after is None:
                return busy

    def busy_tasks(self):
        stats = self.control.request('stats')['result']
        return stats.get('active_turns', 0) + stats.get('queued_turns', 0)

    def note_delays(self, since_ms):
        """For each task turn that ended after `since_ms`: the first note
        that told it, from what the lookout logged of each note it sent.
        A note's lines are keyed `task/turn/...` by the newest turn of each
        task, and a task's turns that ended before a note are told by it as
        one line with a count, so a turn is told by the first note after it
        ended that names that task at that turn or later. Each told turn's
        wait is split into its stages: ended to the note's submit (reading
        the reply, settling, the lead resting) and submit to the lead's turn
        starting, with the slowest reply read each note waited on."""
        tasks = self.tasks()
        ended = {}
        for task, reply in zip(tasks, self.control.many(
                [('turns', {'bot': t, 'limit': 256}) for t in tasks])):
            for turn in reply.get('result', {}).get('turns', []):
                if turn.get('finished_ms') and turn['finished_ms'] >= since_ms:
                    ended[(task, turn['turn'])] = turn['finished_ms']
        # When each note reached its lead: its own turn starting, or, for a
        # note a busy lead took into its running turn (a steer, or an attach
        # its next message carried), the moment that turn absorbed it.
        started, delivered = {}, {'turn': 0, 'steered': 0}
        leads = self.leads()
        for lead, reply in zip(leads, self.control.many(
                [('messages', {'bot': l, 'limit': 256, 'newest': True}) for l in leads])):
            for message in reply.get('result', {}).get('messages', []):
                if not str(message.get('request_id', '')).startswith('lookout-'):
                    continue
                if message.get('turn') not in (None, message['message']) and message.get('taken_ms'):
                    started[(lead, message['request_id'])] = message['taken_ms']
                    delivered['steered'] += 1
                elif message.get('turn') == message['message'] and message.get('started_ms'):
                    started[(lead, message['request_id'])] = message['started_ms']
                    delivered['turn'] += 1
        # Each task's notes, oldest first: when sent, the newest turn named.
        named = {}
        notes = [line for line in self.log_lines() if isinstance(line.get('woke'), list)]
        for note in notes:
            # A lookout that logs no request id keys its note as the lead's
            # turn does: FNV-1a of its lines' keys.
            request_id = note.get('request_id') or f"lookout-{fnv(','.join(note['woke']))}"
            begun = started.get((note['lead'], request_id))
            for key in note['woke']:
                # The one pipe keys a task's event under its source.
                key = key.removeprefix('tasks/')
                task, _, rest = key.partition('/')
                turn = rest.partition('/')[0]
                if turn.isdigit():
                    named.setdefault(task, []).append((note['at_ms'], int(turn), begun, note.get('read_ms')))
        # A turn is told once a note naming it reaches its lead; a note sent
        # but still queued tells nothing yet, though its submit is timed.
        sent, begun, reads, untold = [], [], [], []
        for (task, turn), finished in ended.items():
            naming = [(at, start, read) for at, newest, start, read in named.get(task, [])
                      if at >= finished and newest >= turn]
            if naming:
                at, _, read = min(naming, key=lambda note: note[0])
                sent.append(at - finished)
                if read is not None:
                    reads.append(read)
            reached = [start for _, start, _ in naming if start is not None]
            if reached:
                begun.append(min(reached) - finished)
            else:
                untold.append(finished)
        now = int(time.time() * 1000)

        submit = percentiles(sent)
        delay = percentiles(begun)
        read_times = percentiles(reads)
        return {'leads': len(leads), 'tasks': len(tasks), 'tasks_per_lead': self.args.tasks,
                'turns_ended': len(ended), 'told': len(begun), 'untold': len(untold),
                'oldest_untold_ms': now - min(untold) if untold else None,
                'notes': len(notes), 'notes_delivered': delivered,
                'notes_undelivered': sum(
                    (note['lead'], note.get('request_id') or f"lookout-{fnv(','.join(note['woke']))}")
                    not in started for note in notes),
                'submit_ms_p50': submit['p50'], 'submit_ms_p95': submit['p95'],
                'submit_ms_p99': submit['p99'],
                'delay_ms_p50': delay['p50'], 'delay_ms_p95': delay['p95'],
                'delay_ms_p99': delay['p99'],
                'delay_ms_max': max(begun) if begun else None,
                'read_ms_p50': read_times['p50'], 'read_ms_p95': read_times['p95'],
                'read_ms_p99': read_times['p99']}

    def stop_lookout(self):
        if self.lookout and self.lookout.poll() is None:
            self.lookout.terminate()
            self.lookout.wait(10)

    def approver(self, gated):
        """`gated` bots each make one shell call the approver judges."""
        names = [f'g{i}' for i in range(gated)]
        self.create(names, tools=('echo', 'shell'), approve=['shell'], approver='auto')
        log = open(self.out / 'approver.out', 'w')
        process = subprocess.Popen(
            [str(self.sonny), 'reviewer', '--store', str(self.store), '--socket', str(self.socket),
             '--model', 'openai/synthetic-model'],
            stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=log, env=self.env, text=True,
            start_new_session=True)
        lines = []
        threading.Thread(target=lambda: [lines.append(json.loads(l)) for l in process.stdout],
                         daemon=True).start()
        while not any(l.get('event') == 'serving' for l in lines):
            time.sleep(.05)
            if process.poll() is not None:
                raise RuntimeError('approver did not start')
        sampler = Sampler(process.pid)
        started = time.monotonic()
        self.control.many([('submit', {'bot': name, 'request_id': 'gate', 'prompt': 'shell:true', 'delivery': 'reject'})
                           for name in names])
        decided = lambda: [c for l in lines if l.get('event') == 'reviewed' for c in l['calls']]
        while len(decided()) < gated and time.monotonic() - started < 300:
            time.sleep(.25)
        took = time.monotonic() - started
        calls = decided()
        stats = sampler.done()
        judge_ms = sorted(l['review_ms'] for l in lines if l.get('event') == 'reviewed')
        alive = process.poll() is None
        (self.out / 'approver.jsonl').write_text(''.join(json.dumps(l) + '\n' for l in lines))
        process.terminate()
        process.wait(10)
        reasons = {}
        for call in calls:
            key = call['decision'] + (': ' + call['reason'][:40] if call.get('reason') else '')
            reasons[key] = reasons.get(key, 0) + 1
        return {'gated': gated, 'judge_ms_model': self.args.judge_ms, 'decided': len(calls),
                'seconds': round(took, 1), 'decisions': reasons,
                'round_ms_p50': nearest_rank(judge_ms, 50),
                'round_ms_max': judge_ms[-1] if judge_ms else None, 'approver': stats,
                'approver_alive': alive}

    def close(self):
        self.stop_lookout()
        try:
            self.control.request('shutdown')
            self.daemon.wait(10)
        except Exception:
            self.daemon.kill()
        os.killpg(self.model.pid, 15)
        shutil.rmtree(self.tmp, ignore_errors=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--model')
    parser.add_argument('--judge-ms', type=int, default=0)
    parser.add_argument('--lead-ms', type=int, default=0,
                        help="how long a lead's turn on a lookout note takes, as a model's answer would")
    parser.add_argument('--projects', type=int, default=10)
    parser.add_argument('--tasks', type=int, default=10)
    parser.add_argument('--deltas', type=int, default=40)
    parser.add_argument('--delta-ms', type=int, default=100)
    parser.add_argument('--load-s', type=float, default=30)
    parser.add_argument('--settle', type=float, default=10)
    parser.add_argument('--idle-s', type=float, default=10)
    parser.add_argument('--phases', default='idle,baseline,load,restart')
    parser.add_argument('--gated', type=int, default=0)
    parser.add_argument('--under-way', action='store_true',
                        help='keep one turn under way from before the load until after the restart')
    parser.add_argument('--rules', action='store_true',
                        help="give each lead's tasks subscription a filter and steer that match as they would")
    parser.add_argument('--out')
    parser.add_argument('--sonny', help='the sonny binary to measure, as one built from another revision')
    parser.add_argument('--agent', help='the agent binary to run the daemon from')
    args = parser.parse_args()
    if args.lead_ms:
        os.environ['LS_LEAD_MS'] = str(args.lead_ms)
    if args.model:
        return model_main(args.model, args.judge_ms)
    bench = Bench(args)
    phases = args.phases.split(',')
    try:
        bench.setup()
        results = bench.results
        if 'baseline' in phases:
            results['baseline'] = bench.load(args.load_s, with_lookout=False)
        results['start'] = bench.start_lookout('start')
        if 'idle' in phases:
            results['idle'] = bench.idle(args.idle_s)
        if 'load' in phases:
            since = int(time.time() * 1000)
            results['load'] = bench.load(args.load_s)
            results['load']['notes'] = bench.note_delays(since)
        if 'restart' in phases:
            bench.stop_lookout()
            results['restart'] = bench.start_lookout('restart')
        if args.gated:
            watching = Sampler(bench.lookout.pid) if bench.lookout.poll() is None else None
            results['approver'] = bench.approver(args.gated)
            if watching:
                results['approver']['lookout'] = watching.done()
        reconnects = sum(1 for p in bench.out.glob('lookout-*.out')
                         for line in p.read_text().splitlines() if '"watching"' in line)
        results['lookout_processes_started'] = reconnects
        print(json.dumps(results, indent=1))
        (bench.out / 'results.json').write_text(json.dumps(results, indent=1))
    finally:
        bench.close()


if __name__ == '__main__':
    main()
