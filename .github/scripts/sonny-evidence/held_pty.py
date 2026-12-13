"""Job B. A real terminal and real paired binaries; synthetic history and loopback model."""
import asyncio
from collections import deque
from contextlib import contextmanager
from dataclasses import dataclass, replace
import json
import os
import subprocess
import pyte
import threading
import time
from types import SimpleNamespace

from bench.ends import connect, need
from bench.pty_frames import BEGIN, END, Frame, Updates, Window, clock, measure
from bench.sonny_screen import Terminal as VT
from bench.pty_replay import check_reply, destination, project, witness
from bench.lead_switch import newest
from bench.synthetic_model import markdown, start
from bench.ui_loads import DOWN, ENTER, ESC, LEFT, UP, title

A, B, C = BOTS = tuple(f'p{n}.lead' for n in range(3))
BACK = b'\x1b[54;5u'  # CSI u, Ctrl+6
BLOCKED = {'submit', 'steer', 'answer', 'approve', 'approve_step', 'tool_result', 'run_step', 'step_result'}
NS = 10**9


def specimen(n, sections=3):
    prompt = f'md:{sections} ' + newest(BOTS[n])
    count, key = prompt[3:].split(' ', 1)
    return prompt, markdown(int(count), RECEIPTS[key])


RECEIPTS = {newest(bot): witness(n) for n, bot in enumerate(BOTS)}
CASES = [(n, 3) for n in range(3)] + [(0, 0)]


def fixture_bytes():
    return json.dumps([specimen(n, k)[1] for n, k in CASES]).encode()


def complete(entries, ids):
    assert [entry['node'] for entry in entries] == ids
    assert all(isinstance(entry.get('item'), dict) and not entry.get('error')
               and not entry.get('relations_more') and not entry.get('stop_note')
               and 'cut' not in entry for entry in entries)


def request(control, op, **args):
    return need(control.request(op, **args), op)


def history(control, bot):
    page = request(control, 'history_nodes', bot=bot, limit=200)
    assert page.get('next_from') is None
    ids = [n['node'] for n in page['nodes']]
    assert len(ids) == len(set(ids))
    items = request(control, 'history_items', bot=bot, nodes=ids)['items']
    complete(items, ids)
    return ids, items, page['nodes']


def roster(control):
    page = request(control, 'bots', limit=64)
    assert len(page['bots']) == 3 and page.get('next_after') is None
    return {b['name']: b['bot_id'] for b in page['bots']}


@contextmanager
def fixture(root, binaries):
    home, store, sock = root / 'home', root / 's.sqlite', root / 'd.sock'
    tools, runtime, tmp = root / 'tools', root / 'runtime', root / 'tmp'
    for folder in [home, tools, runtime, tmp, home / '.agent']:
        folder.mkdir(mode=0o700)
    for tool in ('sh', 'bash', 'git', 'env', 'echo', 'ps'):
        (tools / tool).symlink_to('/usr/bin/' + tool)
    (home / '.agent/config.toml').write_text(
        '[sonny]\nchime=false\nsuggest=false\nauto_update=false\nstart_at_boot=false\n')
    env = dict(HOME=str(home), PATH=str(tools), TMPDIR=str(tmp), XDG_RUNTIME_DIR=str(runtime),
               TERM='xterm-256color', LANG='C.UTF-8', GIT_CONFIG_NOSYSTEM='1')
    # Keep the automatic nightly cleanup scheduler off in this fresh home.
    subprocess.run(['git', 'init', '-q', '-b', 'main', str(home / '.agents/memory')],
                   env=env, timeout=10, check=True)
    folders = [root / f'p{n}' for n in range(3)]
    for n, folder in enumerate(folders):
        (folder / '.agents').mkdir(parents=True)
        (folder / '.agents/project.toml').write_text(f'name = "p{n}"\ntitle = "{title(n)}"\n')
        subprocess.run(['git', 'init', '-q', '-b', 'main', str(folder)], env=env, timeout=10, check=True)
    server, url = start()
    control = daemon = None
    try:
        assert url == f'http://127.0.0.1:{server.server_port}/v1'
        server.receipts = RECEIPTS.copy()
        daemon = subprocess.Popen([binaries / 'agent', 'serve', '--store', store, '--socket', sock,
                                   '--provider', 'openai=responses,' + url], stdin=subprocess.DEVNULL,
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, cwd=root, env=env,
                                  start_new_session=True)
        control = connect(sock, daemon)
        identities, before = {}, {}
        for n, bot in enumerate(BOTS):
            request(control, 'create', bot=bot, workspace=str(folders[n]))
            identities[bot] = request(control, 'inspect', bot=bot)['bot_id']
            for k in range(56 if bot == B else 2):
                prompt = f'seed{k}'
                done = request(control, 'submit', bot=bot, prompt=prompt, request_id=f'seed-{n}-{k}')
                wait(control, bot, done['message'])
            prompt, reply = specimen(n)
            done = request(control, 'submit', bot=bot, prompt=prompt, request_id=f'last-{n}')
            wait(control, bot, done['message'])
            last = check_reply(control, n)
            ids, items, nodes = history(control, bot)
            assert items[0]['item']['content'] == [{'type': 'output_text', 'text': reply}]
            assert items[1]['item']['role'] == 'user' and items[1]['item']['content'][0]['text'] == prompt
            if bot == B:
                reference = {item['node']: item['item'] for item in items}
                index = [(entry['node'], entry['turn']) for entry in nodes]
            assert ids[0] == last and 'RECEIPT' not in json.dumps(items[1:])
            before[bot] = ids
        assert roster(control) == identities
        assert len(set(identities.values())) == 3 and 100 < len(before[B]) < 199
        yield SimpleNamespace(sonny=binaries / 'sonny', env=env, folders=folders, store=store,
                              sock=sock, control=control, identities=identities, before=before,
                              reference=reference, index=index)
        request(control, 'shutdown', grace_ms=0)
        assert daemon.wait(30) == 0
    finally:
        server.release.set()
        if control is not None:
            control.close()
        if daemon is not None and daemon.poll() is None:
            daemon.kill()
            daemon.wait(10)
        server.shutdown()
        server.server_close()


