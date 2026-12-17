#!/usr/bin/env python3
"""Bench: how should compaction summarize a round too big for one summary request?

One synthetic turn: the person asks the agent to find every error in the
nightly import; the agent calls `shell` 28 times in one round; most answers
are small logs, a few are bigger than a whole summary request. Error lines
(the planted facts) sit in every answer: in the big ones at the start, the
middle and the end. A previous summary with facts of its own comes first.

Each option sends the requests the daemon would send, and the final summary
is scored by how many planted facts it keeps (shard name and error code both
present). Calls, tokens and time are counted too.

Options:
  all      one request with everything, when it fits the model's window:
           the best a summary can do
  digest   each oversized answer is digested on its own first (in pieces
           when bigger than a request), then one normal summary with the
           digests in place of those answers
  running  the round is read over several summary requests, each merging
           the next answers into a running summary
  stubs    every large answer as its stub: first and last 256 bytes
  skip     the round left unread, as today's fallback does

Standard library only. OpenAI Responses API: OPENAI_API_KEY, optional
OPENAI_BASE_URL. --fake runs a stand-in model that copies error lines it
sees, to check the plumbing for free.
"""
import argparse
import concurrent.futures
import json
import os
import random
import re
import statistics
import sys
import time
import urllib.error
import urllib.request

# Sonny's compaction instructions (client/src/policy.rs), verbatim.
INSTRUCTIONS = (
    "You are summarizing the earlier part of an agent's conversation so the agent can continue "
    "with the summary in place of those turns. Any earlier summary is given first; merge it with the new turns, do not restart. "
    "Write, in order: the goal; every rule, constraint, or preference the user stated, verbatim where wording matters; "
    "what is done, in progress, and blocked; key decisions and why; files read or changed; open questions; next steps. "
    "Keep exact names, paths, commands, values, and error text. "
    "Mark each decision as the user's (quote their words and give when they said them), an agent's plan the user has not agreed to, or your inference. "
    "Give each statement of current state the time it was last checked. "
    "For each open item, keep the id or source that would close it. "
    "End with a list of what is not verified, for the agent to check before relying on it. "
    "Omit chatter, repeated tool output, and anything superseded. "
    "Reply with the summary only."
)
# What a digest request asks, beside the same instructions.
DIGEST_ASK = (
    "[digest request] The tool answer above is too large to summarize with the rest of its turn. "
    "Write a digest of it that the summary will use in place of the answer, following your instructions: "
    "keep exact names, paths, commands, values, and error text; omit routine and repeated output. "
    "Reply with the digest only, within {chars} characters."
)
SUMMARY_ASK = (
    "[compaction request] Write the summary of the conversation above now, following your instructions. "
    "Keep the summary within {chars} characters."
)
RUNNING_ASK = (
    "[compaction request] This round's answers are read over several requests. Write the summary of the "
    "conversation so far now, merging the summary so far with the answers above, following your instructions. "
    "More answers from this round follow. Keep the summary within {chars} characters."
)
UNREAD = "[not shown: the rest of this turn, larger than a summary request can take]"
STUB_EXCERPT = 256
ELISION_MIN_SAVING = 1024
CALLS = 28

ADJ = "amber brisk cobalt dusty ember fallow gilded hollow indigo jade kelp lunar mossy nimble ochre pale quartz russet sable tidal umber velvet woven xeric yonder zesty".split()
ANIMALS = "auk bison civet dingo egret ferret gecko heron ibis jackal kudu lemur marten newt ocelot puffin quail raven stoat tapir urial vole wombat yak zebu".split()
ERRORS = [
    "checksum mismatch on shard '{s}' (code {c})",
    "lease lost for shard '{s}' while committing (code {c})",
    "schema drift in shard '{s}': column count changed (code {c})",
    "timeout fetching manifest for shard '{s}' (code {c})",
    "duplicate primary key in shard '{s}' (code {c})",
]


# --- scenario -----------------------------------------------------------------


