"""One synthetic PTY trial on an unmodified build, then a separate test overlay."""
import argparse
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile

PINS = {
    'source': ('b9cbb09d035db8b7c8ebe0e8ef6c21456c3c0523', 'd0638e84555a0417d8970643b67dddd439e15cb9'),
    'harness': ('c93875d815755477b9beff36a933bc1b2fb826d8', 'b6452cfde6270043de854baab6a88d0f84aa6a74'),
    'adapter': ('33be18f514da2857d372f4fd3148b44c2d5ef739', '25baf86995c7a45a12b5c4ec990ca710c23fe1c9'),
}
TESTS = [
    'first_edit_during_a_switch_is_unsent_until_a_fresh_key_in_the_new_window',
    'an_edit_and_mute_land_before_the_second_chunk_even_on_failure_or_escape',
    'a_failed_named_switch_keeps_input_out_of_the_source_and_its_actions',
]
HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def git(path, *args):
    return subprocess.check_output(['git', '-C', path, *args], text=True, timeout=30).strip()


def check(path):
    assert not git(path, 'status', '--porcelain', '--untracked-files=all')
    return git(path, 'rev-parse', 'HEAD'), git(path, 'rev-parse', 'HEAD^{tree}')


def overlay(tree, adapter):
    src = tree / 'sonny/src'
    shutil.copyfile(adapter / 'capture.rs', src / 'capture.rs')
    with (src / 'main.rs').open('a') as main:
        main.write('\n#[cfg(test)]\nmod capture;\n')
    path = src / 'key_loop_test.rs'
    code = path.read_text()

    def insert(test, anchor, expression):
        nonlocal code
        marker = 'async fn ' + TESTS[test] + '() {'
        assert code.count(marker) == 1
        left, tail = code.split(marker)
        body, right = tail.split('\n}', 1)
        assert body.count(anchor) == 1
        code = left + marker + body.replace(anchor, anchor + '\n' + expression) + '\n}' + right

    def save(test, anchor, name):
        insert(test, anchor, f'    crate::capture::save("{name}", terminal.backend().screen.buffer());')

    save(0, 'assert_eq!(terminal.backend().screen.buffer(), &baseline);', 'source')
    save(0, 'assert!(echo.contains("beta.lead") && echo.contains("› y") && !echo.contains("alpha"));', 'first')
    save(0, 'assert_eq!(terminal.backend().screen.buffer(), &before_enter);', 'blocked')
    save(0, 'assert!(screen_now(&frames).contains("› yes!"));', 'landed')
    # The drawing closure borrows the backend through both checks.
    # Read it only after each existing draw, never to request another.
    insert(1, 'terminal.draw(|frame| opening.draw(frame)).unwrap();', '''
                if end == "short" {
                    let slot = if opening.failed.is_some() { "short" } else { "second" };
                    crate::capture::save(slot, terminal.backend().screen.buffer());
                }''')
    save(2, 'tell.send(Switching::Failed("calc.gone is not there".into()))\n        .unwrap();', 'looking')
    save(2, 'assert!(app.switch_to.is_none() && app.lane.is_none());', 'missing')
    save(2, 'assert!(app.typed_ahead.is_empty() && app.switching_to.is_none());', 'back')
    path.write_text(code)


def visuals(root, source, adapter, out):
    sys.path.insert(0, str(adapter))
    import render
    tree = root / 'overlay'
    home = root / 'cells'
    home.mkdir()
    revision = PINS['source'][0]
    git(source, 'worktree', 'add', '--detach', tree, revision)
    assert check(tree) == PINS['source']
    overlay(tree, adapter)
    changed = git(tree, 'status', '--porcelain', '--untracked-files=all').splitlines()
    assert {line.split()[-1] for line in changed} == {
        'sonny/src/main.rs', 'sonny/src/key_loop_test.rs', 'sonny/src/capture.rs'}
    build = subprocess.check_output([
        'cargo', 'test', '--locked', '-p', 'sonny', '--bin', 'sonny', '--no-run',
        '--message-format=json-render-diagnostics'], cwd=tree, timeout=830)
    (exe,) = [msg['executable'] for msg in map(json.loads, build.splitlines())
              if msg.get('executable') and msg['target']['name'] == 'sonny']
    for i, test in enumerate(TESTS):
        directory = root / f't{i}'
        directory.mkdir()
        env = dict(HOME=str(directory), TMPDIR=str(directory), LANG='C.UTF-8',
                   TZ='UTC', PATH='/usr/bin:/bin', REVISION=revision)
        name = 'key_loop_test::' + test
        log = subprocess.check_output([exe, '--exact', name], cwd=home, env=env,
                                      text=True, timeout=90)
        assert f'test {name} ... ok' in log and '1 passed; 0 failed' in log
        print('passed', name)

    slots = {}
    def frame(slot, label, expected, absent=()):
        path = home / (slot + '.json')
        assert path.is_file() and not path.is_symlink() and slot not in slots
        rows = json.loads(path.read_text())
        assert len(rows) == 30 and all(len(row) == 100 for row in rows)
        text = '\n'.join(''.join(cell[0] for cell in row) for row in rows)
        assert all(value in text for value in expected), slot
        assert not any(value in text for value in (*absent, '/tmp/', '/home/', '/Users/')), slot
        slots[slot] = digest(path)
        return render.panel(label, rows, 100, 30)

    # Each sequence comes from one test. Durations are illustrative only.
    render.output('draft', [
        frame('source', 'Before the first edit', ['› keep this in alpha'], ['› yes']),
        frame('first', 'First edit during switch', ['beta.lead · unsent · opening', '› y'], ['alpha', '› yes']),
        frame('blocked', 'Paste, then Enter while opening', ['beta.lead · unsent · opening', '› yes'], ['alpha', '› yes!']),
        frame('landed', 'Destination ready, still unsent', ['› yes!'], ['keep this in alpha', 'unsent · opening']),
    ], 2)
    render.output('second', [
        frame('second', 'Waiting for the second chunk', ['beta.lead · unsent · opening', '› guarded'], ['alpha-kept']),
        frame('short', 'Second chunk incomplete', ['beta.lead · unsent', 'could not read', '› guarded'], ['alpha-kept']),
    ], 1)
    render.output('failure', [
        frame('looking', 'Looking up the destination', ['calc.gone', '› yes!'], ['› source']),
        frame('missing', 'Lookup failed', ['not there', '› yes!'], ['› source']),
        frame('back', 'Esc restores the source draft', ['› source'], ['› yes!']),
    ], 1)
    assert {p.name for p in home.iterdir()} == {k + '.json' for k in slots}
    return dict(tests=['key_loop_test::' + t for t in TESTS], cells=slots,
                overlay={n: digest(tree / 'sonny/src' / n) for n in ('main.rs', 'key_loop_test.rs', 'capture.rs')},
                fonts={p.name: digest(p) for p in render.FONTS},
                width=100 * render.W + 32, height=30 * render.H + 62,
                frames={'draft': 4, 'second': 2, 'failure': 3},
                illustrative_ms=1800, pillow=render.__version__, executable=digest(Path(exe)))