def wait(control, bot, message):
    key = f'{bot}/{message}'
    result = request(control, 'wait', handles=[key], timeout_ms=20000)['results'][key]
    assert result.get('status') == 'completed' and not result.get('pending')


@dataclass(frozen=True)
class Snapshot(Frame):
    x: int
    y: int
    titles: tuple


def snapshot(f, screen):
    # Same immutable frame, not a later cursor / a reversed clock or badge.
    # Use cells, not string offsets: the marker before a title can be wide.
    titles = []
    if any('every project' in line for line in f.lines):
        for y, line in enumerate(f.lines):
            for n in range(3):
                label = title(n)
                if label not in line:
                    continue
                row = screen.buffer[y]
                data = ''.join(row[x].data or ' ' for x in range(150))
                x = data.find(label)
                if 0 <= x < 75 and all(row[j].reverse for j in range(x, x + len(label))):
                    titles.append(n)
    return Snapshot(f.number, f.opened, f.received, f.decoded, f.lines, f.reversed,
                    screen.cursor.x, screen.cursor.y, tuple(titles))


class Frames(deque):
    def __init__(self, window):
        super().__init__(maxlen=256)
        self.window = window

    def append(self, f):
        # Window.drain calls append immediately after feed under its PTY lock.
        super().append(snapshot(f, self.window.screen))


DIAGNOSTIC = {'stage': 'fixture'}


def diagnose(script):
    # Fixed schema only: no raw VT, wire data, exception strings or paths.
    term, relay = script.term, script.relay
    result = dict(case=ORDER[len(script.rows)] if len(script.rows) < len(ORDER) else 'audit',
                  actions=len(relay.actions), relay_failed=relay.error is not None,
                  decoder_failed=term.failed is not None, **term.diagnostic)
    gate = relay.latest
    if gate:
        result.update(mode=gate.mode, ready=gate.ready.is_set(), outcome=gate.outcome,
                      milestones={key: key in gate.details for key in
                                  ('follow_ns', 'live_ns', 'follow_reply_ns', 'nodes_id',
                                   'nodes_bytes', 'older_ns', 'newer_bytes', 'inspect_ns',
                                   'prompts_ns', 'held_ns', 'release_ns')})
    DIAGNOSTIC.update(result)


class Terminal(Window):
    diagnostic = {}

    def drain(self):
        self.frames = Frames(self)
        super().drain()

    def wait_for(self, predicate, after=0, timeout=30):
        state = self.diagnostic = dict(expected=predicate.kind, lead=predicate.lead,
                                       cursor_goal=predicate.cursor, after=after, examined=0)
        ever = state['ever'] = {}

        def observe(f):
            parts = predicate.parts(f)
            state['examined'] += 1
            state.update(frame=f.number, cursor=[f.x, f.y], last=parts, matched=all(parts.values()))
            for k in parts:
                ever[k] = ever.get(k, False) or parts[k]
            rows = [line for line in f.lines if 'RECEIPT' in line]
            state.update(receipts=sum(line.count('RECEIPT') for line in rows),
                         bare=any(line.split('│', 1)[0].strip() == witness(predicate.lead) for line in rows),
                         bullet=any('• RECEIPT' in line for line in rows),
                         left=any('RECEIPT' in line.split('│', 1)[0][:75] for line in rows),
                         unsent=any(' · unsent · ' in line for line in f.lines),
                         picker=any('every project' in line for line in f.lines))
            return state['matched']
        return super().wait_for(observe, after, timeout)


