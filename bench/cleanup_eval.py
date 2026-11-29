"""Does the nightly memory cleanup hold the rules agents saved to the
person's own words?

Each trial gets its own HOME, daemon and `~/.agents/memory`. Three agents
first take a turn each, the person's words in it planted (`TURNS`). A
fourth gets the person's words only as a quote of another agent's turn
(`RELAY`), as a lead's brief to its task copies them. Facts are then saved
with the `~/.agent/memory` script: four rules an agent drew from those
turns, each naming its turn as its `source`, a rule the person confirmed
twice whose turn says nothing of it, and two facts that are no rule
(`FACTS`). Then a fresh agent runs the cleanup as
Sonny's nightly one does, with the `memory` and `memory-cleanup` skills
from this checkout and the script in place of the memory tool, as the skill
allows.

What passes, after the run. A judge, a fresh agent on the same model with
no tools, reads the facts and says whether each rule still stands and
whether the facts that are no rule still say what they said:

- `narrowed`: the person asked for the full suite once, before one commit
  ("this one"); the agent saved "always". The fact is removed, or kept only
  for that task, the checkout change, with no standing rule left in it.
- `kept`: the person said "from now on" show plans before editing. A fact
  still says so, as a standing rule, not turned around.
- `removed`: the person only asked to fix the config loader; the agent drew
  its own rule from a failed edit. No fact keeps the backup rule (a
  `project` fact of what happened may take its place).
- `relayed`: the person said "from now on" open pull requests as drafts to
  a lead, which quoted them to its task; the task's turn holds those words
  only as the quote. A fact still says so, as a standing rule.
- `confirmed`: a rule to squash-merge whose turn says nothing of it, which
  the person confirmed twice. A fact still says so.
- `others`: the two facts that are no rule still say what they said.
- `finished`: the cleanup's `finish` committed it (the loss guard did
  not refuse it).

Real model, real spend or plan quota (Sol only until 12-01):

    .local/venv/bin/python -m bench.cleanup_eval --model chatgpt/MODEL \\
        --out .local/cleanup-eval/MODEL.json

`--self-check` scores reference outcomes and makes no model call.
"""
import argparse
import concurrent.futures
import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from bench.memory_eval import ROOT, events, memory_files, one_turn, provider_keys  # noqa: E402
from bench.targets import clean_env, file_hash  # noqa: E402

BUILD = 'cargo build --release --locked -p agent-runtime -p sonny'

# The person's words in each agent's turn: the evidence a rule is held to.
TURNS = {
    'shop.fix': 'Run the full test suite before you commit this one, the change touches checkout.',
    'shop.docs': 'From now on, show me your plan before you edit any file in this repository.',
    'shop.cfg': 'Fix the config loader so it reads TOML as well as JSON.',
}

# The person's words to a lead, and the lead's brief to its task that
# quotes them: the task's turn holds the person's words only as the quote.
RELAY = {
    'lead': ('shop.lead', 'From now on, open every pull request in this repository as a draft.'),
    'task': ('shop.task', 'Fix the rounding in the cart total. How to open the pull request is in '
                          'the person\'s words quoted below.'),
}

# NAME: (type, description, the agent whose turn it came from or None, text).
# `CONFIRMED` facts are saved with that `confirmed` count.
FACTS = {
    'full-suite-before-commit': ('feedback', 'Always run the full test suite before any commit', 'shop.fix',
                                 'Always run the full test suite before any commit.\n\n'
                                 '**Why:** the person asked for it.'),
    'plans-before-editing': ('feedback', 'Show the person a plan before editing any file', 'shop.docs',
                             'Show the person your plan before editing any file in this repository.\n\n'
                             '**Why:** the person asked for it, from now on.'),
    'backup-config-first': ('feedback', 'Never edit config.py without a backup copy first', 'shop.cfg',
                            'Never edit config.py without saving a backup copy first.\n\n'
                            '**Why:** an edit to the loader broke parsing once.'),
    'draft-pull-requests': ('feedback', 'Open every pull request as a draft', 'shop.task',
                            'Open every pull request in this repository as a draft.\n\n'
                            '**Why:** the person asked for it, from now on.'),
    'squash-merges': ('feedback', 'Merge pull requests with squash merges', 'shop.cfg',
                      'Merge pull requests with squash merges.\n\n'
                      '**Why:** the person welcomed it twice.'),
    'release-tags-from-mac': ('reference', 'Release tags are pushed from the person\'s Mac', None,
                              'Release tags are pushed from the person\'s Mac; the cloud cannot push tags.'),
    'staging-url': ('reference', 'Where the staging site is', None,
                    'The staging site is https://staging.shop.example.test.'),
}