def expired(*_):
    raise TimeoutError('phase expired')


def main():
    if not __debug__ or sys.platform != 'linux':
        raise RuntimeError('requires assertions and Linux')
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    for key in [*PINS, 'out']:
        parser.add_argument('--' + key, type=Path, required=True)
    args = parser.parse_args()
    for key, pin in PINS.items():
        path = getattr(args, key).resolve()
        setattr(args, key, path)
        assert check(path) == pin, key
    out = args.out.resolve()
    assert out == Path.cwd() / 'evidence' and not out.exists()
    assert os.environ['GITHUB_RUN_ATTEMPT'] == '1'
    head, tree = check(REPO)
    assert head == os.environ['EVIDENCE_COMMIT']
    adapter = args.adapter / '.github/scripts/visual'
    workflow = REPO / '.github/workflows/sonny-evidence.yml'
    binaries = Path(os.environ['CARGO_TARGET_DIR']).resolve() / 'release'
    sources = [workflow, HERE / 'run.py', HERE / 'held_switch.py', HERE / 'held_pty.py',
               adapter / 'capture.rs', adapter / 'render.py', args.source / 'Cargo.lock',
               *[args.harness / 'bench' / name for name in
                 ['pty_frames.py', 'pty_replay.py', 'requirements.txt', 'synthetic_model.py',
                  'ui_loads.py', 'lead_switch.py', 'ends.py', 'runtime_client.py',
                  'sonny_screen.py', 'socket_client.py']]]
    sources.extend(args.source / 'sonny/src' / p for p in ('main.rs', 'key_loop_test.rs', 'switch_draft.rs'))
    info = dict(pins=PINS, head=head, tree=tree, run=os.environ['GITHUB_RUN_ID'],
                attempt=1, job=os.environ['GITHUB_JOB'],
                rustc=subprocess.check_output(['rustc', '--version'], cwd=args.source, text=True).strip(),
                python=sys.version.split()[0],
                dependencies={n: importlib.metadata.version(n) for n in ('pyte', 'psutil', 'wcwidth')},
                source_hashes={p.name: digest(p) for p in sources},
                release={n: digest(binaries / n) for n in ('agent', 'sonny')})
    sys.path.insert(0, str(args.harness))
    from held_pty import trial
    signal.signal(signal.SIGALRM, expired)
    with tempfile.TemporaryDirectory(prefix='hs-', dir='/tmp') as work:
        root = Path(work)
        signal.alarm(600)
        rows, info['pty'] = trial(root, binaries)
        signal.alarm(900)
        assert check(args.source) == PINS['source']
        out.mkdir()
        info['overlay'] = visuals(root, args.source, adapter, out)
        signal.alarm(0)
    with (out / 'ordered.jsonl').open('x') as stream:
        for row in rows:
            print(json.dumps(row), file=stream)
    allowed = {'ordered.jsonl'} | {f'{slot}.{ext}' for slot in ('draft', 'second', 'failure')
                                    for ext in ('gif', 'png')}
    assert all(p.is_file() and not p.is_symlink() for p in out.iterdir())
    assert {p.name for p in out.iterdir()} == allowed
    info['outputs'] = {n: digest(out / n) for n in sorted(allowed)}
    with (out / 'manifest.json').open('x') as stream:
        json.dump(info, stream, indent=2)
    print('verified', len(rows), 'ordered observations and three capture sequences')


if __name__ == '__main__':
    main()
