"""PTY evidence at Sonny's synchronized updates, not substring matches on chunks."""
import os
import select
import termios
import threading
import time
from collections import deque
from dataclasses import dataclass

from .sonny_screen import Screen

BEGIN, END = b'\x1b[?2026h', b'\x1b[?2026l'
clock = time.monotonic_ns


class Updates:
    """Rejoin split markers, retain all control bytes and date the first
    byte of the opening marker, even across reads."""
    def __init__(self):
        self.data = b''
        self.parts = deque()

    def push(self, chunk, at):
        self.data += chunk
        self.parts.append((len(chunk), at))
        while END in self.data:
            update, self.data = self.data.split(END, 1)
            if update.count(BEGIN) != 1:
                raise ValueError('missing or nested synchronized update')
            begin = update.index(BEGIN)
            remaining = len(update) + len(END)
            while remaining:
                length, stamp = self.parts.popleft()
                if 0 <= begin < length:
                    opened = stamp
                begin -= length
                if length > remaining:
                    self.parts.appendleft((length - remaining, stamp))
                remaining -= min(remaining, length)
            yield opened, update + END
        if len(self.data) > 2 ** 20:
            raise ValueError('unterminated synchronized update')


@dataclass(frozen=True)
class Frame:
    number: int
    opened: int
    received: int
    decoded: int
    lines: tuple
    reversed: tuple


def measure(action, frame):
    began, written = action
    if not began <= written < frame.opened <= frame.received <= frame.decoded:
        raise ValueError('ambiguous or stale frame')
    return dict(start_ns=began, written_ns=written, frame=frame.number, opened_ns=frame.opened,
                received_ns=frame.received, decoded_ns=frame.decoded, ms=(frame.received - began) / 1e6)


class Window(Screen):
    """Read and write serialized at the PTY. Never reset the emulator,
    count local echo, or let an earlier partial frame satisfy a later key."""
    def __init__(self, fleet, project, sock=None):
        self.changed = threading.Condition()
        self.frames = deque(maxlen=256)
        self.failed = None
        self.stopping = False
        argv = [str(fleet.sonny), '--store', str(fleet.store), '--socket', str(sock or fleet.sock),
                '--agent', f'p{project}.lead', '--no-sound', '--no-layout']
        super().__init__(argv, fleet.env, str(fleet.folders[project]), columns=150, rows=40)

    def drain(self):
        updates = Updates()
        n = 0
        try:
            while not self.stopping:
                if not select.select([self.fd], [], [], .1)[0]:
                    continue
                with self.changed:
                    if self.stopping:
                        return
                    chunk = os.read(self.fd, 65536)
                    received = clock()
                    if not chunk:
                        raise EOFError('window exited')
                    for query, answer in ((b'\x1b[c', b'\x1b[?62;22c'), (b'\x1b[6n', b'\x1b[1;1R')):
                        if query in updates.data[1-len(query):] + chunk:
                            os.write(self.fd, answer)
                    for opened, update in updates.push(chunk, received):
                        self.stream.feed(update)
                        decoded = clock()
                        lines = tuple(self.screen.display)
                        selected = tuple(lines[y] for y, row in self.screen.buffer.items()
                                         if any(cell.reverse for cell in row.values()))
                        n += 1
                        self.frames.append(Frame(n, opened, received, decoded, lines, selected))
                    self.changed.notify_all()
        except Exception as error:
            with self.changed:
                self.failed = error
                self.changed.notify_all()

    def current(self):
        if self.failed:
            raise self.failed
        return self.frames[-1] if self.frames else None

    def wait_for(self, predicate, after=0, timeout=30):
        until = time.monotonic() + timeout
        with self.changed:
            while True:
                self.current()
                for frame in self.frames:
                    if frame.number <= after:
                        continue
                    if frame.number != after + 1:
                        raise ValueError('lost terminal frames')
                    if predicate(frame):
                        return frame
                    after = frame.number
                left = until - time.monotonic()
                if left <= 0:
                    raise TimeoutError(f'no matching update after frame {after}')
                self.changed.wait(left)

    def write_key(self, key, predicate):
        with self.changed:
            # Anything already queued for the drain belongs to the old
            # screen, even if it hasn't been decoded yet.
            deadline = time.monotonic() + 2
            while select.select([self.fd], [], [], 0)[0]:
                self.current()
                if time.monotonic() >= deadline:
                    raise TimeoutError('no clean PTY input boundary')
                self.changed.wait(.02)
            previous = self.current()
            if not previous or predicate(previous):
                raise ValueError('missing starting frame or target already visible')
            if termios.tcgetattr(self.fd)[3] & termios.ECHO:
                raise ValueError('local echo enabled')
            began = clock()
            if os.write(self.fd, key) != len(key):
                raise IOError('short PTY write')
            return previous.number, (began, clock())

    def press(self, key, predicate):
        after, action = self.write_key(key, predicate)
        return measure(action, self.wait_for(predicate, after))

    def close(self):
        with self.changed:
            self.stopping = True
        super().close()
