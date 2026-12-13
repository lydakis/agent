"""What the socket saw in sonny_screen's quiet window. No traffic of its own.

The Tap loop owns all frame counters. O is the original opening snapshot,
E the original end. D is the last reply to the requests in flight at O,
inclusive. This is NOT a fence on later work, delivery or live events.
"""
from collections import Counter, namedtuple
import json
import re
from time import monotonic_ns, thread_time_ns


# Bound the work on the forwarding loop. Large success replies have a
# canonical header (src/output.rs, response_frame). Don't copy their body.
DECODE = 16 << 10
MAX_PENDING = 4096
HEADER = re.compile(rb'\{"id":(0|[1-9][0-9]{0,19}),"result":')
OPS = frozenset('hello bots flagged inspect turns history_nodes history_items follow stats '
                'submit configure approvals wait relate relations'.split())
EVENTS = frozenset('ready starting follow_live follow_lagged pruned text_delta accepted queued '
                   'message_ended turn_finished turn_paced turn_waiting turn_resumed paused resumed'.split())


def ident(n):
    return type(n) is int and 0 <= n < 2**64


def scope(message):
    # Explicit scope if present, otherwise the marker or source, not
    # an inferred subscription. The daemon's all-bots marker is '*'.
    pattern = message.get('following', message.get('bot'))
    if pattern == '*.*':
        return 'fleet'
    if pattern in ('quiet.*', 'quiet.lead'):
        return 'own'
    return 'global' if pattern in (None, '*') else 'other'


class Connection:
    def __init__(self, start):
        self.start = start

    def request(self, request):
        q = self.start
        n, op = request.get('id'), request.get('op')
        key = (self, n)
        if not ident(n) or not isinstance(op, str):
            q.invalid.add('request')
        elif key in q.pending:
            q.invalid.add('duplicate')
        elif len(q.pending) >= MAX_PENDING:
            q.invalid.add('overflow')
        else:
            # A reused id gets a new entry, never membership in the old cohort.
            q.pending[key] = (q.opened is None, op if op in OPS else 'other')

    def closed(self):
        if any(link is self for link, _ in self.start.pending):
            self.start.invalid.add('closed_pending')

    def reply(self, line):
        q = self.start
        try:
            kind = self.classify(line)
        except (ValueError, RecursionError):
            q.invalid.add('frame')
            kind = 'unknown'
        if q.opened is not None:
            q.lines[kind] += 1
            q.sizes[kind] += len(line)
            # The Tap has already counted this line; include it in O:D.
            if q.remaining == 0 and q.drained is None:
                q.drained = q.snapshot()

    def classify(self, line):
        q = self.start
        if not line.endswith(b'\n'):
            raise ValueError
        if len(line) > DECODE:
            found = HEADER.match(line)
            if not found or not line.endswith(b'}\n'):
                raise ValueError
            q.prefix_only += 1
            n, outcome = int(found[1]), 'result'
        else:
            message = json.loads(line)
            if not isinstance(message, dict):
                raise ValueError
            if 'id' not in message:
                event = message.get('event')
                if not isinstance(event, str):
                    raise ValueError
                if event == 'related':
                    data = message.get('data')
                    ready = isinstance(data, dict) and data.get('kind') == 'sonny.margin.ready'
                    return 'event.' + scope(message) + ('.related.margin_ready' if ready else '.related')
                return 'event.' + scope(message) + '.' + (event if event in EVENTS else 'other')
            if ('error' in message) == ('result' in message):
                raise ValueError
            n = message['id']
            outcome = 'error' if 'error' in message else 'result'
        pair = q.pending.pop((self, n), None) if ident(n) else None
        if pair is None:
            q.invalid.add('unmatched')
            return 'unknown'
        earlier, op = pair
        if earlier and q.opened is not None:
            q.remaining -= 1
        return ('earlier' if earlier else 'new') + '.' + outcome + '.' + op


Mark = namedtuple('Mark', 'at requests sent read frames lines sizes')