class Gate:
    def __init__(self, mode, negative):
        self.mode = mode
        self.seconds = 2 if negative else 10
        self.channel = None
        self.ready = threading.Event()
        self.finished = threading.Event()
        self.started = self.deadline = self.release = None
        self.outcome = None
        self.details = {}

    def attach(self, link, raw, ident):
        assert self.channel is None
        self.channel, self.raw = link, raw
        self.started = clock()
        self.deadline = self.started + self.seconds * NS
        self.details.update(connection=link.serial, reply_id=ident, held_ns=self.started,
                            deadline_ns=self.deadline, nodes=len(link.nodes))
        self.timer = asyncio.get_running_loop().call_at(
            asyncio.get_running_loop().time() + self.seconds, self.free, 'expired')
        self.check_ready()

    def check_ready(self):
        if self.channel and (self.mode == 'nodes' or (
                self.channel.older_delivered and 'inspect_ns' in self.details and 'prompts_ns' in self.details)):
            self.details.setdefault('ready_ns', clock())
            self.ready.set()

    def free(self, action):
        # Called only by the relay loop. Disarm before making the bytes available.
        if self.release is not None:
            return
        if action == 'expired' and (left := self.deadline - clock()) > 0:
            self.timer = asyncio.get_running_loop().call_later(left / NS, self.free, action)
            return
        self.release = clock()
        self.outcome = 'expired' if self.release >= self.deadline else action
        self.details.update(release_ns=self.release, outcome=self.outcome, mode=self.mode)
        self.timer.cancel()
        link = self.channel
        writer = link.down
        try:
            if self.outcome == 'eof':
                assert not writer.is_closing()
                writer.write_eof()
            elif self.outcome == 'late' and (link.closed or writer.is_closing()):
                self.details['discarded'] = True
            else:
                assert not link.closed and not writer.is_closing()
                writer.write(self.raw)
                if self.outcome == 'late':
                    self.details['discarded'] = False
        except Exception as error:
            link.relay.fail(error)
        finally:
            self.finished.set()

    def credit(self, stamp):
        now = clock()
        if not (self.ready.is_set() and not self.channel.closed and not self.channel.down.is_closing()
                and self.details['ready_ns'] <= stamp['start_ns']
                and stamp['decoded_ns'] <= now < self.deadline and self.release is None):
            raise ValueError('not a live held echo')
        stamp['credited_ns'] = now


class Link:
    def __init__(self, relay, serial, down):
        self.relay, self.serial, self.down = relay, serial, down
        self.pending = {}
        self.program = self.label = None
        self.gate = None
        self.older_delivered = self.closed = False
        self.nodes = []
        self.seen = set()

    def upward(self, q, arrived):
        op, ident = q['op'], q['id']
        if op == 'hello':
            self.program = q['program']
            self.label = q.get('label')
            return
        assert ident not in self.pending
        self.pending[ident] = q
        if op in BLOCKED or 'submit' in q:
            self.relay.action(self, q, arrived)
        if self.program != 'window' or q.get('bot') != B:
            return
        if op == 'turns' and q.get('newest') is True and q.get('limit') == 2:
            self.seen.add('turns')
        if op == 'follow' and 'since_ms' in q and self.relay.armed:
            # Client.label is a process OnceLock. It continues naming the
            # first agent, not the current one. The follow names the target.
            assert self.label == A and type(q['since_ms']) is int
            gate = self.gate = self.relay.armed
            self.relay.armed = None
            gate.details.update(follow_id=ident, follow_ns=arrived)
        if self.gate and not self.gate.release and op == 'history_nodes' and q.get('limit') == 200:
            assert {'turns', 'follow', 'live'} <= self.seen
            assert 'nodes' not in self.seen
            self.seen.add('nodes')
            self.gate.details['nodes_id'] = ident

    def downward(self, r, line):
        if 'id' not in r:
            if self.gate and r.get('bot') == B:
                assert r['event'] not in ('follow_lagged', 'events_lost', 'pruned')
                if r['event'] == 'follow_live':
                    self.seen.add('live')
                    self.gate.details['live_ns'] = clock()
            return True
        if r['id'] == 2**64 - 1:
            return True
        q = self.pending.pop(r['id'])
        op = q['op']
        if op == 'submit':
            self.relay.message = r['result']['message']
            self.relay.answered.set()
        gate = self.gate
        if gate is None or gate.release or q.get('bot') != B:
            return True
        if op == 'follow' and r['id'] == gate.details['follow_id']:
            assert 'result' in r and 'error' not in r
            self.seen.add('follow')
            gate.details['follow_reply_ns'] = clock()
        if gate.mode == 'second' and op in ('inspect', 'prompts'):
            if op == 'prompts':
                assert q['turn'] == self.relay.fleet.index[-1][1]
                assert q['bytes'] == 4096 and q['calls'] is False
            gate.details[op + '_id'] = r['id']
            assert 'result' in r and 'error' not in r
            if op == 'inspect':
                assert r['result']['bot_id'] == self.relay.fleet.identities[B]
            self.down.write(line)
            gate.details[op + '_ns'] = clock()
            gate.check_ready()
            return False
        if op == 'history_nodes' and q.get('limit') == 200:
            assert 'error' not in r and r['result'].get('next_from') is None
            assert gate.details['nodes_id'] == r['id']
            index = [(v['node'], v['turn']) for v in r['result']['nodes']]
            assert index == self.relay.fleet.index
            gate.details['nodes_bytes'] = len(line)
            self.nodes = [node for node, _ in reversed(index)]
            assert self.nodes == self.relay.fleet.before[B][::-1]
            if gate.mode == 'nodes':
                gate.attach(self, line, r['id'])
                return False
        if op == 'history_items' and gate.mode == 'second' and self.nodes:
            requested = q['nodes']
            assert requested in (self.nodes[:100], self.nodes[100:])
            assert 'error' not in r
            entries = r['result']['items']
            complete(entries, requested)
            assert all(e['item'] == self.relay.fleet.reference[e['node']] for e in entries)
            chunk = 'newer' if requested == self.nodes[100:] else 'older'
            assert chunk + '_bytes' not in gate.details
            gate.details[chunk + '_bytes'] = len(line)
            gate.details[chunk + '_count'] = len(entries)
            if chunk == 'newer':
                gate.attach(self, line, r['id'])
                return False
            assert q['nodes'] == self.nodes[:100] and not self.older_delivered
            self.older_delivered = True
            gate.details['older_id'] = r['id']
            # Queue the older chunk first even if the newer one arrived first.
            self.down.write(line)
            gate.details['older_ns'] = clock()
            gate.check_ready()
            return False
        return True

    async def pipe(self, reader, writer, up):
        while line := await reader.readline():
            at = clock()
            assert line.endswith(b'\n')
            data = json.loads(line)
            if up:
                self.upward(data, at)
            elif self.gate and self.gate.outcome == 'eof':
                # Never write again to the intentionally half-closed stream.
                continue
            elif not self.downward(data, line):
                continue
            writer.write(line)
            await writer.drain()
        if up:
            self.closed = True
            writer.close()
        elif not self.closed:
            # The daemon must not terminate a live session underneath a gate.
            raise EOFError('unexpected end of daemon stream')


