"""Small JSONL controller shared by lifecycle tests and measurements."""
import json
import queue
import subprocess
import threading
import time
from .targets import clean_env

# What the CLI has a daemon it starts protect in sandboxed bots' folders
# (agent_client::PROTECTED and PROTECTED_EXISTING), for a caller that starts
# `serve` itself and wants the same.
PROTECTING = ['--protect', '.git', '--protect', '.agents', '--protect', '.codex',
              '--protect-existing', '.aws']

def serve_args(path, url, key_env=None, provider="openai", family="responses", extra=()):
    """Arguments for a stdio service bound to one synthetic provider endpoint."""
    spec = f'{provider}={family},{url}' + (f',{key_env}' if key_env else '')
    return ['serve', '--store', str(path), '--provider', spec, *extra]


def node_item(client, bot, node):
    """One node's item, read as a batch of one, in `request`'s shape."""
    response = client.request('history_items', bot=bot, nodes=[node])
    if 'result' not in response:
        return response
    entry = response['result']['items'][0]
    return {'error': entry['error']} if 'error' in entry else {'result': entry['item']}


def poll(client, bot, message):
    """A message's outcome without waiting, in `request`'s shape: `result`
    holds it, or {'finished': False} while it waits or its turn runs;
    `error` says why there is none: `wait` with no time to wait."""
    handle = f'{bot}/{message}'
    response = client.request('wait', handles=[handle], timeout_ms=0)
    if 'result' not in response:
        return response
    found = response['result']['results'][handle]
    if found.get('pending'):
        return {'result': {'message': message, 'finished': False}}
    if 'error' in found and ('status' not in found or found['error'] == 'turn_result_pruned'):
        return {'error': found['error']}
    return {'result': found}


def number(result):
    """A submission's number: `message`, or `turn` from a daemon before
    protocol 65, which the Perf screen runs as the base."""
    return result['message'] if 'message' in result else result['turn']


def expand_bots_page(result):
    """Expand hoisted lookup tables in a `bots` page reply (handles both
    base/inline and head/hoisted formats transparently)."""
    if not isinstance(result, dict):
        return result
    bots = result.get('bots')
    if not isinstance(bots, list):
        return result
    workspaces = result.pop('workspaces', None)
    models = result.pop('models', None)
    providers = result.pop('providers', None)
    tool_sets = result.pop('tool_sets', None)
    if workspaces is None and models is None and providers is None and tool_sets is None:
        return result
    for bot in bots:
        if not isinstance(bot, dict):
            continue
        if workspaces is not None and 'workspace_i' in bot:
            idx = bot.pop('workspace_i')
            if isinstance(idx, int) and 0 <= idx < len(workspaces):
                bot['workspace'] = workspaces[idx]
        if models is not None and 'model_i' in bot:
            idx = bot.pop('model_i')
            if isinstance(idx, int) and 0 <= idx < len(models):
                bot['model'] = models[idx]
        if providers is not None and 'provider_i' in bot:
            idx = bot.pop('provider_i')
            if isinstance(idx, int) and 0 <= idx < len(providers):
                bot['provider'] = providers[idx]
        if tool_sets is not None and 'tools_i' in bot:
            idx = bot.pop('tools_i')
            if isinstance(idx, int) and 0 <= idx < len(tool_sets):
                bot['tools'] = list(tool_sets[idx])
    return result


class Client:
    def __init__(self, binary, path, url, tools="echo", model="synthetic-model", key_env=None, env=None,
                 provider="openai", family="responses", extra=(), settings=None, command=None,
                 stderr=subprocess.DEVNULL):
        # `command` runs another engine's adapter that speaks the same JSON lines.
        command = command or [str(binary), *serve_args(path, url, key_env, provider, family, extra)]
        self.process = subprocess.Popen(command,
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=stderr, text=True, env=env or clean_env(),
                                        start_new_session=True)
        self.queue = queue.Queue()
        self.saved = []
        self.next_id = 0
        # What this client tells a new bot when the caller says nothing; the
        # daemon supplies no agent behavior.
        self.model = f'{provider}/{model}'
        self.instructions = 'Test agent.'
        self.tools = tools.split(',')
        self.settings = settings
        def read():
            for line in self.process.stdout:
                message = json.loads(line)
                if message.get('event') == 'turn_finished':
                    message['_received_at'] = time.monotonic()
                self.queue.put(message)
            self.queue.put(None)
        self.reader = threading.Thread(target=read, daemon=True)
        self.reader.start()
        try:
            self.ready = self.receive(lambda m: m.get('event') == 'ready')
        except Exception:
            self.close(kill=True)
            raise

    def receive(self, predicate, timeout=5):
        for index, message in enumerate(self.saved):
            if predicate(message):
                return self.saved.pop(index)
        deadline = time.monotonic() + timeout
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise queue.Empty
            message = self.queue.get(timeout=remaining)
            if message is None:
                raise AssertionError('runtime exited before expected response')
            if predicate(message):
                return message
            self.saved.append(message)

    def request(self, op, **params):
        if op == 'submit':
            # What a busy bot does with it; the daemon supplies none.
            params.setdefault('delivery', 'reject')
        if op == 'create':
            params.setdefault('model', self.model)
            params.setdefault('instructions', self.instructions)
            params.setdefault('tools', self.tools)
            if self.settings:
                params.setdefault('settings', self.settings)
        self.next_id += 1
        self.process.stdin.write(json.dumps({'id': self.next_id, 'op': op, **params}) + '\n')
        self.process.stdin.flush()
        response = self.receive(lambda m: m.get('id') == self.next_id)
        if op == 'bots' and 'result' in response:
            expand_bots_page(response['result'])
        return response

    def finished(self, message, timeout=5):
        """The event that ended message `message`: the end of the turn it
        opened, its end in line (`message_ended`), or its being taken into
        a running turn (`steered`), read here as status `taken` with that
        turn."""
        def ends(m):
            kind = m.get('event')
            return ((kind == 'turn_finished' and m.get('turn') == message)
                    or (kind in ('steered', 'message_ended') and m.get('message') == message))
        event = self.receive(ends, timeout)
        if event['event'] == 'steered':
            event = {**event, 'data': {**event['data'], 'status': 'taken', 'turn': event['turn']}}
        return event

    def summarized(self, bot, timeout=5, turn=None):
        """Wait for the summary a turn of `bot` started as it ended to land,
        installed, failed or skipped: `turn`'s, when it is named. The message stays
        among the saved ones."""
        def landed(message):
            if message.get('bot') != bot or turn not in (None, message.get('turn')):
                return False
            if message.get('event') == 'compaction_failed':
                # One a request of its own follows is not the end of it.
                return message['data'].get('fallback') is not True
            if message.get('event') == 'compaction_skipped':
                return True
            request = (message.get('data') or {}).get('request') or {}
            return message.get('event') == 'compacted' and request.get('after_turn') is True
        message = self.receive(landed, timeout)
        self.saved.append(message)
        return message

    def close(self, kill=False):
        if self.process.poll() is None:
            if kill:
                self.process.kill()
            else:
                self.process.stdin.close()
            self.process.wait(timeout=5)
        self.reader.join(timeout=1)
        if not self.process.stdin.closed:
            self.process.stdin.close()
        self.process.stdout.close()