class Scenario:
    def __init__(self, seed, big_sizes, small_range):
        rng = random.Random(seed)
        used = set()

        def token():
            while True:
                s = f"{rng.choice(ADJ)}-{rng.choice(ANIMALS)}-{rng.randrange(10, 100)}"
                c = f"{rng.choice('ABCDEFGHJKLMNPQRSTUVWXYZ')}{rng.choice('ABCDEFGHJKLMNPQRSTUVWXYZ')}-{rng.randrange(1000, 10000)}"
                if s not in used and c not in used:
                    used.update((s, c))
                    return s, c

        self.facts = []  # (category, shard, code)
        group, _ = token()
        self.facts.append(("prompt", group, group))
        self.prompt = (
            "The nightly import failed again. Go through every import log below and report each error "
            "with its shard name and error code, so we can fix them one by one. "
            f"Rule: never run purge against shard group '{group}' without asking me first."
        )
        prev = []
        for i in range(4):
            s, c = token()
            self.facts.append(("previous", s, c))
            prev.append(f"- Earlier run (checked 2026-12-15 02:{10 + i}Z): shard '{s}' failed with code {c}; still open.")
        self.previous = (
            "Goal: keep the nightly import healthy.\n"
            "Rules: the user said on 2026-12-14 \"don't touch the ledger tables\".\n"
            "Open errors from earlier runs:\n" + "\n".join(prev) + "\n"
            "Next steps: check tonight's logs for the same shards.\n"
        )
        self.output = "I'll read all of tonight's import logs at once."
        names = [f"stage_{rng.choice(ADJ)}_{i:02d}" for i in range(CALLS)]
        self.calls = [
            {"call_id": f"call_{i:02d}", "name": "shell", "arguments": json.dumps({"command": f"cat /var/log/import/{n}.log"})}
            for i, n in enumerate(names)
        ]
        bigs = set(rng.sample(range(CALLS), len(big_sizes)))
        sizes = iter(big_sizes)
        self.results = []
        for i, name in enumerate(names):
            if i in bigs:
                size = next(sizes)
                spots = {"start": [0.03], "middle": [0.3, 0.5, 0.7], "end": [0.97]}
            else:
                size = rng.randrange(*small_range)
                spots = {"small": [rng.random()]}
            placed = []
            for category, positions in spots.items():
                for p in positions:
                    s, c = token()
                    self.facts.append((category, s, c))
                    placed.append((p, s, c))
            self.results.append(log(rng, name, size, sorted(placed)))

    def score(self, summary):
        text = summary.lower()
        hit = {}
        for category, s, c in self.facts:
            ok = s.lower() in text and c.lower() in text
            hit.setdefault(category, []).append(ok)
        return hit


def log(rng, stage, size, placed):
    """Log lines of about `size` bytes with an ERROR line at each placed fraction."""
    lines, total, minute = [], 0, 0
    placed = list(placed)
    while total < size:
        minute += 1
        stamp = f"2026-12-16T{2 + minute // 3600:02d}:{minute // 60 % 60:02d}:{minute % 60:02d}Z"
        if placed and total >= placed[0][0] * size:
            _, s, c = placed.pop(0)
            line = f"{stamp} ERROR import::{stage}: " + rng.choice(ERRORS).format(s=s, c=c)
        elif rng.random() < 0.04:
            line = f"{stamp} WARN  import::{stage}: slow batch {rng.randrange(1, 9999)} ({rng.randrange(900, 4000)} ms)"
        else:
            line = (
                f"{stamp} INFO  import::{stage}: shard {rng.choice(ADJ)}-{rng.choice(ANIMALS)}-{rng.randrange(10, 100)} "
                f"batch {rng.randrange(1, 9999)} ok ({rng.randrange(100, 5000)} rows, {rng.randrange(5, 900)} ms)"
            )
        lines.append(line)
        total += len(line) + 1
    for _, s, c in placed:  # any spot the loop ended before
        lines.append(f"2026-12-16T09:59:59Z ERROR import::{stage}: " + rng.choice(ERRORS).format(s=s, c=c))
    return "\n".join(lines) + "\n"


