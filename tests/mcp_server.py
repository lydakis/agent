"""A stand-in stdio MCP server for Sonny's tests: `echo`, `add` (with
structured output), `fail` (a tool error) and `slow`. Each start appends
its pid to $MCP_STARTS when that is set, and waits $MCP_START_MS before it
answers; calls are answered at once, each on a thread of its own, and each
call's tool name is appended to $MCP_CALLS when that is set, as it
arrives: what reached the server, whatever happens to the answer.

With $MCP_EVENTS set it offers the MCP events extension: `ci.failed`, polled,
whose events are the lines of the file $MCP_EVENTS names, the cursor how many
it read (each poll's params appended to $MCP_POLLS when set); and
`comment.created`, pushed, which takes a `document_id` and tells one comment
on it at once (`bad` is refused). A request of the extension that does not
say the client takes it is refused, as the extension says. With
$MCP_NO_TOOLS set too it offers events alone: no tools, and `tools/list`
refused. With $MCP_POLL_ERROR set its first poll fails with that code, once
for every file of events. With $MCP_HANG set it hangs once its stdin
closes, SIGTERM ignored, as a server that never ends unless killed. Each
request's method is appended to $MCP_SAID when that is set.

It speaks the protocols that open with `initialize`, and answers a method
it does not know, `server/discover` among them, with an empty result, as
some such servers do. $MCP_ERA makes it another kind of server:
`erring`, one that answers `server/discover` with an error; `silent`, one
that never answers it; `newer`, one of protocol 2026-07-28 alone, which
answers it with a discovery, refuses `initialize`, and refuses any request
not of that protocol with the error that says which it speaks; `later`, one
that answers `server/discover` with that error, naming only a protocol
Sonny does not speak; `older`, one that answers it with that error, naming
only protocols that open with `initialize`."""
import json
import os
import signal
import sys
import threading
import time

if os.environ.get('MCP_STARTS'):
    with open(os.environ['MCP_STARTS'], 'a') as f:
        f.write(f'{os.getpid()}\n')

time.sleep(int(os.environ.get('MCP_START_MS', '0')) / 1000)

TOOLS = [
    {'name': 'echo', 'description': 'Echo text back.',
     'inputSchema': {'type': 'object', 'properties': {'text': {'type': 'string'}}, 'required': ['text']},
     'annotations': {'readOnlyHint': True}},
    {'name': 'add', 'description': 'Add two numbers.',
     'inputSchema': {'type': 'object', 'properties': {'a': {'type': 'number'}, 'b': {'type': 'number'}},
                     'required': ['a', 'b']},
     'outputSchema': {'type': 'object', 'properties': {'sum': {'type': 'number'}}, 'required': ['sum']}},
    {'name': 'fail', 'description': 'Always fails.', 'inputSchema': {'type': 'object'}},
    {'name': 'slow', 'description': 'Sleeps for ms milliseconds, or until the file until names exists.',
     'inputSchema': {'type': 'object', 'properties': {'ms': {'type': 'number'}, 'until': {'type': 'string'}}}},
]


EVENTS = os.environ.get('MCP_EVENTS')
ERA = os.environ.get('MCP_ERA')
EXTENSION = 'io.modelcontextprotocol/events'
OFFERED = [
    {'name': 'ci.failed', 'description': 'A CI run failed.', 'delivery': ['poll'],
     'inputSchema': {'type': 'object', 'properties': {'repo': {'type': 'string'}}},
     'payloadSchema': {'type': 'object'}},
    {'name': 'comment.created', 'description': 'A comment on a document.', 'delivery': ['push', 'poll'],
     'inputSchema': {'type': 'object', 'properties': {'document_id': {'type': 'string'}},
                     'required': ['document_id']},
     'payloadSchema': {'type': 'object'}},
]

WRITING = threading.Lock()


def send(message):
    with WRITING:
        sys.stdout.write(json.dumps(message) + '\n')
        sys.stdout.flush()


def modern(params):
    """Whether a request's params say it is of protocol 2026-07-28."""
    return params.get('_meta', {}).get('io.modelcontextprotocol/protocolVersion') == '2026-07-28'


def result(name, arguments):
    if name == 'echo':
        return {'content': [{'type': 'text', 'text': arguments['text']}]}
    if name == 'add':
        total = arguments['a'] + arguments['b']
        return {'content': [{'type': 'text', 'text': str(total)}], 'structuredContent': {'sum': total}}
    if name == 'slow':
        time.sleep(arguments.get('ms', 0) / 1000)
        while arguments.get('until') and not os.path.exists(arguments['until']):
            time.sleep(0.01)
        return {'content': [{'type': 'text', 'text': 'slept'}]}
    return {'content': [{'type': 'text', 'text': 'it failed'}], 'isError': True}


