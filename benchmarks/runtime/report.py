#!/usr/bin/env python3
"""Print nearest-rank latency percentiles for a single launch or lifecycle JSONL file."""
import argparse
import collections
import json
import math
from pathlib import Path


def percentile(values, p):
    return sorted(values)[math.ceil(len(values) * p / 100) - 1]


def summarize(path):
    groups = collections.defaultdict(list)
    manifests = set()
    for line in path.read_text().splitlines():
        row = json.loads(line)
        if "manifest" in row:
            manifests.add(row["manifest"])
        if "first_http_ms" in row:
            groups[row.get("engine", "supervisor")].append(row)
    if not groups or len(manifests) != 1:
        raise ValueError("expected samples for exactly one image")
    print(f"\n{path} ({next(iter(manifests))})")
    print("engine,metric,samples,p50_ms,p95_ms,p99_ms")
    for engine, rows in groups.items():
        fields = sorted({key for row in rows for key in row if key.endswith("_ms")})
        for key in fields:
            values = [r[key] for r in rows if key in r]
            print(engine, key, len(values), *(round(percentile(values, p), 3)
                                               for p in (50, 95, 99)), sep=",")
    if "native" in groups:
        for engine, rows in groups.items():
            if engine == "native":
                continue
            for field in ["app_ready_ms", "first_http_ms"]:
                delta = [percentile([row[field] for row in rows], p) -
                         percentile([row[field] for row in groups["native"]], p)
                         for p in (50, 95, 99)]
                print(engine, "difference_of_quantiles_" + field, len(rows),
                      *(round(d, 3) for d in delta), sep=",")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", nargs="+", type=Path)
    for filename in parser.parse_args().results:
        summarize(filename)
