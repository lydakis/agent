#!/usr/bin/env python3
"""A stand-in `sonny-voice session` for benches and pictures: it speaks the
window side of the helper interface (a big-endian u32 length, then one
JSON object tagged by `type`, over stdin and stdout) and holds no audio
and no model.

On `start` it says `connecting`, then `listening`. With VOICE_EVERY
seconds it then says `speaking` and `listening` by turns, that often, as
a voice that keeps talking would. With VOICE_SCRIPT (a JSON list) it says
each frame there in order once started, a number in the list waiting
that many seconds. Every frame the window sends is appended to VOICE_LOG
when it is set. `stop` or the end of stdin ends it, `stop` with
`ended{stopped}`.

    ln -s "$PWD/bench/voice_helper.py" DIR/sonny-voice && PATH=DIR:$PATH sonny
"""
import json
import os
import struct
import sys
import threading
import time

out = sys.stdout.buffer
lock = threading.Lock()


def say(frame):
    body = json.dumps(frame).encode()
    with lock:
        out.write(struct.pack('>I', len(body)) + body)
        out.flush()


def heard():
    stdin = sys.stdin.buffer
    while True:
        head = stdin.read(4)
        if len(head) < 4:
            return None
        body = stdin.read(struct.unpack('>I', head)[0])
        yield json.loads(body)


def talk():
    script = json.loads(os.environ.get('VOICE_SCRIPT', '[]'))
    for step in script:
        if isinstance(step, (int, float)):
            time.sleep(step)
        else:
            say(step)
    every = float(os.environ.get('VOICE_EVERY', '0'))
    speaking = False
    while every:
        time.sleep(every)
        speaking = not speaking
        say({'type': 'state', 'state': 'speaking' if speaking else 'listening'})


def main():
    if sys.argv[1:] != ['session']:
        sys.exit('usage: sonny-voice session')
    log = os.environ.get('VOICE_LOG')
    for frame in heard():
        if log:
            with open(log, 'a') as file:
                file.write(json.dumps(frame) + '\n')
        kind = frame.get('type')
        if kind == 'start':
            say({'type': 'state', 'state': 'connecting'})
            say({'type': 'state', 'state': 'listening'})
            threading.Thread(target=talk, daemon=True).start()
        elif kind == 'mute':
            say({'type': 'state', 'state': 'muted' if frame.get('on') else 'listening'})
        elif kind == 'stop':
            say({'type': 'ended', 'reason': 'stopped'})
            return


if __name__ == '__main__':
    main()