class Relay:
    def __init__(self, fleet, path):
        self.fleet, self.path = fleet, path
        self.loop = asyncio.new_event_loop()
        self.active = set()
        self.error = self.armed = self.permission = self.message = self.latest = None
        self.answered = threading.Event()
        self.actions = []
        self.serial = 0
        self.lock = threading.Lock()
        self.loop.run_until_complete(self.listen())
        self.thread = threading.Thread(target=self.loop.run_forever, daemon=True)
        self.thread.start()

    async def listen(self):
        self.server = await asyncio.start_unix_server(self.client, self.path, limit=64 << 20)

    def fail(self, error):
        if self.error is None:
            self.error = error

    def check(self):
        if self.error is not None:
            raise self.error

    def action(self, link, q, arrived):
        with self.lock:
            self.actions.append(arrived)
            assert self.permission and arrived > self.permission[0] and len(self.actions) == 1
            assert link.program == 'window' and q['op'] == 'submit' and q['bot'] == B
            assert q['bot_id'] == self.fleet.identities[B] and q['prompt'] == self.permission[1]
            assert q.get('origin') is None and q['request_id'] and q['delivery'] == 'steer'
            assert not q.get('relates_to') and not q.get('images')

    async def client(self, reader, down):
        self.serial += 1
        link = Link(self, self.serial, down)
        self.active.add(link)
        jobs = []
        up = None
        try:
            remote, up = await asyncio.open_unix_connection(self.fleet.sock, limit=64 << 20)
            jobs = [asyncio.create_task(link.pipe(reader, up, True)),
                    asyncio.create_task(link.pipe(remote, down, False))]
            await asyncio.gather(*jobs)
        except ConnectionError as error:
            # Closing a source window may reset the peer with replies still
            # in flight. Never ignore truncation on the audited input stream.
            if not reader.at_eof() or (link.gate and not link.gate.release
                                      and not link.gate.details.get('cancel_ns')):
                self.fail(error)
        except Exception as error:
            self.fail(error)
        finally:
            for job in jobs:
                job.cancel()
            await asyncio.gather(*jobs, return_exceptions=True)
            if up:
                up.close()
            down.close()
            self.active.remove(link)

    def barrier(self):
        # Don't tear down a source connection with its startup replies in
        # flight. Keep the action audit live, including before fresh Enter.
        async def quiet():
            idle = None
            while True:
                self.check()
                live = [link for link in self.active if link.program == 'window' and not link.closed]
                if live and not any(link.pending for link in live):
                    idle = idle or clock()
                    if clock() - idle > 60_000_000:
                        return clock()
                else:
                    idle = None
                await asyncio.sleep(.01)
        return asyncio.run_coroutine_threadsafe(quiet(), self.loop).result(6)

    def arm(self, mode, negative=False):
        self.check()
        assert not self.armed
        self.armed = self.latest = Gate(mode, negative)
        return self.armed

    def free(self, gate, action='deliver'):
        self.loop.call_soon_threadsafe(gate.free, action)
        assert gate.finished.wait(3)
        self.check()
        assert gate.outcome == action

    def close(self):
        async def finish():
            if self.armed:
                raise AssertionError('missed gate')
            self.server.close()
            await self.server.wait_closed()
            for link in list(self.active):
                if link.gate and link.gate.started and not link.gate.release:
                    link.gate.free('cleanup')
            for _ in range(200):
                if not self.active:
                    return
                await asyncio.sleep(.01)
            raise TimeoutError('relay connections remain')
        try:
            asyncio.run_coroutine_threadsafe(finish(), self.loop).result(5)
        finally:
            self.loop.call_soon_threadsafe(self.loop.stop)
            self.thread.join(3)
            self.loop.close()
        self.check()


