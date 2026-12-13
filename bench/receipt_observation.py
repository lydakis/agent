"""One isolated, head-only observation after the matched Sonny screen.

A synthetic model actually calls Sonny's tool, without a running lookout.
Each subscriber has one follow. Ordinary lists, first (cold) receipt after
close and repeat (warm) receipt measure submit to terminal, including the
synthetic provider, daemon and fresh one-call process. The host's socket tap
excludes the controller and counts operations, not store jobs. Startup is a
separate fresh lookout over the same agents, each now closed with one new
unprocessed follow. No comparison or threshold.
"""
from contextlib import closing, contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

from bench.events import percentiles
from bench.runtime_client import node_item
from bench.socket_client import SocketClient
from bench.synthetic_model import start
from bench.processes import Tree, snapshot
from bench.runner import stop


@contextmanager
def running(argv, env, ready=None):
    process = subprocess.Popen(argv, stdin=subprocess.DEVNULL,
                               stdout=subprocess.PIPE if ready else subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL, env=env)
    try:
        if ready and json.loads(process.stdout.readline())['event'] != ready:
            raise RuntimeError('tool host not ready')
        yield process
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=3)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        if process.stdout:
            process.stdout.close()


def observe(agent, sonny):
    """A deadline outside even a blocked controller request. Stop its
    owned process tree, including a daemon in a session of its own."""
    with tempfile.TemporaryDirectory(prefix='receipt-', dir='/tmp') as folder:
        root = Path(folder)
        runtime = root / 'runtime'
        runtime.mkdir(mode=0o700)
        (root / '.agent').mkdir(mode=0o700)
        (root / '.agent/config.toml').write_text('[sonny]\nauto_update = false\n')
        env = dict(HOME=folder, PATH='/usr/bin:/bin', TMPDIR=folder, AGENT_BIN=str(Path(agent).resolve()),
                   XDG_RUNTIME_DIR=str(runtime), GIT_CONFIG_NOSYSTEM='1')
        worker = subprocess.Popen([sys.executable, '-c',
                                   'import sys,json; from bench.receipt_observation import isolated; '
                                   'print(json.dumps(isolated(*sys.argv[1:])))',
                                   str(Path(agent).resolve()), str(Path(sonny).resolve())],
                                  env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                  start_new_session=True)
        tree = Tree(worker.pid)
        try:
            stdout, _ = worker.communicate(timeout=60)
            if worker.returncode:
                raise RuntimeError('receipt observation incomplete')
            return json.loads(stdout)
        finally:
            if worker.poll() is None:
                # Retain changed-session descendants even after a parent exits.
                try:
                    tree.known.update((r.pid, r.birth) for r in tree.members(snapshot((tree,))))
                finally:
                    stop(worker, tree)


def isolated(agent, sonny):
    from bench.sonny_screen import Tap
    model, url = start()
    try:
        store = Path.home() / 'state.sqlite'
        with closing(SocketClient(agent, store, url, 'echo', env=dict(os.environ))) as daemon:
            tap = Tap(daemon.socket_path, Path.home() / 'host.sock')
            return exercise(daemon, sonny, store, dict(os.environ), tap)
    finally:
        model.shutdown()
        model.server_close()


def exercise(daemon, sonny, store, env, tap):
    if not __debug__:
        raise RuntimeError('requires assertions')
    bots = [f'worker{i}' for i in range(24)]
    spec = {'name': 'follows', 'description': 'Follow.', 'answered_by': 'sonny', 'steps': True,
            'parameters': {'type': 'object', 'properties': {'add': {'type': 'object'},
                                                             'lost': {'type': 'boolean'}}}}
    add = {'add': {'name': 'deploy', 'agents': ['ops.deploy']}}
    samples = {case: [] for case in ('ordinary_list', 'cold', 'warm')}
    ops = {case: {} for case in samples}
    sizes = []

    def book(bot):
        return Path(str(store) + '.lookout') / f'{bot}.json'

    def call(bot, key, arguments):
        before = tap.counts()[0]
        started = time.monotonic_ns()
        msg = daemon.request('submit', bot=bot, request_id=key,
                             prompt='follows:' + json.dumps(arguments))['result']['message']
        done = daemon.finished(msg, timeout=10)
        elapsed = (time.monotonic_ns() - started) / 1e6
        assert done['data']['status'] == 'completed'
        if key in samples:
            samples[key].append(round(elapsed, 3))
            for op, count in tap.counts()[0].items():
                delta = count - before.get(op, 0)
                if delta:
                    ops[key][op] = ops[key].get(op, 0) + delta
        event, = [e for e in daemon.followers[bot].saved if e.get('turn') == msg
                  and e.get('event') == 'tool_completed']
        output = node_item(daemon, bot, event['data']['node'])['result']['output']
        return json.loads(output)

    flags = ['--store', str(store), '--socket', tap.path]
    deadline = time.monotonic() + 45
    assert 'result' in daemon.request('create', bot='ops.deploy', workspace=str(store.parent))
    with running([sonny, 'tool-host', *flags], env, ready='serving') as host:
        for bot in bots:
            if host.poll() is not None or time.monotonic() > deadline:
                raise RuntimeError('tool calls did not complete')
            assert 'result' in daemon.request('create', bot=bot, workspace=str(store.parent), declare=[spec])
            assert call(bot, 'add', add)['added']
            assert call(bot, 'ordinary_list', {})['follows'][0]['name'] == 'deploy'
            assert 'result' in daemon.request('close', bot=bot)
            cold = call(bot, 'cold', {'lost': True})
            assert cold['history'] == 'recorded' and cold['lost'][0]['definition']['name'] == 'deploy'
            assert call(bot, 'warm', {'lost': True}) == cold
            sizes.append(book(bot).stat().st_size)
            assert call(bot, 'again', add)['added']
            assert 'result' in daemon.request('close', bot=bot)

    # Read only atomically published files. A restarted stream can have
    # extra control traffic; its operations aren't part of the tool totals.
    starts = {bot: json.loads(book(bot).read_text())['last_close']['cursor'] for bot in bots}
    started = time.monotonic()
    with running([sonny, 'lookout', *flags], env) as lookout:
        while starts:
            for bot, previous in list(starts.items()):
                data = json.loads(book(bot).read_text())
                if data['last_close']['cursor'] > previous:
                    assert not data['subscriptions'] and len(data['last_close']['lost']) == 1
                    del starts[bot]
            if lookout.poll() is not None or time.monotonic() - started > 15:
                raise RuntimeError('startup reconciliation did not complete')
            if starts:
                time.sleep(.002)
        launch_ms = round((time.monotonic() - started) * 1000, 3)
    return {'subjects': len(bots), 'launch_to_all_receipts_ms': launch_ms,
            'receipt_file_bytes': percentiles(sizes, (50, 95)),
            'host_ops_total': ops,
            'submit_to_terminal_ms': {k: percentiles(v, (50, 95)) for k, v in samples.items()}}


if __name__ == '__main__':
    print(json.dumps(observe(*sys.argv[1:])))
