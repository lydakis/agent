"""A sandboxed command's own call of one of its bot's declared tools, as
any client may make one: through the connection its sandbox's broker hands
it on `AGENT_SOCKET_FD`, bound to the call that launched it.

    command_call.py TOOL ARGUMENTS_JSON [--stall SECONDS]

Prints each `call_output` line as it comes, then exits 0 when the call's
answer did not fail, 1 when it did, and 2 with the daemon's error on
stderr when the call was refused or ended. `--stall` stops reading the
connection after asking, as a command whose reader stopped draining."""
import json
import os
import socket
import sys
import time


def connect():
    broker = socket.socket(fileno=os.dup(int(os.environ['AGENT_SOCKET_FD'])))
    broker.send(b'\0')
    _, fds, _, _ = socket.recv_fds(broker, 1, 1)
    broker.send(b'\x01')  # held: the daemon may let its copy go
    return socket.socket(fileno=fds[0])


def main(args):
    tool, arguments = args[0], json.loads(args[1])
    stall = float(args[3]) if len(args) > 3 and args[2] == '--stall' else None
    connection = connect()
    lines = connection.makefile('rwb')
    json.loads(lines.readline())
    lines.write(json.dumps({'id': 1, 'op': 'call', 'tool': tool, 'arguments': arguments}).encode() + b'\n')
    lines.flush()
    if stall:
        time.sleep(stall)
    for line in lines:
        message = json.loads(line)
        if message.get('event') == 'call_output':
            print(message['text'], flush=True)
        elif message.get('id') == 1:
            if 'error' in message:
                print(json.dumps(message), file=sys.stderr, flush=True)
                return 2
            return 1 if message['result']['failed'] else 0
    return 3


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