def interval(a, b):
    elapsed, size = b.at - a.at, b.read - a.read
    lines, sizes = b.lines - a.lines, b.sizes - a.sizes
    return dict(elapsed_ns=elapsed, requests=b.requests - a.requests,
                sent=b.sent - a.sent, bytes=size, lines=b.frames - a.frames,
                read_kib_per_s=round(size * 1e9 / 1024 / elapsed, 3) if elapsed else None,
                by_kind={k: dict(lines=lines[k], bytes=sizes[k]) for k in sorted(lines)})


class Quiet:
    def __init__(self, tap, clock=monotonic_ns):
        self.tap, self.clock = tap, clock
        self.pending, self.invalid = {}, set()
        self.lines, self.sizes = Counter(), Counter()
        self.opened = self.drained = self.ended = None
        self.prefix_only = self.hook_ns = self.max_hook_ns = self.cpu_ns = 0
        self.marks = {}
        self.batches, self.total = [], Counter()

    def connection(self):
        return Connection(self)

    def timed(self, action, *args):
        began = monotonic_ns()
        cpu = thread_time_ns()
        action(*args)
        self.cpu_ns += thread_time_ns() - cpu
        elapsed = monotonic_ns() - began
        self.hook_ns += elapsed
        self.max_hook_ns = max(self.max_hook_ns, elapsed)

    def snapshot(self):
        t = self.tap
        return Mark(self.clock(), sum(t.ops.values()), t.sent, t.read, t.lines,
                    self.lines.copy(), self.sizes.copy())

    def begin(self, skew=0):
        self.marks['begin'] = skew
        self.opened = self.snapshot()
        self.initial = self.remaining = len(self.pending)
        if not self.initial:
            self.drained = self.opened

    def end(self, skew=0):
        self.marks['end'] = skew
        self.ended = self.snapshot()

    def batch(self, start, end, offered, accepted, idle):
        # Main thread only. Never infer an individual turn's end from a
        # page of bots. Retain all totals even if the split is unavailable.
        counts = dict(offered=offered, accepted=accepted, rejected=offered - accepted,
                      past_idle_poll=accepted if idle else 0, timeouts=int(not idle))
        self.total.update(counts)
        if self.batches is None:
            return
        if len(self.batches) < 1024:
            self.batches.append((start, end, counts))
        else:
            self.batches = None

    def work(self, drain):
        total = {'total': dict(self.total)}
        if self.batches is None:
            return dict(total, split_unavailable='capacity')
        if not self.batches or drain is None:
            return total
        bins = {k: Counter() for k in ('before', 'crossing', 'after')}
        for start, end, counts in self.batches:
            key = 'before' if end < drain else 'after' if drain < start else 'crossing'
            bins[key].update(counts)
        start, end = self.batches[0][0], self.batches[-1][1]
        return dict(total, **bins, batch_span_ns=end - start,
                    batch_span_after_ns=max(0, end - max(start, drain)))

    def report(self):
        original = interval(self.opened, self.ended)
        first = interval(self.opened, self.drained) if self.drained else None
        last = interval(self.drained, self.ended) if self.drained else None
        for sample in (original, first, last):
            if sample is not None:
                for key in ('bytes', 'lines'):
                    if sum(p[key] for p in sample['by_kind'].values()) != sample[key]:
                        self.invalid.add('counter_mismatch')
        if self.remaining:
            self.invalid.add('pending')
        if not self.drained or self.drained.at >= self.ended.at:
            self.invalid.add('no_tail')
        d = None if self.invalid else self.drained
        return dict(original=original, invalid=sorted(self.invalid),
                    prefix_only=self.prefix_only, pending_open=self.initial,
                    pending_close=dict(earlier=self.remaining, new=len(self.pending) - self.remaining),
                    censored_ns=original['elapsed_ns'] if self.remaining else None,
                    to_drain=first if d else None,
                    after_drain=last if d else None,
                    fraction_after=(self.ended.at - d.at) / original['elapsed_ns'] if d else None,
                    work=self.work(d.at if d else None), hook_wall_ns=self.hook_ns,
                    hook_cpu_ns=self.cpu_ns, max_hook_wall_ns=self.max_hook_ns, barrier_ns=self.marks)
