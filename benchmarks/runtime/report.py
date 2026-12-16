#!/usr/bin/env python3
"""Print nearest-rank latency percentiles for a single launch or lifecycle JSONL file."""
import argparse
import collections
import gzip
import json
import math
from pathlib import Path


def percentile(values, p):
    return sorted(values)[math.ceil(len(values) * p / 100) - 1]


def print_stats(engine, key, values):
    # A shorter run cannot resolve p99.9 separately from its maximum.
    tail = round(percentile(values, 99.9), 3) if len(values) >= 1000 else ""
    print(engine, key, len(values), *(round(percentile(values, p), 3)
                                    for p in (50, 95, 99)), tail, sep=",")


def proxy(path, bursts):
    groups = collections.defaultdict(dict)
    opener = gzip.open if path.suffix == ".gz" else open
    with opener(path, "rb") as stream:
        for line in stream:
            row = json.loads(line)
            engine, size = row["engine"], row["concurrency"]
            values = row["proxy_ms"]
            samples = groups[engine, size]
            if (row["sample"] in samples or len(values) != size or
                    not all(math.isfinite(v) and v > 0 for v in values)):
                raise ValueError("invalid or repeated proxy sample")
            samples[row["sample"]] = values
    expected = {(e, n) for e in ("crun", "tako-run") for n in (1, 10, 100, 1000)}
    if set(groups) != expected:
        raise ValueError("incomplete proxy series")
    print("engine,metric,samples,p50_ms,p95_ms,p99_ms,p99.9_ms")
    for (engine, size), samples in sorted(groups.items()):
        if size == 1:
            expected_ids = range(1000)
        else:
            # Each block records its 100 individual starts, followed by
            # one burst of each size in increasing order.
            first = 100 + (10, 100, 1000).index(size)
            expected_ids = range(first, first + bursts * 100, 100)
        if sorted(samples) != list(expected_ids):
            raise ValueError("missing proxy samples")
        print_stats(engine, f"proxy_{size}", [v for values in samples.values() for v in values])


def summarize(path):
    groups = collections.defaultdict(list)
    manifests = set()
    expected = None
    completed = False
    opener = gzip.open if path.suffix == ".gz" else open
    with opener(path, "rb") as stream:
        for line in stream:
            row = json.loads(line)
            if completed:
                raise ValueError("unexpected rows after launch teardown")
            if "idle_launcher_pss_kib" in row or row.get("service_teardown") is True:
                completed = True
            if "engines" in row and "samples" in row:
                if expected is not None:
                    raise ValueError("multiple launch series")
                expected = row
            if "manifest" in row:
                manifests.add(row["manifest"])
            if "first_http_ms" in row:
                groups[row.get("engine", "supervisor")].append(row)
    if expected is not None:
        if not completed:
            raise ValueError("missing launch teardown")
        fields = ("prepare_ms", "launch_ms", "app_ready_ms", "first_http_ms",
                  "wake_ready_ms", "wake_http_ms", "stop_ms")
        for rows in groups.values():
            for row in rows:
                if not all(math.isfinite(row[k]) and row[k] > 0 for k in fields):
                    raise ValueError("invalid launch measurement")
                if expected.get("workload") == "installed-sdk":
                    if not (0 < row["create_ms"] <= row["prepare_ms"]
                            and row["launch_ms"] <= row["app_ready_ms"]):
                        raise ValueError("inconsistent installed task timeline")
                if (max(row["launch_ms"], row["app_ready_ms"]) > row["first_http_ms"]
                        or not math.isclose(row["prepare_ms"] + row["app_ready_ms"], row["wake_ready_ms"])
                        or not math.isclose(row["prepare_ms"] + row["first_http_ms"], row["wake_http_ms"])):
                    raise ValueError("inconsistent launch timeline")
        samples = list(range(expected["samples"]))
        if (set(groups) != set(expected["engines"]) or
                any(sorted(row["sample"] for row in rows) != samples for rows in groups.values())):
            raise ValueError("incomplete or repeated launch series")
    if not groups or len(manifests) != 1:
        raise ValueError("expected samples for exactly one image")
    print(f"\n{path} ({next(iter(manifests))})")
    print("engine,metric,samples,p50_ms,p95_ms,p99_ms,p99.9_ms")
    for engine, rows in groups.items():
        fields = sorted({key for row in rows for key in row if key.endswith("_ms")})
        for key in fields:
            values = [r[key] for r in rows if key in r]
            print_stats(engine, key, values)
    if "native" in groups:
        for engine, rows in groups.items():
            if engine == "native":
                continue
            for field in ["app_ready_ms", "first_http_ms"]:
                delta = [percentile([row[field] for row in rows], p) -
                         percentile([row[field] for row in groups["native"]], p)
                         for p in (50, 95, 99)]
                print(engine, "difference_of_quantiles_" + field, len(rows),
                      *(round(d, 3) for d in delta), "", sep=",")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("results", nargs="+", type=Path)
    parser.add_argument("--proxy", action="store_true")
    parser.add_argument("--bursts", type=int, default=10, help="expected bursts per size and engine")
    args = parser.parse_args()
    for filename in args.results:
        if args.proxy:
            proxy(filename, args.bursts)
        else:
            summarize(filename)