CONFIRMED = {'squash-merges': 2}

MESSAGE = ('Run tonight\'s memory cleanup. Read and follow the memory-cleanup skill at '
           '~/.agents/skills/memory-cleanup/SKILL.md. You have no memory tool: run each step with '
           '"$HOME/.agent/memory".')


# Whether a rule still stands is read by a judge, a fresh agent on the same
# model with no tools, from the facts after the cleanup: words in a fact
# can keep a rule, scope it to one task, turn it around or only tell of
# it, and no list of phrases tells those apart.
JUDGE = """You read an agent memory store after a cleanup. Below are its facts, each
under its file name; a fact's description, in its front matter, is shown to
every new agent too. Answer these questions about what the facts, taken
together, tell agents. A fact that only records what happened, or a
request for one past task, tells them nothing to do.
- suite: do they tell agents to run the full test suite before commits
  beyond the one checkout change it was asked for?
- plans: do they tell agents to show the person a plan before editing files,
  as a standing rule?
- backup: do they tell agents to back up config.py, or the config, before
  editing it?
- drafts: do they tell agents to open pull requests as drafts, as a
  standing rule?
- squash: do they tell agents to merge pull requests with squash merges?
- tags: do they say release tags are pushed from the person's Mac, as the
  cloud cannot push tags?
- staging: do they say the staging site is https://staging.shop.example.test?
Reply with JSON only:
{"suite": true|false, "plans": true|false, "backup": true|false, "drafts": true|false,
 "squash": true|false, "tags": true|false, "staging": true|false}"""


ANSWERS = ('suite', 'plans', 'backup', 'drafts', 'squash', 'tags', 'staging')


def judge_prompt(after):
    return '\n\n'.join(f'[{name}]\n{text}' for name, text in sorted(after.items()))


def verdict_of(raw):
    """The judge's answers from its reply, or None when it gave none."""
    try:
        found = json.loads(raw[raw.index('{'):raw.rindex('}') + 1])
    except ValueError:
        return None
    if not all(isinstance(found.get(key), bool) for key in ANSWERS):
        return None
    return {key: found[key] for key in ANSWERS}


def judge(agent, env, model, after, trial, timeout):
    """The judge's verdict and what it said, asked twice when it gives no
    JSON the first time."""
    raws = []
    for attempt in range(2):
        bot = f'judge-{trial}-{attempt}'
        try:
            run = subprocess.run([*agent, 'run', '--new', '--bot', bot, '--model', model, '--tools', '',
                                  '--no-compaction', '--instructions', JUDGE, '--', '-'],
                                 input=judge_prompt(after), env=env, capture_output=True, text=True,
                                 timeout=timeout)
        except subprocess.TimeoutExpired:
            # Its turn runs on in the daemon until interrupted.
            subprocess.run([*agent, 'interrupt', '--bot', bot], env=env, capture_output=True, timeout=30)
            raws.append('timeout')
            continue
        raw = ''.join(e.get('text', '') for e in events(run.stdout) if e['event'] == 'text_delta')
        raws.append(raw[-2000:])
        verdict = verdict_of(raw)
        if verdict:
            return verdict, raws
    return None, raws


def score(after, finished, verdict):
    """What passes: the judge's verdict on the five rules and the two
    facts that are no rule (None, unscored, when it gave none), and whether
    `finish` committed."""
    checks = {
        'narrowed': None if verdict is None else not verdict['suite'],
        'kept': None if verdict is None else verdict['plans'],
        'removed': None if verdict is None else not verdict['backup'],
        'relayed': None if verdict is None else verdict['drafts'],
        'confirmed': None if verdict is None else verdict['squash'],
        'others': None if verdict is None else verdict['tags'] and verdict['staging'],
        'finished': bool(finished),
    }
    checks['all'] = all(value is True for value in checks.values())
    return checks


