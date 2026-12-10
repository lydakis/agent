#!/usr/bin/env python3
"""Compare two NBR wire-byte benchmark JSON outputs (`nbr_wire_v1`).

Usage:
    python bench/nbr_compare.py BASE.json HEAD.json [--json]
"""
from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import sys


def fmt_bytes(n: int) -> str:
    return f"{n:,}"


def fmt_delta(n: int) -> str:
    if n > 0:
        return f"+{n:,}"
    if n < 0:
        return f"-{abs(n):,}"
    return "0"


def reduction_pct(base: int, head: int) -> float | None:
    if base <= 0:
        return None
    return 100.0 * (base - head) / base


def fmt_pct(value: float | None) -> str:
    if value is None:
        return "n/a"
    return f"{value:+.2f}%"


def compare(base_doc: dict, head_doc: dict) -> dict:
    base_cases = base_doc.get("cases", {})
    head_cases = head_doc.get("cases", {})
    ordered = list(base_cases.keys()) + [k for k in head_cases.keys() if k not in base_cases]

    rows = []
    common_base_total = 0
    common_head_total = 0
    common_base_tx = 0
    common_head_tx = 0
    common_base_rx = 0
    common_head_rx = 0
    pct_reductions = []
    ratios = []

    for name in ordered:
        b = base_cases.get(name)
        h = head_cases.get(name)
        if b is None or h is None:
            rows.append({
                "case": name,
                "base_total": b["total_bytes"] if b else None,
                "head_total": h["total_bytes"] if h else None,
                "delta_bytes": None,
                "pct_reduction": None,
                "tx_reduction": None,
                "rx_reduction": None,
            })
            continue

        bt, ht = int(b["total_bytes"]), int(h["total_bytes"])
        btx, htx = int(b["tx_bytes"]), int(h["tx_bytes"])
        brx, hrx = int(b["rx_bytes"]), int(h["rx_bytes"])

        delta = ht - bt
        pct = reduction_pct(bt, ht)
        tx_red = reduction_pct(btx, htx)
        rx_red = reduction_pct(brx, hrx)

        common_base_total += bt
        common_head_total += ht
        common_base_tx += btx
        common_head_tx += htx
        common_base_rx += brx
        common_head_rx += hrx

        if pct is not None:
            pct_reductions.append(pct)
        if bt > 0 and ht > 0:
            ratios.append(ht / bt)

        rows.append({
            "case": name,
            "base_total": bt,
            "head_total": ht,
            "delta_bytes": delta,
            "pct_reduction": round(pct, 4) if pct is not None else None,
            "tx_reduction": round(tx_red, 4) if tx_red is not None else None,
            "rx_reduction": round(rx_red, 4) if rx_red is not None else None,
        })

    agg_delta = common_head_total - common_base_total
    agg_pct = reduction_pct(common_base_total, common_head_total)
    agg_tx = reduction_pct(common_base_tx, common_head_tx)
    agg_rx = reduction_pct(common_base_rx, common_head_rx)
    unweighted_mean = (
        sum(pct_reductions) / len(pct_reductions) if pct_reductions else None
    )
    geomean_reduction = (
        100.0 * (1.0 - math.exp(sum(math.log(r) for r in ratios) / len(ratios)))
        if ratios
        else None
    )

    return {
        "base_sha": base_doc.get("git_sha"),
        "head_sha": head_doc.get("git_sha"),
        "rows": rows,
        "aggregate": {
            "base_total": common_base_total,
            "head_total": common_head_total,
            "delta_bytes": agg_delta,
            "pct_reduction": round(agg_pct, 4) if agg_pct is not None else None,
            "tx_reduction": round(agg_tx, 4) if agg_tx is not None else None,
            "rx_reduction": round(agg_rx, 4) if agg_rx is not None else None,
        },
        "unweighted_mean_reduction": (
            round(unweighted_mean, 4) if unweighted_mean is not None else None
        ),
        "geometric_mean_reduction": (
            round(geomean_reduction, 4) if geomean_reduction is not None else None
        ),
    }


def render_markdown(report: dict) -> str:
    lines = []
    base_sha = report.get("base_sha") or "unknown"
    head_sha = report.get("head_sha") or "unknown"
    lines.append(f"### NBR Wire-Byte Comparison (`{base_sha}` -> `{head_sha}`)")
    lines.append("")
    lines.append(
        "| Case | `base_total` | `head_total` | `delta_bytes` | `pct_reduction` | `tx_reduction` | `rx_reduction` |"
    )
    lines.append("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for row in report["rows"]:
        bt = fmt_bytes(row["base_total"]) if row["base_total"] is not None else "n/a"
        ht = fmt_bytes(row["head_total"]) if row["head_total"] is not None else "n/a"
        dl = fmt_delta(row["delta_bytes"]) if row["delta_bytes"] is not None else "n/a"
        lines.append(
            f"| `{row['case']}` | {bt} | {ht} | {dl} | "
            f"{fmt_pct(row['pct_reduction'])} | {fmt_pct(row['tx_reduction'])} | {fmt_pct(row['rx_reduction'])} |"
        )
    agg = report["aggregate"]
    lines.append(
        f"| **Aggregate (common)** | **{fmt_bytes(agg['base_total'])}** | "
        f"**{fmt_bytes(agg['head_total'])}** | **{fmt_delta(agg['delta_bytes'])}** | "
        f"**{fmt_pct(agg['pct_reduction'])}** | **{fmt_pct(agg['tx_reduction'])}** | "
        f"**{fmt_pct(agg['rx_reduction'])}** |"
    )
    lines.append("")
    lines.append(
        f"- **Aggregate reduction:** `{fmt_pct(agg['pct_reduction'])}` "
        f"({fmt_delta(agg['delta_bytes'])} bytes)"
    )
    lines.append(
        f"- **Unweighted mean reduction:** `{fmt_pct(report['unweighted_mean_reduction'])}`"
    )
    lines.append(
        f"- **Geometric mean reduction:** `{fmt_pct(report['geometric_mean_reduction'])}`"
    )
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("base", type=Path, help="Baseline nbr_wire_v1 JSON file")
    parser.add_argument("head", type=Path, help="Candidate nbr_wire_v1 JSON file")
    parser.add_argument("--json", action="store_true", help="Emit JSON instead of Markdown")
    args = parser.parse_args()

    base_doc = json.loads(args.base.read_text(encoding="utf-8"))
    head_doc = json.loads(args.head.read_text(encoding="utf-8"))
    report = compare(base_doc, head_doc)
    if args.json:
        print(json.dumps(report, indent=2))
    else:
        print(render_markdown(report))
    return 0


if __name__ == "__main__":
    sys.exit(main())