for line in sys.stdin:
    message = json.loads(line)
    method, request = message.get('method'), message.get('id')
    if request is None:
        continue
    if os.environ.get('MCP_SAID'):
        with open(os.environ['MCP_SAID'], 'a') as f:
            f.write(f'{method}\n')
    capabilities = {} if os.environ.get('MCP_NO_TOOLS') else {'tools': {}}
    if EVENTS:
        capabilities['extensions'] = {EXTENSION: {}}
    supported = {'later': ['2099-01-01'], 'older': ['2025-11-25', '2025-06-18', '2025-03-26', '2024-11-05']}
    unsupported = {'code': -32022, 'message': 'Unsupported protocol version',
                   'data': {'supported': supported.get(ERA, ['2026-07-28'])}}
    if method == 'server/discover' and ERA == 'silent':
        continue
    if method == 'server/discover' and ERA == 'erring':
        send({'jsonrpc': '2.0', 'id': request, 'error': {'code': -32601, 'message': 'Method not found'}})
    elif method == 'server/discover' and ERA in ('later', 'older'):
        send({'jsonrpc': '2.0', 'id': request, 'error': unsupported})
    elif ERA == 'newer' and method == 'initialize':
        send({'jsonrpc': '2.0', 'id': request, 'error': {'code': -32601, 'message': 'Method not found'}})
    elif ERA == 'newer' and not modern(message.get('params') or {}):
        send({'jsonrpc': '2.0', 'id': request, 'error': unsupported})
    elif method == 'server/discover' and ERA == 'newer':
        send({'jsonrpc': '2.0', 'id': request, 'result': {
            'resultType': 'complete', 'supportedVersions': ['2026-07-28'], 'capabilities': capabilities,
            'serverInfo': {'name': 'test', 'version': '0'}, 'instructions': 'A test server.',
            'ttlMs': 0, 'cacheScope': 'private'}})
    elif method == 'initialize':
        send({'jsonrpc': '2.0', 'id': request, 'result': {
            'protocolVersion': message['params'].get('protocolVersion', '2025-06-18'),
            'capabilities': capabilities, 'serverInfo': {'name': 'test', 'version': '0'},
            'instructions': 'A test server.'}})
    elif EVENTS and method.startswith('events/'):
        params = message.get('params') or {}
        meta = params.get('_meta', {}).get('io.modelcontextprotocol/clientCapabilities', {})
        if EXTENSION not in meta.get('extensions', {}):
            send({'jsonrpc': '2.0', 'id': request, 'error': {'code': -32601, 'message': 'Method not found'}})
        elif method == 'events/poll' and os.environ.get('MCP_POLL_ERROR') and not os.path.exists(EVENTS + '.erred'):
            open(EVENTS + '.erred', 'w').close()
            code = int(os.environ['MCP_POLL_ERROR'])
            send({'jsonrpc': '2.0', 'id': request, 'error': {'code': code, 'message': 'it failed'}})
        elif method == 'events/list':
            send({'jsonrpc': '2.0', 'id': request, 'result': {'events': OFFERED}})
        elif method == 'events/poll':
            # Read before the poll is logged: a test that sees it logged
            # then writes an event knows the event comes after the poll.
            lines = open(EVENTS).read().splitlines() if os.path.exists(EVENTS) else []
            if os.environ.get('MCP_POLLS'):
                with open(os.environ['MCP_POLLS'], 'a') as f:
                    f.write(json.dumps({k: v for k, v in params.items() if k != '_meta'}) + '\n')
            # No cursor starts from now: nothing of the past.
            start = len(lines) if params.get('cursor') is None else int(params['cursor'])
            events = [{'name': params['name'], 'timestamp': '2026-11-23T03:00:00Z', **json.loads(line)}
                      for line in lines[start:]]
            send({'jsonrpc': '2.0', 'id': request, 'result': {
                'events': events, 'cursor': str(len(lines)), 'truncated': False, 'hasMore': False,
                'nextPollMs': 50}})
        elif method == 'events/stream':
            document = (params.get('arguments') or {}).get('document_id')
            if document == 'bad':
                send({'jsonrpc': '2.0', 'id': request, 'error': {'code': -32602, 'message': 'no such document'}})
                continue
            meta = {'io.modelcontextprotocol/subscriptionId': request}
            send({'jsonrpc': '2.0', 'method': 'notifications/events/active', 'params': {
                'cursor': 's0', 'truncated': False, 'heartbeatMs': 60000, '_meta': meta}})
            send({'jsonrpc': '2.0', 'method': 'notifications/events/event', 'params': {
                'eventId': f'c-{document}', 'name': 'comment.created', 'timestamp': '2026-11-23T03:00:00Z',
                'data': {'document_id': document, 'text': 'looks good'}, 'cursor': f's1-{document}',
                '_meta': meta}})
    elif method == 'tools/list' and os.environ.get('MCP_NO_TOOLS'):
        send({'jsonrpc': '2.0', 'id': request, 'error': {'code': -32601, 'message': 'Method not found'}})
    elif method == 'tools/list':
        send({'jsonrpc': '2.0', 'id': request, 'result': {'tools': TOOLS}})
    elif method == 'tools/call':
        # Each call on a thread of its own, so calls overlap.
        params = message['params']
        if os.environ.get('MCP_CALLS'):
            with open(os.environ['MCP_CALLS'], 'a') as f:
                f.write(f"{params['name']}\n")
        threading.Thread(target=lambda request=request, params=params: send(
            {'jsonrpc': '2.0', 'id': request, 'result': result(params['name'], params.get('arguments') or {})}),
            daemon=True).start()
    else:
        send({'jsonrpc': '2.0', 'id': request, 'result': {}})

if os.environ.get('MCP_HANG'):
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    while True:
        time.sleep(60)
