"""Optional diagnostics on the counted startup. No new requests or waits.

Only the existing tap thread records observations, through the existing
final snapshot. A missing association means unknown, never zero work.
"""
from collections import Counter
import json
from time import monotonic, monotonic_ns, thread_time_ns

from bench.quiet_window import DECODE, HEADER, ident


class Trace:
    # A fixed diagnostic budget, not a limit on the gate, pages or traffic.
    # The fixture usually makes about 50 requests total in a measured start.
    LIMIT = 128

    def __init__(self):
        self.clock = monotonic
        self.later = False
        self.projects = set()
        self.reads = []
        self.answers = Counter()
        self.last_named = {}
        self.after_idle_lead = Counter()
        self.origins = Counter()
        self.targets = set()
        self.pending = {}
        self.submitted = self.arrival = self.turn = None
        self.ends = {}
        self.unknown = set()
        self.requests = 0
        self.calls = self.wall_ns = self.max_ns = self.cpu_ns = 0

    def timed(self, observe, *args):
        # Request JSON already decoded by Tap. Like the terminal's chunk
        # stamp, at is monotonic seconds, not daemon or wall-clock time.
        began = monotonic_ns()
        cpu = thread_time_ns()
        observe(self.clock(), *args)
        self.cpu_ns += thread_time_ns() - cpu
        elapsed = monotonic_ns() - began
        self.calls += 1
        self.wall_ns += elapsed
        self.max_ns = max(self.max_ns, elapsed)

    def original(self, _queue_ns):
        # Inside Tap.observe's callback, in the same tick as its counts.
        self.later = True

    def request(self, at, link, request, kind):
        self.requests += 1
        if self.requests > self.LIMIT:
            self.unknown.add('capacity')
            return
        op = request.get('op')
        if op == 'follow' and request.get('bot') == 'p0.*':
            self.projects.add(link)
        n = request.get('id')
        if ident(n) and (link, n) in self.pending:
            del self.pending[link, n]
            self.unknown.add('duplicate')
            return
        if op == 'submit':
            origin = request.get('origin')
            if not isinstance(origin, str):
                self.unknown.add('origin')
                label = 'unknown'
            else:
                label = origin[6:] if origin in ('sonny.start', 'sonny.upgrade', 'sonny.restore') else 'other'
            self.origins[label] += 1
            if self.submitted is not None or request.get('bot') != 'p0.lead':
                self.unknown.add('submit')
                return
            kind = 'submit'
            self.submitted, self.arrival = link, at
        elif kind in ('project', 'names'):
            if kind == 'project':
                if request.get('active'):
                    kind = 'active'
                elif request.get('open'):
                    kind = 'open'
                elif 'turn_since_ms' in request:
                    kind = 'recent'
                else:
                    kind = 'all'
            page = kind + ('_more' if request.get('after') is not None else '')
            self.reads.append((link, page, self.later, at))
            if kind not in ('active', 'names'):
                return
        else:
            return
        if ident(n):
            self.targets.add(link)
            # Wire order only. This says nothing about which application
            # task issued either request, or which agents were running.
            after = kind == 'active' and self.last_named.pop(link, None) == 'lead_idle'
            self.pending[link, n] = (kind, after)
        else:
            self.unknown.add('id')

    def reply(self, at, link, line):
        if link not in self.targets or (not self.pending and link is not self.submitted):
            return
        if not line.endswith(b'\n'):
            self.unknown.add('frame')
            return
        if len(line) > DECODE:
            # Do not decode large histories or whole-project pages. A
            # canonical success prefix suffices to retire an oversized
            # answer, not to say whether it returned any rows.
            header = HEADER.match(line)
            match = self.pending.pop((link, int(header[1])), None) if header else None
            if not header or match:
                self.unknown.add('oversize')
            if match and match[0] == 'names':
                self.last_named.pop(link, None)
            return
        try:
            message = json.loads(line)
        except (ValueError, RecursionError):
            message = None
        if not isinstance(message, dict):
            self.unknown.add('frame')
            return
        if 'id' not in message:
            if (link is self.submitted and message.get('event') == 'turn_finished'
                    and message.get('bot') == 'p0.lead' and ident(message.get('turn'))):
                # The event can win the race against the submit reply.
                if len(self.ends) < self.LIMIT:
                    self.ends.setdefault(message['turn'], at)
                else:
                    self.unknown.add('capacity')
            return
        n = message['id']
        match = self.pending.pop((link, n), None) if ident(n) else None
        if not match:
            return
        kind, after = match
        result = message.get('result')
        if kind == 'names':
            self.last_named.pop(link, None)
        if 'error' in message or not isinstance(result, dict):
            self.unknown.add('result')
        elif kind == 'submit':
            if (result.get('bot') == 'p0.lead' and ident(result.get('turn'))
                    and result.get('duplicate') is False):
                self.turn = result['turn']
            else:
                self.unknown.add('turn')
        elif not isinstance(rows := result.get('bots'), list):
            self.unknown.add('rows')
        else:
            outcome = 'nonempty' if rows else 'empty'
            if (kind == 'names' and len(rows) == 1 and isinstance(rows[0], dict)
                    and rows[0].get('name') == 'p0.lead' and 'running_turn' in rows[0]):
                running = rows[0]['running_turn']
                if running is None:
                    outcome = 'lead_idle'
                elif ident(running):
                    outcome = 'lead_running'
                else:
                    self.unknown.add('rows')
            self.answers[kind + '.' + outcome] += 1
            if kind == 'names':
                self.last_named[link] = outcome
            if after:
                self.after_idle_lead[outcome] += 1

    def report(self, idle):
        # Once detached from the tap. Classify by observed subscriptions,
        # not a guess at the code path or the order of connections.
        unknown = self.unknown.copy()
        if self.pending:
            unknown.add('pending')
        reads = {}
        for link, page, later, at in self.reads:
            role = 'project' if link in self.projects else 'unknown'
            if link.started:
                role = 'mixed' if link in self.projects else 'seed'
            if role in ('mixed', 'unknown'):
                unknown.add('role')
            bins = reads.setdefault(role + '.' + page, [0, 0, 0, 0])
            bins[int(later)] += 1
            bins[2 + int(at >= idle)] += 1

        def relative(at):
            if at is None:
                return 'unknown'
            return 'before_idle' if at < idle else 'after_idle' if at > idle else 'same_tick'

        one = sum(self.origins.values()) == 1 and not unknown.intersection(('capacity', 'duplicate', 'submit'))
        arrival = relative(self.arrival if one else None)
        finish = relative(self.ends.get(self.turn) if one else None)
        if finish == 'unknown':
            unknown.add('finish')
        if arrival == 'after_idle':
            order = 'pre_submit'
        elif arrival == 'before_idle' and finish == 'before_idle':
            order = 'post_terminal'
        elif arrival == 'before_idle' and finish == 'after_idle':
            order = 'between'
        else:
            order = 'unknown'
        hooks = dict(calls=self.calls, wall_ns=self.wall_ns, max_ns=self.max_ns, cpu_ns=self.cpu_ns)
        return dict(reads=reads, answers=dict(self.answers), submit=dict(self.origins),
                    active_after_idle_lead=dict(self.after_idle_lead), hooks=hooks,
                    arrival=arrival, finish=finish, idle=order, unknown=sorted(unknown))