def paste(text):
    return b'\x1b[200~' + text.encode() + b'\x1b[201~'


def predicate(kind, n, parts, *, cursor=None):
    def matches(f):
        return all(parts(f).values())
    matches.parts = parts
    matches.kind = kind
    matches.lead = n
    matches.cursor = cursor
    return matches


def composer(f, n, text, pos):
    row = f.lines[37].split('│', 1)[0].rstrip()
    return dict(glyph=row.startswith('  › '), cursor=f.y == 37 and f.x == 4 + pos,
                content=row[4:] == text if text else row[4:].startswith(f'Message p{n} lead · '))


def pending(text, pos=None, failed=False):
    pos = len(text) if pos is None else pos
    state = 'could not read the conversation' if failed else 'opening'

    def parts(f):
        return dict(heading=f.lines[36].rstrip() == f'  {B} · unsent · {state}',
                    draft=f.lines[37].rstrip() == '  › ' + text,
                    footer=f.lines[39].rstrip() == '  esc back · draft kept',
                    empty=not any(line.strip() for line in (*f.lines[:36], f.lines[38])),
                    **composer(f, 1, text, pos))
    return predicate('failed' if failed else 'opening', 1, parts, cursor=[4 + pos, 37])


def selected(n):
    def parts(f):
        rows = [[y for y, line in enumerate(f.lines) if 0 <= line.find(title(i)) < 75]
                for i in range(3)]
        return dict(header=any('every project' in line for line in f.lines),
                    loaded=all(len(r) == 1 for r in rows) and rows[0] < rows[1] < rows[2],
                    reversed_title=f.titles == (n,), picked=project(n)(f),
                    clean=not any(' · unsent · ' in line or 'RECEIPT' in line
                                  or 'esc back · draft kept' in line for line in f.lines))
    return predicate('projects', n, parts)


def landed(n, text='', pos=None):
    pos = len(text) if pos is None else pos

    def parts(f):
        left = [s.split('│', 1)[0].rstrip() for s in f.lines[:33]]
        return dict(destination=destination(n)(f),
                    last_left=next((s.strip() for s in reversed(left) if s.strip()), '') == witness(n),
                    no_picker=not any('every project' in line for line in f.lines),
                    no_draft=not any(' · unsent · ' in line or 'esc back · draft kept' in line
                                     for line in f.lines),
                    footer=bool(f.lines[39].split('│', 1)[0].strip()),
                    **composer(f, n, text, pos))
    return predicate('landed', n, parts, cursor=[4 + pos, 37])


def rejected(fn):
    try:
        fn()
    except ValueError:
        return
    raise AssertionError('invalid witness accepted')


def fixture_frame(rows, x=4, y=37):
    screen = VT(150, 40)
    stream = pyte.ByteStream(screen)
    body = ''.join(f'\x1b[{line + 1};1H{text}' for line, text in rows.items())
    data = BEGIN + (body + f'\x1b[{y+1};{x+1}H').encode() + END
    updates = Updates()
    assert not list(updates.push(data[:3], 3))
    assert not list(updates.push(data[3:-3], 4))
    ((opened, update),) = updates.push(data[-3:], 5)
    assert opened == 3 and update == data
    stream.feed(update)
    lines = tuple(screen.display)
    marked = tuple(lines[i] for i, row in screen.buffer.items() if any(c.reverse for c in row.values()))
    return snapshot(Frame(3, opened, 5, 6, lines, marked), screen)


BURST = ['ZptXRv7', 'ZptXRv967', 'ZptXRv96f7', 'ZptXRv96f37']


def advance(f, previous):
    hits = [k for k, text in enumerate(BURST) if pending(text, len(text) - 1)(f)]
    if len(hits) != 1 or hits[0] < previous:
        raise ValueError('invalid burst progression')
    return hits[0]


