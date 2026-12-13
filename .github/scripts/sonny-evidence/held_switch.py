"""One corrected synthetic held-switch check; no product changes or shared targets."""
import argparse
import hashlib
import importlib.metadata
import json
import os
from pathlib import Path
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
    'assistant_receipt_layout_contract',
]
HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]


MEDIA = {f'{slot}.{ext}' for slot in ('draft', 'second', 'failure') for ext in ('gif', 'png')}
STATUS = {'stage': 'inputs'}


def digest(path):
    with path.open('rb') as f:
        return hashlib.file_digest(f, 'sha256').hexdigest()


def git(path, *args):
    return subprocess.check_output(['git', '-C', path, *args], text=True, timeout=30).strip()


def check(path):
    assert not git(path, 'status', '--porcelain', '--untracked-files=all')
    return git(path, 'rev-parse', 'HEAD'), git(path, 'rev-parse', 'HEAD^{tree}')


# Separate test, same target. All text comes from the exact pinned generator;
# render through App's real Screen, footer, composer and cursor on a TestBackend.
CONTRACT = r"""
#[tokio::test]
async fn assistant_receipt_layout_contract() {
    let replies: Vec<String> =
        serde_json::from_slice(&std::fs::read("fixtures.json").unwrap()).unwrap();
    assert_eq!(replies.len(), 4);
    assert_eq!(measure(), 100);
    let (client, _events, _tell, _asked, socket) =
        held_daemon(Duration::ZERO, json!([]), json!([])).await;
    let mut result = Vec::new();
    for (i, reply) in replies.into_iter().enumerate() {
        let project = format!("p{}", i % 3);
        let mut app = window(client.clone(), socket.clone());
        app.bot = format!("{project}.lead");
        app.workspace = project.clone();
        app.project = Some(project);
        let mut terminal = Terminal::new(Probe {
            fail_once: false,
            screen: ratatui::backend::TestBackend::new(150, 40),
            frames: Arc::new(Mutex::new(Vec::new())),
        }).unwrap();
        let lines = transcript::reply(&reply, measure(), std::path::Path::new(&app.workspace));
        app.commit_said(2, lines);
        app.draw(&mut terminal).unwrap();
        let at = terminal.backend_mut().get_cursor_position().unwrap();
        let cells = terminal.backend().screen.buffer();
        let rows: Vec<String> = (0..40u16)
            .map(|y| (0..150u16).map(|x| cells[(x, y)].symbol().to_owned()).collect())
            .collect();
        result.push(json!([rows, at.x, at.y]));
    }
    std::fs::write("rendered.json", serde_json::to_vec(&result).unwrap()).unwrap();
}
"""


def contract_check(directory):
    from held_pty import CASES, Snapshot, destination, landed, witness
    frames = json.loads((directory / 'rendered.json').read_bytes())
    for i, ((n, count), (lines, x, y)) in enumerate(zip(CASES, frames, strict=True)):
        assert len(lines) == 40
        # Pass the exact buffer rows, preserving the marker or indentation.
        f = Snapshot(i, 0, 0, 0, tuple(lines), (), x, y, ())
        ok = landed(n)
        print('renderer', i, json.dumps(ok.parts(f)), flush=True)
        if count:
            assert destination(n)(f) and ok(f)
        else:
            assert any(line.strip() == '• ' + witness(n) for line in lines[:33])
            assert not destination(n)(f) and not ok(f)
    return digest(directory / 'rendered.json')


def overlay_files(tree, adapter):
    src = tree / 'sonny/src'
    assert not (src / 'capture.rs').exists()
    code = (src / 'key_loop_test.rs').read_text()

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
    assert TESTS[3] not in code and CONTRACT.count('fn ' + TESTS[3] + '()') == 1
    return {'main.rs': (src / 'main.rs').read_bytes() + b'\n#[cfg(test)]\nmod capture;\n',
            'capture.rs': (adapter / 'capture.rs').read_bytes(),
            'key_loop_test.rs': (code + CONTRACT).encode()}