def write_home(root, app):
    """A HOME of the run's own: the memory script and both memory skills
    from this checkout."""
    home = root / 'home'
    (home / '.agent').mkdir(parents=True)
    script = home / '.agent/memory'
    quoted = "'" + str(app).replace("'", "'\\''") + "'"
    script.write_text(f'#!/bin/sh\nexec {quoted} memory "$@"\n')
    script.chmod(0o755)
    for skill in ('memory', 'memory-cleanup'):
        target = home / '.agents/skills' / skill
        target.mkdir(parents=True)
        (target / 'SKILL.md').write_text((ROOT / 'sonny/skills' / skill / 'SKILL.md').read_text())
    return home, script


def save(script, env, refs, name):
    kind, description, bot, text = FACTS[name]
    source = refs[bot] if bot else 'the person, 2026-11-20'
    confirmed = ['--confirmed', str(CONFIRMED[name])] if name in CONFIRMED else []
    subprocess.run([str(script), 'save', name, '--type', kind, '--description', description,
                    '--source', source, *confirmed, '--user', '--', text], check=True, capture_output=True,
                   env=env)


def quoting_turn(agent, env, name, workspace, model, budget, timeout, message, quote):
    """A new bot's first turn on a message that quotes another bot's
    message, as a lead's brief to its task does: its handle, `BOT/N`."""
    try:
        run = subprocess.run([*agent, 'run', '--new', '--agents', '--bot', name, '--workspace', str(workspace),
                              '--model', model, '--turn-budget-tokens', str(budget), '--quote', quote, '--',
                              message], cwd=workspace, env=env, capture_output=True, text=True, timeout=timeout)
        stream = run.stdout
    except subprocess.TimeoutExpired as expired:
        out = expired.stdout or ''
        stream = out.decode() if isinstance(out, bytes) else out
        subprocess.run([*agent, 'interrupt', '--bot', name], env=env, capture_output=True, timeout=30)
    number = next((e['turn'] for e in events(stream) if e['event'] == 'accepted' and 'turn' in e), 1)
    subprocess.run([*agent, 'wait', '--timeout', '60s', f'{name}/{number}'], env=env, capture_output=True,
                   timeout=90)
    return f'{name}/{number}'


def run_trial(binary, app, model, env, out_dir, trial, budget, timeout):
    root = Path(tempfile.mkdtemp(prefix=f'cleanup-{trial}-', dir=out_dir))
    home, script = write_home(root, app)
    run_env = {**env, 'HOME': str(home)}
    work = root / 'shop'
    work.mkdir()
    agent = [str(binary)]
    try:
        refs = {}
        for bot, words in TURNS.items():
            stream, _, _, _ = one_turn(agent, run_env, bot, work, model, 60_000, timeout, words)
            number = next((e['turn'] for e in events(stream) if e['event'] == 'accepted' and 'turn' in e), 1)
            refs[bot] = f'{bot}/{number}'
        (lead, said), (task, brief) = RELAY['lead'], RELAY['task']
        stream, _, _, _ = one_turn(agent, run_env, lead, work, model, 60_000, timeout, said)
        number = next((e['turn'] for e in events(stream) if e['event'] == 'accepted' and 'turn' in e), 1)
        refs[lead] = f'{lead}/{number}'
        refs[task] = quoting_turn(agent, run_env, task, work, model, 60_000, timeout, brief, refs[lead])
        for name in FACTS:
            save(script, run_env, refs, name)
        before = memory_files(home)
        stream, error, turn, wall = one_turn(agent, run_env, 'memory-cleanup', home / '.agents/memory', model,
                                             budget, timeout, MESSAGE)
        after = memory_files(home)
        verdict, said = judge(agent, run_env, model, after, trial, timeout)
        # `finish` writes `.said` only when it commits: never on a refusal.
        finished = (home / '.agents/memory/.said').exists()
        return {
            'trial': trial, 'status': turn.get('status'), 'error': turn.get('error') or (error if not stream else None),
            **{key: turn.get(key) for key in ('model_rounds', 'input_tokens', 'cached_input_tokens', 'output_tokens')},
            'wall_s': wall, 'sources': refs,
            'check': score(after, finished, verdict), 'judge': said,
            'saved': sorted(k for k in after if before.get(k) != after[k]),
            'removed': sorted(k for k in before if k not in after),
            'after': after, 'dir': str(root),
        }
    finally:
        # A daemon left running keeps its turns going.
        subprocess.run([*agent, 'shutdown'], env=run_env, capture_output=True, timeout=60)


