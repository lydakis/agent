"""Does pacing starve one agent? N small bots take turns back to back against
`bench.streaming_model` playing Bedrock (no rate-limit headers, quota
charged input + reserve at a call's start and settled at its end); one
'lead' bot with a big history, the person's agent, takes a turn
--lead-gap seconds after its last one ends (--lead-bytes 0: a lead the
size of the others, the control). Reports each side's turn
latency and the lead's retries, refusals, parks and holds.

Run from the repo root after `cargo build --release --bin agent`:
    python3 -m bench.pace_fairness --out /tmp/pf --tpm 600000
"""
import argparse, asyncio, json, subprocess, sys, tempfile, time
from pathlib import Path

from bench.events import percentiles
from bench.scale_screen import Conn, stop
from bench.targets import clean_env

HERE = Path(__file__).resolve().parent


async def run(a):
    out = Path(a.out).resolve()
    out.mkdir(parents=True)
    mock_cmd = [sys.executable, str(HERE / 'streaming_model.py'), '--stats', str(out / 'mock.json'),
                '--ttft-ms', str(a.ttft_ms), '--tokens', str(a.tokens), '--tps', str(a.tps),
                '--tpm', str(a.tpm), '--charge-output', str(a.reserve), '--burn', str(a.burn),
                '--no-headers', '--jitter', '0.5', '--big-bytes', str(a.lead_bytes // 2 or 1 << 20)]
    if a.no_retry_after:
        mock_cmd.append('--no-retry-after')
    mock = subprocess.Popen(mock_cmd, stdout=subprocess.PIPE, text=True)
    port = json.loads(mock.stdout.readline())['port']
    sockdir = tempfile.mkdtemp(prefix='fr-', dir='/tmp')
    sock = f'{sockdir}/d.sock'
    ws = out / 'ws'
    ws.mkdir()
    env = clean_env()
    env['HOME'] = str(out / 'home')
    daemon = subprocess.Popen([a.binary, 'serve', '--store', str(out / 'state.sqlite'),
                               '--provider', f'openai=responses,http://127.0.0.1:{port}/v1',
                               '--socket', sock], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=(out / 'daemon.err').open('w'), env=env, start_new_session=True)
    try:
        for _ in range(500):
            try:
                ctl = await Conn.open(sock)
                break
            except (ConnectionRefusedError, FileNotFoundError):
                await asyncio.sleep(.02)
        workers = [f'w{i}' for i in range(a.bots)]
        small = 'Test agent. ' + 'x' * a.worker_bytes
        # A worker's calls stay one size: its context is its newest message
        # and the reply before it. The lead keeps its whole history, the
        # big seed included; with no seed it is one more worker.
        bounded = {'context_items': 2}
        futs = [ctl.send('create', bot=b, workspace=str(ws), model='openai/mock', instructions=small,
                         tools=['echo'], settings=bounded) for b in workers]
        lead = dict(instructions='Lead agent.') if a.lead_bytes else dict(instructions=small, settings=bounded)
        futs.append(ctl.send('create', bot='lead', workspace=str(ws), model='openai/mock', tools=['echo'], **lead))
        for r in await asyncio.gather(*futs):
            assert 'result' in r, r
        fire = await Conn.open(sock)
        r = await fire.request('follow', bot='*', after=0)
        assert 'result' in r, r
        seq, sub = {}, {}
        lat = {'w': [], 'lead': []}
        lead_events = []
        state = dict(measuring=False, stopping=False, t0=None)
        per_worker = {b: 0 for b in workers}

        def submit(bot):
            seq[bot] = seq.get(bot, 0) + 1
            sub[bot] = time.monotonic()
            ctl.send('submit', bot=bot, request_id=f'r{seq[bot]}', prompt=f'hello {seq[bot]}', delivery='reject')

        async def lead_again():
            await asyncio.sleep(a.lead_gap)
            if not state['stopping']:
                submit('lead')

        def on_event(m):
            bot = m.get('bot')
            if bot == 'lead' and state['measuring']:
                lead_events.append(dict(t=round(time.monotonic() - state['t0'], 1), event=m.get('event'), data=m.get('data')))
            if m.get('event') != 'turn_finished':
                return
            began = sub.pop(bot, None)
            if state['measuring'] and began and m['data'].get('status') == 'completed':
                lat['lead' if bot == 'lead' else 'w'].append(time.monotonic() - began)
                if bot != 'lead':
                    per_worker[bot] += 1
            if state['stopping']:
                return
            if bot == 'lead':
                asyncio.get_running_loop().create_task(lead_again())
            else:
                submit(bot)
        # The lead's history: one big message answered before the storm.
        if a.lead_bytes:
            seeded = asyncio.get_running_loop().create_future()
            def seed_done(m):
                if m.get('bot') == 'lead' and m.get('event') == 'turn_finished' and not seeded.done():
                    seeded.set_result(m['data'])
            fire.on_event = seed_done
            r = await ctl.request('submit', bot='lead', request_id='seed', prompt='z' * a.lead_bytes,
                                  delivery='reject')
            assert 'result' in r, r
            print('seeded', await asyncio.wait_for(seeded, 60), flush=True)
        fire.on_event = on_event
        for b in workers:
            submit(b)
        await asyncio.sleep(a.warmup)
        state['measuring'], state['t0'] = True, time.monotonic()
        submit('lead')
        await asyncio.sleep(a.seconds)
        state['measuring'] = False
        state['stopping'] = True
        lead_open = (time.monotonic() - sub['lead']) if 'lead' in sub else None
        mstats = json.loads((out / 'mock.json').read_text())
        st = (await ctl.request('stats'))['result']
        worker = percentiles(lat['w'])
        res = dict(
            bots=a.bots, seconds=a.seconds, lead_bytes=a.lead_bytes, worker_bytes=a.worker_bytes,
            worker_turns=len(lat['w']),
            worker_p50=round(worker['p50'] or 0, 1), worker_p95=round(worker['p95'] or 0, 1),
            worker_max=round(max(lat['w'] or [0]), 1),
            workers_min_turns=min(per_worker.values()), workers_max_turns=max(per_worker.values()),
            lead_turns=len(lat['lead']), lead_lat=[round(x, 1) for x in lat['lead']],
            lead_still_open_s=None if lead_open is None else round(lead_open, 1),
            lead_retries=sum(1 for e in lead_events if e['event'] == 'retry'),
            lead_refused=sum(1 for e in lead_events if e['event'] == 'retry' and (e['data'] or {}).get('error', '').endswith('429')),
            lead_paced=sum(1 for e in lead_events if e['event'] == 'turn_paced'),
            lead_held=[e for e in lead_events if e['event'] == 'turn_paced' and (e['data'] or {}).get('blocked')][:3],
            mock={k: mstats.get(k) for k in ('requests', 'completed', 'refused_429', 'big_requests', 'big_429', 'small_requests', 'small_429')},
            pool=st['providers']['openai']['pools'],
        )
        (out / 'lead_events.json').write_text(json.dumps(lead_events))
        (out / 'result.json').write_text(json.dumps(res, indent=1))
        print(json.dumps(res, indent=1))
        try:
            await asyncio.wait_for(ctl.request('shutdown'), 20)
        except Exception:
            pass
    finally:
        stop(daemon)
        stop(mock)


if __name__ == '__main__':
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument('--binary', default=str(HERE.parent / '.local/target/release/agent'))
    p.add_argument('--out', required=True)
    p.add_argument('--bots', type=int, default=100)
    p.add_argument('--warmup', type=float, default=20)
    p.add_argument('--seconds', type=float, default=300)
    p.add_argument('--ttft-ms', type=float, default=500)
    p.add_argument('--tokens', type=int, default=150)
    p.add_argument('--tps', type=float, default=50)
    p.add_argument('--tpm', type=int, default=1_000_000)
    p.add_argument('--reserve', type=int, default=4000)
    p.add_argument('--burn', type=int, default=10)
    p.add_argument('--worker-bytes', type=int, default=2000)
    p.add_argument('--lead-bytes', type=int, default=400000)
    p.add_argument('--lead-gap', type=float, default=5)
    p.add_argument('--no-retry-after', action='store_true')
    asyncio.run(run(p.parse_args()))