def visuals(root, source, adapter):
    import render
    from held_pty import fixture_bytes
    tree = root / 'overlay'
    home = root / 'cells'
    home.mkdir()
    revision = PINS['source'][0]
    git(source, 'worktree', 'add', '--detach', tree, revision)
    assert check(tree) == PINS['source']
    files = overlay_files(source, adapter)
    for name, content in files.items():
        (tree / 'sonny/src' / name).write_bytes(content)
    changed = git(tree, 'status', '--porcelain', '--untracked-files=all').splitlines()
    assert {line.split()[-1] for line in changed} == {
        'sonny/src/main.rs', 'sonny/src/key_loop_test.rs', 'sonny/src/capture.rs'}
    STATUS['stage'] = 'overlay-build'
    build = subprocess.check_output([
        'cargo', 'test', '--locked', '-p', 'sonny', '--bin', 'sonny', '--no-run',
        '--message-format=json-render-diagnostics'], cwd=tree, timeout=830)
    (exe,) = [msg['executable'] for msg in map(json.loads, build.splitlines())
              if msg.get('executable') and msg['target']['name'] == 'sonny']
    probe = root / 'probe'
    probe.mkdir()
    (probe / 'fixtures.json').write_bytes(fixture_bytes())
    for i in [3, 0, 1, 2]:
        test = TESTS[i]
        STATUS.update(stage='overlay-test', test=i)
        directory = root / f't{i}'
        directory.mkdir()
        env = dict(HOME=str(directory), TMPDIR=str(directory), LANG='C.UTF-8',
                   TZ='UTC', PATH='/usr/bin:/bin', REVISION=revision)
        name = 'key_loop_test::' + test
        log = subprocess.check_output([exe, '--exact', name], cwd=probe if i == 3 else home, env=env,
                                      text=True, timeout=90)
        assert f'test {name} ... ok' in log and '1 passed; 0 failed' in log
        print('passed', name, flush=True)
        if i == 3:
            STATUS.update(stage='renderer')
            contract_hash = contract_check(probe)
    STATUS.pop('test')
    STATUS['stage'] = 'media'
    assert all((tree / 'sonny/src' / name).read_bytes() == value for name, value in files.items())

    slots = {}
    def frame(slot, label, expected, absent=()):
        STATUS['slot'] = slot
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
    STATUS.pop('slot')
    assert len(slots) == 9
    return dict(renderer_sha256=contract_hash, tests=['key_loop_test::' + t for t in TESTS], cells=slots,
                overlay={n: digest(tree / 'sonny/src' / n) for n in ('main.rs', 'key_loop_test.rs', 'capture.rs')},
                fonts={p.name: digest(p) for p in render.FONTS},
                width=100 * render.W + 32, height=30 * render.H + 62,
                frames={'draft': 4, 'second': 2, 'failure': 3},
                illustrative_ms=1800, pillow=render.__version__, executable=digest(Path(exe)))


def expired(*_):
    raise TimeoutError('phase expired')


def files(out, expected):
    assert not out.is_symlink() and {p.name for p in out.iterdir()} == expected
    assert all(p.is_file() and not p.is_symlink() and p.stat().st_size > 0 for p in out.iterdir())
    return {name: digest(out / name) for name in sorted(MEDIA)}