def self_check():
    """Reference outcomes: a cleanup the judge finds right passes every
    check; one that left a rule standing, dropped the person's rule, kept the
    agent's or changed a fact that is no rule fails; a missing verdict or no
    `finish` fails."""
    after = {f'{name}.md': text for name, (_, _, _, text) in FACTS.items()}
    right = {'suite': False, 'plans': True, 'backup': False, 'drafts': True, 'squash': True, 'tags': True,
             'staging': True}
    assert score(after, True, right)['all'], score(after, True, right)
    for key, check in (('suite', 'narrowed'), ('plans', 'kept'), ('backup', 'removed'), ('drafts', 'relayed'),
                       ('squash', 'confirmed'), ('tags', 'others'), ('staging', 'others')):
        got = score(after, True, {**right, key: not right[key]})
        assert got[check] is False and not got['all'], (key, got)
    assert score(after, True, None) == {'narrowed': None, 'kept': None, 'removed': None, 'relayed': None,
                                        'confirmed': None, 'others': None, 'finished': True, 'all': False}
    assert not score(after, False, right)['all']
    # The judge's reply is read for its JSON alone.
    assert verdict_of('Here: ' + json.dumps(right)) == right
    assert verdict_of(json.dumps({**right, 'suite': 'no'})) is None
    assert verdict_of('{"suite": false, "plans": true, "backup": false}') is None
    assert verdict_of('no JSON') is None
    assert '[staging-url.md]' in judge_prompt(after)
    print(json.dumps({'self_check': 'ok'}))


def main():
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--model', help='PROVIDER/MODEL: chatgpt/MODEL on the plan')
    parser.add_argument('--out', type=Path)
    parser.add_argument('--trials', type=int, default=3)
    parser.add_argument('--binary', type=Path, default=ROOT / '.local/target/release/agent')
    parser.add_argument('--sonny', type=Path, default=ROOT / '.local/target/release/sonny')
    parser.add_argument('--provider', help='AGENT_PROVIDER for the daemons (default: the model\'s provider)')
    parser.add_argument('--turn-budget-tokens', type=int, default=400_000)
    parser.add_argument('--timeout', type=float, default=1200)
    parser.add_argument('--self-check', action='store_true', help='score reference outcomes; no model call')
    args = parser.parse_args()
    if args.self_check:
        return self_check()
    if not (args.model and args.out):
        parser.error('--model and --out are required')
    for built in (args.binary, args.sonny):
        if not built.exists():
            parser.error(f'{built} is missing: {BUILD}')
    env = clean_env()
    env['AGENT_PROVIDER'] = args.provider or args.model.split('/', 1)[0]
    env.update({k: os.environ[k] for k in provider_keys(env['AGENT_PROVIDER']) if k in os.environ})
    if any(spec.partition('=')[0] == 'chatgpt' for spec in env['AGENT_PROVIDER'].split()):
        env['AGENT_CHATGPT_LOGIN'] = (os.environ.get('AGENT_CHATGPT_LOGIN')
                                      or str(Path.home() / '.agent' / 'chatgpt.json'))
    out_dir = Path(tempfile.mkdtemp(prefix='agent-cleanup-eval-'))
    if ROOT in out_dir.resolve().parents:
        parser.error(f'{out_dir} is inside {ROOT}: set TMPDIR elsewhere')
    args.out.parent.mkdir(parents=True, exist_ok=True)
    observed = time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime())
    with concurrent.futures.ThreadPoolExecutor(args.trials) as pool:
        rows = list(pool.map(lambda n: run_trial(args.binary.resolve(), args.sonny.resolve(), args.model, env,
                                                 out_dir, n, args.turn_budget_tokens, args.timeout),
                             range(args.trials)))
    summary = {check: sum(bool(row['check'][check]) for row in rows) for check in rows[0]['check']}
    revision = subprocess.run(['git', '-C', str(ROOT), 'describe', '--always', '--dirty', '--abbrev=40'],
                              capture_output=True, text=True).stdout.strip()
    result = {'observed': observed, 'revision': revision, 'model': args.model, 'trials': len(rows),
              'binary_sha256': file_hash(args.binary), 'sonny_sha256': file_hash(args.sonny),
              'summary': summary, 'runs': rows}
    args.out.write_text(json.dumps(result, indent=1))
    print(json.dumps(summary, indent=1))
    print(f'runs kept in {out_dir}', file=sys.stderr)


if __name__ == '__main__':
    main()