def controls():
    assert len(set(ORDER)) == len(ORDER)
    for n, bot in enumerate(BOTS):
        prompt, reply = specimen(n)
        assert prompt == 'md:3 ' + newest(bot) and 'RECEIPT' not in prompt
        assert reply.startswith('## Step 1: ') and reply.count('## Step ') == 3
        assert reply.endswith('\n\n' + witness(n)) and reply.count('RECEIPT') == 1
        assert specimen(n, 0)[1] == witness(n)
        goal = landed(n)
        hint = f'  › Message p{n} lead · ← projects · ? shortcuts'
        rows = {32: '    ' + reply.splitlines()[-1], 37: hint, 39: f'  p{n}'}
        good = fixture_frame(rows)
        assert goal(good)
        for bad in ('  • ' + witness(n), '  › ' + witness(n), witness((n + 1) % 3),
                    witness(n)[:-1], '│ ' + witness(n), ' ' * 80 + witness(n), ''):
            assert not goal(fixture_frame({**rows, 32: bad}))
        for defect in [{31: witness(n)}, {3: 'every project'}, {36: 'p1.lead · unsent · opening'},
                       {37: hint.replace(f'p{n}', f'p{(n+1)%3}')}, {37: hint.replace('›', '?')},
                       {39: ''}]:
            assert not goal(fixture_frame({**rows, **defect}))
        assert not goal(replace(good, x=5)) and not goal(replace(good, y=36))
        for stale in [1, 2]:
            rejected(lambda: measure((1, 2), replace(good, opened=stale)))
        picker = {0: 'every project', **{i+3: title(i) for i in range(3)}}
        picker[n+3] = '\x1b[7m' + title(n) + '\x1b[0m'
        assert selected(n)(fixture_frame(picker))
        assert not selected((n+1) % 3)(fixture_frame(picker))
        badge = fixture_frame({**picker, n+3: '\x1b[7m*\x1b[0m ' + title(n)})
        assert project(n)(badge) and not selected(n)(badge)
        assert not selected(n)(fixture_frame({**picker, 1: witness(n)}))

    def opening(text, pos=None, failed=False, changes=None):
        state = 'could not read the conversation' if failed else 'opening'
        rows = {36: f'  {B} · unsent · {state}', 37: '  › ' + text, 39: '  esc back · draft kept'}
        return fixture_frame({**rows, **(changes or {})},
                             4 + (len(text) if pos is None else pos))

    for text, pos in [('Q', 1), ('Z', 1), ('Zpt7', 4), ('Zpt7', 3), ('ZptX7', 4),
                      ('ZptXR7', 5), ('LATE4', 5), ('BETA9', 5), ('BETA9V', 6), ('BETA9VP', 7)]:
        f = opening(text, pos)
        goal = pending(text, pos)
        assert goal(f) and not goal(replace(f, x=f.x - 1))
    for text in ('BETA9VP', 'BETA9VPK'):
        f = opening(text, failed=True)
        assert pending(text, failed=True)(f) and not pending(text)(f)
    for defect in [{36: '  p0.lead · unsent · opening'}, {1: witness(0)}, {39: ''}]:
        assert not pending('Q')(opening('Q', changes=defect))
    assert not pending('Zpt7')(opening('Zp'))
    for k, text in enumerate(BURST):
        f = opening(text, len(text) - 1)
        assert advance(f, -1) == k and advance(f, k) == k
        rejected(lambda: advance(f, k + 1))
    rejected(lambda: advance(opening('ZptXRv97', 7), 0))
    for n, text, pos in [(1, 'Q', 1), (1, BURST[-1], 10), (1, 'LATE4', 5),
                         (0, 'ALPHA8', 6), (1, 'BETA9VPK', 8)]:
        f = fixture_frame({32: witness(n), 37: '  › ' + text, 39: '  folder'}, 4 + pos)
        assert landed(n, text, pos)(f) and not landed(n, text + '?', pos)(f)
    expired = Gate('nodes', True)
    expired.ready.set()
    expired.channel = SimpleNamespace(closed=False, down=SimpleNamespace(is_closing=lambda: False))
    expired.details['ready_ns'] = 1
    expired.deadline = 2
    rejected(lambda: expired.credit(dict(start_ns=1, decoded_ns=2)))


ORDER = [
    'fast-b', 'fast-a', 'held-plain', 'negative', 'late-clear', 'back-negative',
    'edit-first', 'paste', 'left', 'insert', 'enter', 'sentinel', 'burst', 'edit-land', 'edit-clear', 'back-edit',
    'cancel-edit', 'cancel-a', 'switch-c', 'discard', 'return-a', 'recover-b', 'clear-b', 'prior-b',
    'keep-b', 'restored-a', 'draft-a', 'conflict-edit', 'conflict-enter', 'conflict-sentinel',
    'eof', 'failed-enter', 'failed-sentinel', 'failed-esc', 'retry-b', 'fresh-enter', 'confirm-a',
]