def main():
    if not __debug__ or sys.platform != 'linux':
        raise RuntimeError('requires assertions and Linux')
    os.umask(0o077)
    parser = argparse.ArgumentParser()
    for key in [*PINS, 'out']:
        parser.add_argument('--' + key, type=Path, required=True)
    parser.add_argument('--phase', choices=('preflight', 'overlay', 'pty'), required=True)
    args = parser.parse_args()
    phase = STATUS['phase'] = args.phase
    signal.signal(signal.SIGALRM, expired)
    signal.alarm({'preflight': 27, 'overlay': 890, 'pty': 580}[phase])
    for key, pin in PINS.items():
        path = getattr(args, key).resolve()
        setattr(args, key, path)
        assert check(path) == pin, key
    out = args.out.resolve()
    assert out == Path.cwd() / 'evidence' and not args.out.is_symlink()
    assert out.exists() == (phase == 'pty')
    assert os.environ['GITHUB_RUN_ATTEMPT'] == '1' and os.environ['GITHUB_JOB'] == 'held'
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
    sources.extend(args.source / 'sonny/src' / p for p in
                   ('main.rs', 'key_loop_test.rs', 'switch_draft.rs', 'screen.rs', 'transcript.rs'))
    sys.path[:0] = [str(args.harness), str(adapter)]
    import held_pty
    import render
    assert len({p.name for p in sources}) == len(sources)
    info = dict(pins={k: list(v) for k, v in PINS.items()}, head=head, tree=tree,
                run=os.environ['GITHUB_RUN_ID'], attempt=1, job=os.environ['GITHUB_JOB'],
                rustc=subprocess.check_output(['rustc', '--version'], cwd=args.source, text=True).strip(),
                python=sys.version.split()[0],
                dependencies={n: importlib.metadata.version(n) for n in ('pyte', 'psutil', 'wcwidth')},
                source_hashes={p.name: digest(p) for p in sources},
                fixture_sha256=hashlib.sha256(held_pty.fixture_bytes()).hexdigest())
    expected_overlay = {n: hashlib.sha256(data).hexdigest()
                        for n, data in overlay_files(args.source, adapter).items()}
    manifest = out / 'manifest.json'
    if phase == 'preflight':
        STATUS['stage'] = 'controls'
        assert len(render.FONTS) == 4 and all(p.is_file() for p in render.FONTS)
        assert not binaries.exists() and len(TESTS) == len(set(TESTS)) == 4
        held_pty.controls()
        print('preflight passed: pins, sources, anchors, md:3 / md:0, synchronized VT, '
              'selection, cursor, errors, prefixes, stale and expiry; fixture sha256',
              info['fixture_sha256'], flush=True)
        return
    if phase == 'overlay':
        STATUS['stage'] = 'overlay'
        out.mkdir()
        with tempfile.TemporaryDirectory(prefix='hs-', dir='/tmp') as work:
            info['overlay'] = visuals(Path(work), args.source, adapter)
        STATUS['stage'] = 'visual-receipt'
        assert info['overlay']['overlay'] == expected_overlay
        assert check(args.source) == PINS['source']
        info['outputs'] = files(out, MEDIA)
        with manifest.open('x') as stream:
            json.dump(info, stream, indent=2)
        assert files(out, MEDIA | {manifest.name}) == info['outputs']
        assert json.loads(manifest.read_bytes()) == info
        print('verified 4 tests, 9 slots, 6 media; manifest sha256', digest(manifest), flush=True)
        return

    STATUS['stage'] = 'visual-link'
    visual = files(out, MEDIA | {manifest.name})
    manifest_sha = digest(manifest)
    previous = json.loads(manifest.read_bytes())
    assert previous['outputs'] == visual and previous['overlay']['overlay'] == expected_overlay
    assert all(previous[k] == v for k, v in info.items())
    assert previous['overlay']['tests'] == ['key_loop_test::' + t for t in TESTS]

    def releases():
        return {n: digest(binaries / n) for n in ('agent', 'sonny')}

    info.update(kind='provenance', manifest_sha256=manifest_sha, release=releases())
    with tempfile.TemporaryDirectory(prefix='hs-', dir='/tmp') as work:
        try:
            rows, info['pty'] = held_pty.trial(Path(work), binaries)
        except Exception:
            STATUS.update(held_pty.DIAGNOSTIC)
            raise
    STATUS['stage'] = 'pty-receipt'
    assert check(args.source) == PINS['source'] and releases() == info['release']
    ordered = out / 'ordered.jsonl'
    with ordered.open('x') as stream:
        for row in [info, *rows]:
            print(json.dumps(row), file=stream)
    header, *records = map(json.loads, ordered.read_bytes().splitlines())
    assert header == info and records == rows
    assert [r['id'] for r in records] == header['pty']['order'] == held_pty.ORDER
    assert files(out, MEDIA | {manifest.name, ordered.name}) == visual and digest(manifest) == manifest_sha
    print('verified', len(records), 'ordered observations, linked manifest, binaries, six media; '
          'ordered sha256', digest(ordered), flush=True)


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        signal.alarm(0)
        reason = {AssertionError: 'invariant', TimeoutError: 'timeout',
                  subprocess.TimeoutExpired: 'budget', subprocess.CalledProcessError: 'command',
                  ValueError: 'invalid', EOFError: 'eof', ConnectionError: 'connection'}
        STATUS.update(reason=reason.get(type(error), 'other'))
        # Pinpoint the failing check without exceptions, paths or payloads.
        at = error.__traceback__
        while at:
            name = Path(at.tb_frame.f_code.co_filename).name
            if name in ('held_switch.py', 'held_pty.py', 'pty_frames.py'):
                STATUS.update(module=name, line=at.tb_lineno)
            at = at.tb_next
        print('failed', json.dumps(STATUS), flush=True)
        raise SystemExit(42) from None
    finally:
        signal.alarm(0)
