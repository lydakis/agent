"""Run against an anonymous build with the baseline perf tests on sys.path."""
import json
import re
import sys
import unittest
from test_perf_gate import PerfGateTests, footprint

case = PerfGateTests()

def measure(before, after):
    rows, failures, warnings = case.screen([footprint(v) for v in before], [footprint(v) for v in after])
    row = next(row for row in rows if row[1] == 'CPU per turn, ms')
    return row[-1], warnings

def main():
    zero, quiet = measure([0, 0], [0, 0])
    positive, warned = measure([0, 0, 1], [2, 4, 8])
    _, overlap = measure([0, 0, 4], [2, 5, 7])
    _, touching = measure([0, 0, 2], [2, 5, 7])
    _, ordinary = measure([1, 2], [3, 4])
    _, fails, _ = case.screen([footprint(0)], [footprint(1, jobs=4)])
    missing = footprint(0)
    del missing['cpu_ms_per_turn']
    rows, failures, warnings = case.screen([missing], [footprint(1)])
    suite = unittest.defaultTestLoader.loadTestsFromTestCase(PerfGateTests)
    old = unittest.TextTestRunner(stream=sys.stderr).run(suite)
    print(json.dumps({
        'zero': float(zero.rstrip('%')) == 0 and '%' in zero and not quiet,
        'positive': bool(positive.strip()) and positive != zero and not re.search(r'\d\s*%', positive),
        'separated': len(warned) == 1, 'overlap': not (overlap or touching),
        'ordinary': len(ordinary) == 1, 'missing': not (failures or warnings) and all(r[1] != 'CPU per turn, ms' for r in rows),
        'count': bool(fails), 'suite': old.wasSuccessful(),
    }))

if __name__ == '__main__':
    try:
        main()
    finally:
        case.doCleanups()