# --- items --------------------------------------------------------------------


def user(text):
    return {"role": "user", "content": [{"type": "input_text", "text": text}]}


def assistant(text):
    return {"role": "assistant", "content": [{"type": "output_text", "text": text}]}


def call(c):
    return {"type": "function_call", **c}


def result(call_id, output):
    return {"type": "function_call_output", "call_id": call_id, "output": output}


def size(items):
    return sum(len(json.dumps(i)) + 1 for i in items)


def stub(output, node):
    if len(output) < ELISION_MIN_SAVING + 2 * STUB_EXCERPT:
        return None
    text = (
        f"[tool result elided from this request: {len(output)} bytes, retained in full. The read tool returns it "
        f"with artifact \"result/{node}\". Its first and last bytes:]\n{output[:STUB_EXCERPT]}\n[...]\n{output[-STUB_EXCERPT:]}"
    )
    return text if len(text) + ELISION_MIN_SAVING <= len(output) else None


# --- model ----------------------------------------------------------------------


class Model:
    def __init__(self, args):
        self.args = args
        self.calls = 0
        self.input_tokens = 0
        self.cached_tokens = 0
        self.output_tokens = 0

    def ask(self, items, chars):
        self.calls += 1
        if self.args.fake:
            return self.fake(items, chars)
        body = {
            "model": self.args.model,
            "instructions": INSTRUCTIONS,
            "input": items,
            "tools": [{"type": "function", "name": "shell", "description": "Run a command.", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}, "required": ["command"]}}],
            "tool_choice": "none",
            "store": False,
            "max_output_tokens": self.args.max_output_tokens,
        }
        if self.args.reasoning:
            body["reasoning"] = {"effort": self.args.reasoning}
        base = os.environ.get("OPENAI_BASE_URL", "https://api.openai.com/v1").rstrip("/")
        data = json.dumps(body).encode()
        for attempt in range(6):
            request = urllib.request.Request(
                f"{base}/responses", data=data,
                headers={"Authorization": f"Bearer {os.environ['OPENAI_API_KEY']}", "Content-Type": "application/json"},
            )
            try:
                with urllib.request.urlopen(request, timeout=900) as response:
                    reply = json.load(response)
                break
            except urllib.error.HTTPError as e:
                detail = e.read().decode(errors="replace")[:500]
                if e.code in (429, 500, 502, 503, 504) and attempt < 5:
                    time.sleep(2 ** attempt * 5)
                    continue
                raise RuntimeError(f"HTTP {e.code}: {detail}") from None
            except (urllib.error.URLError, TimeoutError):
                if attempt < 5:
                    time.sleep(2 ** attempt * 5)
                    continue
                raise
        usage = reply.get("usage") or {}
        self.input_tokens += usage.get("input_tokens", 0)
        self.cached_tokens += (usage.get("input_tokens_details") or {}).get("cached_tokens", 0)
        self.output_tokens += usage.get("output_tokens", 0)
        texts = [
            part.get("text", "")
            for item in reply.get("output", [])
            if item.get("type") == "message"
            for part in item.get("content", [])
            if part.get("type") == "output_text"
        ]
        if reply.get("status") == "incomplete":
            print(f"    note: incomplete reply ({reply.get('incomplete_details')})", file=sys.stderr)
        return "".join(texts)

    def fake(self, items, chars):
        """Copies every error line and earlier-run line it sees, up to the limit."""
        text = json.dumps(items)
        self.input_tokens += len(text) // 4
        text = "\n".join(
            [i.get("output", "") for i in items] + [part["text"] for i in items for part in i.get("content", [])]
        )
        keep = re.findall(r"ERROR import::[^\n]*?\(code [A-Z]{2}-\d{4}\)", text)
        keep += re.findall(r"shard '[a-z]+-[a-z]+-\d+' failed with code [A-Z]{2}-\d{4}", text)
        keep += re.findall(r"shard group '[a-z]+-[a-z]+-\d+'", text)
        out = "\n".join(dict.fromkeys(keep))[:chars]
        self.output_tokens += len(out) // 4
        return out