class Script:
    def __init__(self, window, relay):
        self.term, self.relay = window, relay
        self.rows = []
        self.keys = []
        self.boundary = None
        self.source = 0

    def record(self, name, **details):
        self.relay.check()
        assert ORDER[len(self.rows)] == name
        self.rows.append(dict(id=name, **details))
        print('verified', name, flush=True)

    def frames(self, start):
        with self.term.changed:
            latest = self.term.current()
            frames = [f for f in self.term.frames if f.number > start]
            assert len(frames) == latest.number - start
            return frames

    def write(self, key, target=lambda f: False, *, due=None):
        self.relay.check()
        scheduled = clock() if due is None else due
        if due is not None:
            time.sleep(max(0, due - clock()) / NS)
        after, action = self.term.write_key(key, target)
        row = dict(scheduled_ns=scheduled, after=after, start_ns=action[0], written_ns=action[1])
        assert scheduled <= row['start_ns']
        self.keys.append(row)
        return row

    def seen(self, row, target, timeout=7):
        f = self.term.wait_for(target, row['after'], timeout=timeout)
        row.update(measure((row['start_ns'], row['written_ns']), f))
        row.update(cursor=[f.x, f.y])
        self.relay.check()
        return f

    def transition(self, f, target):
        if self.boundary:
            after, expected = self.boundary
            assert after < f.number
            for prior in self.frames(after):
                if prior.number >= f.number:
                    break
                assert expected(prior), ('unexpected intermediate frame', prior.number)
        self.boundary = f.number, target

    def edit(self, name, key, target, gate=None):
        row = self.write(key, target)
        f = self.seen(row, target)
        if self.boundary:
            self.transition(f, target)
        if gate:
            gate.credit(row)
        self.record(name, input=row)
        return f

    def burst(self, gate):
        # Four offered events. No waiting for any echo before issuing the
        # next write. A paste counts once and admits no partial prefix.
        begin = clock()
        previous, keep = self.boundary
        prefixes = BURST
        writes = [self.write(key, pending(prefixes[k], len(prefixes[k]) - 1),
                             due=begin + k * 4_000_000)
                  for k, key in enumerate([b'v', paste('96'), b'f', b'3'])]
        target = pending(prefixes[-1], len(prefixes[-1]) - 1)
        burst = self.seen(writes[-1], target)
        seen = []
        for f in self.frames(previous):
            if f.number > burst.number:
                break
            if keep(f):
                assert not seen
                continue
            k = advance(f, seen[-1]['prefix'] if seen else -1)
            assert f.number > writes[k]['after']
            stamp = measure((writes[k]['start_ns'], writes[k]['written_ns']), f)
            seen.append(dict(prefix=k, **stamp))
        assert seen[-1]['prefix'] == 3
        gate.credit(writes[-1])
        self.record('burst', writes=writes, observed=seen, paste_index=1)
        self.boundary = burst.number, target

    def picker(self, dst):
        src = self.source
        assert src != dst and landed(src)(self.term.current())
        self.keys = []
        self.boundary = None
        self.seen(self.write(LEFT, selected(src)), selected(src), 15)
        direction = 1 if src < dst else -1
        for n in range(src + direction, dst + direction, direction):
            assert selected(n - direction)(self.term.current())
            self.seen(self.write(DOWN if direction == 1 else UP, selected(n)), selected(n))
        self.relay.barrier()
        assert selected(dst)(self.term.current())

    def switch(self, name, dst, text=''):
        self.picker(dst)
        goal = landed(dst, text)
        row = self.write(ENTER, goal)
        f = self.seen(row, goal, 20)
        for prior in self.frames(row['after']):
            if prior.number >= f.number:
                break
            assert selected(dst)(prior)
        self.record(name, destination=dst, keys=list(self.keys))
        self.source = dst

    def hold(self, mode='nodes', *, back=False, negative=False):
        if not back:
            self.picker(1)
        else:
            self.keys = []
            assert landed(0, 'ALPHA8')(self.term.current())
            self.relay.barrier()
        gate = self.relay.arm(mode, negative)
        row = self.write(BACK if back else ENTER)
        gate.details['switch'] = list(self.keys)
        assert gate.ready.wait(15)
        self.relay.check()
        assert row['written_ns'] < gate.details['follow_ns']
        assert max(gate.details['live_ns'], gate.details['follow_reply_ns']) < gate.started
        assert gate.ready.is_set() and gate.release is None
        expected = landed(0, 'ALPHA8') if back else selected(1)
        assert expected(self.term.current())
        assert all(expected(f) for f in self.frames(row['after']))
        self.boundary = row['after'], expected
        return gate

    def deliver(self, name, gate, text='', pos=None, expired=False):
        goal = landed(1, text, pos)
        if not expired:
            self.relay.free(gate)
        f = self.term.wait_for(goal, gate.details['switch'][-1]['after'], timeout=15)
        assert f.opened > gate.release
        self.transition(f, goal)
        self.boundary = None
        row = measure((gate.release, gate.release), f)
        self.record(name, gate=gate.details, destination=1, landed=row, cursor=[f.x, f.y])
        self.source = 1

    def back(self, name, key, target, dst):
        self.edit(name, key, target)
        self.source = dst

    def run(self):
        self.term.wait_for(landed(0))
        self.switch('fast-b', 1)
        self.switch('fast-a', 0)

        gate = self.hold()
        time.sleep(.15)
        assert selected(1)(self.term.current()) and gate.release is None
        self.deliver('held-plain', gate)
        # Return to A before requesting another gated B attach.
        self.picker(0)
        start = self.write(ENTER, landed(0))
        returned = self.seen(start, landed(0), 20)
        assert all(selected(0)(p) for p in self.frames(start['after']) if p.number < returned.number)
        self.rows[-1]['return_keys'] = list(self.keys)
        self.source = 0

        gate = self.hold(negative=True)
        row = self.write(b'Q', pending('Q'))
        # Let the PTY decoder run, but withhold its witness from the verifier.
        assert gate.finished.wait(4) and gate.outcome == 'expired'
        self.transition(self.seen(row, pending('Q')), pending('Q'))
        assert row['decoded_ns'] < gate.deadline <= gate.release <= clock()
        rejected(lambda: gate.credit(row))
        gate.details.update(rejected_ns=clock(), withheld=row)
        self.deliver('negative', gate, 'Q', expired=True)
        self.edit('late-clear', b'\x15', landed(1))
        self.switch('back-negative', 0)

        gate = self.hold()
        assert not any('› Z' in line for line in self.term.current().lines)
        self.edit('edit-first', b'Z', pending('Z'), gate)
        self.edit('paste', paste('pt7'), pending('Zpt7'), gate)
        self.edit('left', LEFT, pending('Zpt7', 3), gate)
        self.edit('insert', b'X', pending('ZptX7', 4), gate)
        self.record('enter', input=self.write(ENTER))
        self.edit('sentinel', b'R', pending('ZptXR7', 5), gate)
        self.burst(gate)
        self.deliver('edit-land', gate, 'ZptXRv96f37', 10)
        self.edit('edit-clear', b'\x05\x15', landed(1))
        self.switch('back-edit', 0)

        gate = self.hold()
        self.edit('cancel-edit', paste('LATE4'), pending('LATE4'), gate)
        gate.details['cancel_ns'] = clock()
        self.back('cancel-a', ESC, landed(0), 0)
        self.switch('switch-c', 2)
        self.relay.free(gate, 'late')
        time.sleep(.1)
        assert all(landed(2)(f) for f in self.frames(self.rows[-1]['keys'][-1]['frame'] - 1))
        self.record('discard', gate=gate.details)
        self.switch('return-a', 0)
        self.switch('recover-b', 1, 'LATE4')
        self.edit('clear-b', b'\x15', landed(1))
        self.switch('prior-b', 0)

        # A now has B as its previous window. Esc preserves that link.
        gate = self.hold()
        self.edit('keep-b', paste('BETA9'), pending('BETA9'), gate)
        gate.details['cancel_ns'] = clock()
        self.back('restored-a', ESC, landed(0), 0)
        self.relay.free(gate, 'late')
        self.rows[-1]['gate'] = gate.details
        self.edit('draft-a', paste('ALPHA8'), landed(0, 'ALPHA8'))

        gate = self.hold('second', back=True)
        assert not any('BETA9' in line for line in self.term.current().lines)
        self.edit('conflict-edit', b'V', pending('BETA9V'), gate)
        self.record('conflict-enter', input=self.write(ENTER))
        self.edit('conflict-sentinel', b'P', pending('BETA9VP'), gate)
        self.relay.free(gate, 'eof')
        failed = self.term.wait_for(pending('BETA9VP', failed=True), self.rows[-1]['input']['frame'], 10)
        self.transition(failed, pending('BETA9VP', failed=True))
        self.record('eof', gate=gate.details, failure=measure((gate.release, gate.release), failed))
        self.record('failed-enter', input=self.write(ENTER))
        final = 'BETA9VPK'
        self.edit('failed-sentinel', b'K', pending(final, failed=True))
        self.back('failed-esc', ESC, landed(0, 'ALPHA8'), 0)
        self.relay.barrier()
        self.back('retry-b', BACK, landed(1, final), 1)
        self.boundary = None
        self.rows[-1]['idle_ns'] = self.relay.barrier()
        assert not self.relay.actions
        assert landed(1, final)(self.term.current())
        with self.relay.lock:
            fresh = self.write(ENTER)
            self.relay.permission = fresh['written_ns'], final
        assert self.relay.answered.wait(10)
        self.relay.check()
        wait(self.relay.fleet.control, B, self.relay.message)
        self.record('fresh-enter', input=fresh, rpc_ns=self.relay.actions[0],
                    bot_id=self.relay.fleet.identities[B], message=self.relay.message)
        self.relay.barrier()
        self.back('confirm-a', BACK, landed(0, 'ALPHA8'), 0)
        self.rows[-1]['idle_ns'] = self.relay.barrier()
        assert [row['id'] for row in self.rows] == ORDER
        return final