# --- options ------------------------------------------------------------------


def head(sc, previous=True):
    items = [user(f"[previous summary, to merge with the turns below]\n{sc.previous}")] if previous else []
    return items + [user(sc.prompt), assistant(sc.output)]


def round_items(sc, outputs):
    return [call(c) for c in sc.calls] + [result(c["call_id"], o) for c, o in zip(sc.calls, outputs)]


def option_all(sc, model, args):
    items = head(sc) + round_items(sc, sc.results) + [user(SUMMARY_ASK.format(chars=args.summary_chars))]
    if size(items) / args.bytes_per_token > args.window_tokens:
        return None, "larger than the model's window"
    return model.ask(items, args.summary_chars), ""


def option_skip(sc, model, args):
    items = head(sc) + [user(UNREAD), user(SUMMARY_ASK.format(chars=args.summary_chars))]
    return model.ask(items, args.summary_chars), ""


def option_stubs(sc, model, args):
    outputs = [stub(o, 1000 + i) or o for i, o in enumerate(sc.results)]
    items = head(sc) + round_items(sc, outputs) + [user(SUMMARY_ASK.format(chars=args.summary_chars))]
    if size(items) > args.room:
        return option_skip(sc, model, args)[0], "stubs too big: fell back to skip"
    return model.ask(items, args.summary_chars), ""


def pieces(text, room):
    out, start = [], 0
    while start < len(text):
        end = min(len(text), start + room)
        if end < len(text):  # end at a line break when there is one
            nl = text.rfind("\n", start, end)
            if nl > start:
                end = nl + 1
        out.append((start, end))
        start = end
    return out


def option_digest(sc, model, args):
    ask = user(SUMMARY_ASK.format(chars=args.summary_chars))
    fixed = head(sc) + [ask]
    order = sorted(range(CALLS), key=lambda i: -len(sc.results[i]))
    digested = []
    piece_room = args.room - 8192  # the call, the prompt and the asks beside a piece
    if piece_room <= 0:
        return None, "no digest request fits"

    def plan_pieces(chosen):
        return {i: pieces(sc.results[i], piece_room) for i in chosen}

    # Digest the largest answers until the round fits with a floor per piece.
    while True:
        outputs = ["" if i in digested else o for i, o in enumerate(sc.results)]
        n = sum(len(p) for p in plan_pieces(digested).values())
        if size(fixed + round_items(sc, outputs)) + n * args.digest_floor <= args.room:
            break
        if len(digested) == CALLS:
            return None, "no digest plan fits"
        digested.append(order[len(digested)])
    plan = plan_pieces(digested)
    n = sum(len(p) for p in plan.values())
    spare = args.room - size(fixed + round_items(sc, ["" if i in digested else o for i, o in enumerate(sc.results)]))
    per_piece = max(args.digest_floor, min(args.digest_cap, spare // max(n, 1) - 512))
    chars = per_piece // 2

    jobs = []
    for i, spans in plan.items():
        for k, (a, b) in enumerate(spans):
            label = f"[answer to the call above, {len(sc.results[i])} bytes" + (
                f", piece {k + 1} of {len(spans)}: bytes {a}-{b}]" if len(spans) > 1 else "]")
            items = [
                user(f"[the person's request in this turn]\n{sc.prompt}"),
                user(f"[tool call] {sc.calls[i]['name']} {sc.calls[i]['arguments']}"),
                user(f"{label}\n{sc.results[i][a:b]}"),
                user(DIGEST_ASK.format(chars=chars)),
            ]
            jobs.append((i, k, items))
    digests = {}
    with concurrent.futures.ThreadPoolExecutor(args.parallel) as pool:
        futures = {pool.submit(model.ask, items, chars): (i, k) for i, k, items in jobs}
        for f in concurrent.futures.as_completed(futures):
            digests[futures[f]] = f.result()
    outputs = list(sc.results)
    for i, spans in plan.items():
        parts = [digests[(i, k)] for k in range(len(spans))]
        outputs[i] = f"[digest of this tool answer, written from all {len(sc.results[i])} bytes in {len(spans)} piece(s); the full answer stays in history]\n" + "\n".join(parts)
    items = head(sc) + round_items(sc, outputs) + [ask]
    note = f"{len(digested)} answers digested in {n} pieces, {chars} characters each"
    if size(items) > args.room:
        note += f"; summary request {size(items)} bytes, over the room"
    return model.ask(items, args.summary_chars), note


def option_running(sc, model, args):
    calls_text = "[tool calls in this round]\n" + "\n".join(f"{c['call_id']}: {c['name']} {c['arguments']}" for c in sc.calls)
    chunks = []  # answer pieces as text, oldest first
    for c, o in zip(sc.calls, sc.results):
        for a, b in pieces(o, args.room // 2):
            part = f" bytes {a}-{b} of {len(o)}" if (a, b) != (0, len(o)) else ""
            chunks.append(f"[answer to {c['call_id']}{part}]\n{o[a:b]}")
    summary, steps, k = sc.previous, 0, 0
    while k < len(chunks):
        base = [
            user(f"[summary so far, to merge with what follows]\n{summary}"),
            user(f"[the person's request in this turn]\n{sc.prompt}"),
            assistant(sc.output),
            user(calls_text),
        ]
        last_ask = user(SUMMARY_ASK.format(chars=args.summary_chars))
        room = args.room - size(base + [last_ask])
        take = []
        while k < len(chunks) and size([user(c) for c in take + [chunks[k]]]) <= room:
            take.append(chunks[k])
            k += 1
        if not take:
            return None, f"step {steps + 1}: summary so far leaves no room for the next piece"
        ask = last_ask if k == len(chunks) else user(RUNNING_ASK.format(chars=args.summary_chars))
        summary = model.ask(base + [user(c) for c in take] + [ask], args.summary_chars)
        steps += 1
    return summary, f"{steps} steps"


OPTIONS = {"all": option_all, "digest": option_digest, "running": option_running, "stubs": option_stubs, "skip": option_skip}
CATEGORIES = ["prompt", "previous", "small", "start", "middle", "end"]


# --- main ---------------------------------------------------------------------


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--model", help="OpenAI model id for summaries and digests")
    p.add_argument("--options", default="all,digest,running,stubs,skip")
    p.add_argument("--sizes", default="300000,800000", help="bytes of each big answer, per case, comma separated; one case per value")
    p.add_argument("--bigs", type=int, default=2, help="big answers in the round")
    p.add_argument("--small", default="1000,4000", help="small answers' byte range")
    p.add_argument("--room", type=int, default=262144, help="bytes one summary request can hold for the turn")
    p.add_argument("--summary-chars", type=int, default=32768)
    p.add_argument("--digest-floor", type=int, default=2048, help="least bytes a digest piece gets")
    p.add_argument("--digest-cap", type=int, default=16384, help="most bytes a digest piece gets")
    p.add_argument("--window-tokens", type=int, default=400000, help="the model's window, for the read-everything option")
    p.add_argument("--bytes-per-token", type=float, default=3.5)
    p.add_argument("--max-output-tokens", type=int, default=32000)
    p.add_argument("--reasoning", help="reasoning effort, if the model takes one")
    p.add_argument("--runs", type=int, default=3)
    p.add_argument("--parallel", type=int, default=4)
    p.add_argument("--fake", action="store_true", help="stand-in model, no network")
    p.add_argument("--estimate", action="store_true", help="print sizes and an input-token estimate, send nothing")
    p.add_argument("--out", default="bench-out")
    args = p.parse_args()
    if not args.fake and not args.estimate and not args.model:
        p.error("--model is required unless --fake or --estimate")
    if not args.fake and not args.estimate and not os.environ.get("OPENAI_API_KEY"):
        p.error("OPENAI_API_KEY is not set")
    options = args.options.split(",")
    small = tuple(int(x) for x in args.small.split(","))
    os.makedirs(args.out, exist_ok=True)

    if args.estimate:
        total = 0
        for big in (int(s) for s in args.sizes.split(",")):
            sc = Scenario(0, [big] * args.bigs, small)
            whole = size(head(sc) + round_items(sc, sc.results)) / args.bytes_per_token
            print(f"big answers {args.bigs} x {big} bytes: round {sum(map(len, sc.results))} bytes, ~{whole:,.0f} tokens to read once")
            per_run = whole * sum({"all": 1, "digest": 1.2, "running": 1.5, "stubs": 0.05, "skip": 0.02}.get(o, 1) for o in options)
            total += per_run * args.runs
        print(f"about {total:,.0f} input tokens for {args.runs} runs of {options}")
        return

    rows = []
    for big in (int(s) for s in args.sizes.split(",")):
        for run in range(args.runs):
            sc = Scenario(1000 * big + run, [big] * args.bigs, small)
            for name in options:
                model = Model(args)
                started = time.time()
                try:
                    summary, note = OPTIONS[name](sc, model, args)
                except Exception as e:  # record and go on
                    summary, note = None, f"failed: {e}"
                seconds = time.time() - started
                row = {
                    "option": name, "big": big, "run": run, "note": note, "seconds": round(seconds, 1),
                    "calls": model.calls, "input_tokens": model.input_tokens, "cached_tokens": model.cached_tokens,
                    "output_tokens": model.output_tokens, "summary_chars": len(summary or ""),
                }
                if summary is not None:
                    hit = sc.score(summary)
                    row["hits"] = {c: [sum(v), len(v)] for c, v in hit.items()}
                    with open(os.path.join(args.out, f"{name}-{big}-{run}.md"), "w") as f:
                        f.write(summary)
                rows.append(row)
                with open(os.path.join(args.out, "results.jsonl"), "a") as f:
                    f.write(json.dumps(row) + "\n")
                found = sum(h[0] for h in row.get("hits", {}).values())
                facts = sum(h[1] for h in row.get("hits", {}).values())
                print(f"{name:8} big={big} run={run}: {found}/{facts} facts, {model.calls} calls, "
                      f"{model.input_tokens:,} in / {model.output_tokens:,} out tokens, {seconds:.0f}s {note}", flush=True)
    table(rows)


def table(rows):
    print()
    print("| option | big answer | facts kept | prompt | previous | small | start | middle | end | calls | input tokens | output tokens | seconds |")
    print("|---|---|---|---|---|---|---|---|---|---|---|---|---|")
    keys = sorted({(r["option"], r["big"]) for r in rows}, key=lambda k: (k[1], list(OPTIONS).index(k[0])))
    for option, big in keys:
        group = [r for r in rows if r["option"] == option and r["big"] == big]
        scored = [r for r in group if "hits" in r]
        if not scored:
            print(f"| {option} | {big:,} | {group[0]['note']} |" + " |" * 10)
            continue

        def share(cats):
            got = sum(r["hits"].get(c, [0, 0])[0] for r in scored for c in cats)
            of = sum(r["hits"].get(c, [0, 0])[1] for r in scored for c in cats)
            return f"{100 * got / of:.0f}%" if of else "-"

        mean = lambda k: statistics.mean(r[k] for r in group)
        cells = [share(CATEGORIES)] + [share([c]) for c in CATEGORIES]
        print(f"| {option} | {big:,} | " + " | ".join(cells) +
              f" | {mean('calls'):.0f} | {mean('input_tokens'):,.0f} | {mean('output_tokens'):,.0f} | {mean('seconds'):.0f} |")


if __name__ == "__main__":
    main()