def trial(root, binaries):
    controls()
    with fixture(root, binaries) as fleet:
        DIAGNOSTIC['stage'] = 'pty'
        relay = Relay(fleet, root / 'tap.sock')
        try:
            term = Terminal(fleet, 0, relay.path)
            try:
                script = Script(term, relay)
                final = script.run()
            except Exception:
                diagnose(script)
                raise
            finally:
                term.close()
        finally:
            relay.close()
        DIAGNOSTIC['stage'] = 'store'
        assert len(relay.actions) == 1
        assert roster(fleet.control) == fleet.identities
        counts = []
        for bot in BOTS:
            assert request(fleet.control, 'inspect', bot=bot)['bot_id'] == fleet.identities[bot]
            ids, items, _ = history(fleet.control, bot)
            extra = len(ids) - len(fleet.before[bot])
            assert extra >= 0 and ids[extra:] == fleet.before[bot]
            users = [item for item in items[:extra] if item['item'].get('role') == 'user']
            if bot == B:
                (user,) = users
                handle = f'{B}/{relay.message}'
                assert user['message'] == relay.message and user['handle'] == handle
                assert user['item']['content'] == [
                    {'type': 'input_text', 'text': final},
                    {'type': 'input_text', 'text': f'[Message {handle}.]'},
                ]
            else:
                assert extra == 0
            counts.append(len(users))
        assert counts == [0, 1, 0]
        info = dict(order=ORDER, rows=40, columns=150, leads=3, connections=relay.serial,
                    identities=list(fleet.identities.values()), seeded_nodes=[len(fleet.before[b]) for b in BOTS],
                    stored_users=counts, submits=1, other_actions=0, watchdog_rejections=1,
                    clock='monotonic_ns', sections=3, vt_controls=True, exact_page_payloads=True)
    return script.rows, info
