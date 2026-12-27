#!/usr/bin/env python3
"""Run the two ignored rule benchmarks and compare results across thread counts."""

import argparse
import csv
import os
from pathlib import Path
import re
import subprocess


def measurements(binary, case, threads, samples, size):
    env = dict(os.environ, RULE_THREADS=str(threads), RULE_SAMPLES=str(samples))
    env.pop("RULE_SIZE", None)
    if size:
        env["RULE_SIZE"] = str(size)
    command = [binary, "--ignored", "--exact", f"rules::tests::performance::{case}",
               "--nocapture", "--test-threads=1"]
    output = subprocess.run(command, env=env, text=True, capture_output=True)
    if output.returncode or "1 passed" not in output.stdout:
        raise RuntimeError(output.stdout + output.stderr)
    header = {}
    rows = []
    for line in output.stdout.splitlines():
        line = line.split(" ... ")[-1]
        fields = dict(re.findall(r"(\w+)=(Some\([^)]*\)|\[[^]]*\]|\S+)", line))
        if "batches" in fields:
            header = fields
        if "checksum" not in fields:
            continue
        labels = line.split(" n=")[0].split()
        mode, load = labels if len(labels) == 2 else ("FixedUpdate", labels[0])
        row = dict(header, mode=mode, load=load, **fields)
        if int(row["threads"]) != threads or int(row["samples"]) != samples:
            raise ValueError(f"unexpected benchmark settings: {line}")
        rows.append(row)
    sizes = [size] if size else [1000, 10000, 100000]
    expected = 4 * len(sizes) if case == "offline_matrix" else sum(
        25 if n > 65536 else 20 for n in sizes)
    if len(rows) != expected:
        raise ValueError(f"{case}: expected {expected} records, got {len(rows)}")
    return rows


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="release game-core unit test executable")
    parser.add_argument("output", type=Path)
    parser.add_argument("--threads", type=int, nargs="+", default=[1, 2, 4, 8])
    parser.add_argument("--samples", type=int, default=100)
    parser.add_argument("--size", type=int)
    args = parser.parse_args()
    columns = ("mode load n threads samples reject budget systems batches program fingerprint "
               "p50_ns p95_ns p99_ns total_ns eval_ns merge_ns commands_per_s allocs_per_step "
               "max_rss_kib checksum").split()
    reference = None
    with args.output.open("x", encoding="utf-8", newline="") as out:
        writer = csv.DictWriter(out, fieldnames=columns, lineterminator="\n")
        writer.writeheader()
        for threads in args.threads:
            current = {}
            for case in ("offline_matrix", "comparison::matrix"):
                rows = measurements(args.binary.resolve(), case, threads, args.samples, args.size)
                for row in rows:
                    key = (row["mode"], row["load"], row["n"], row.get("budget"))
                    if key in current:
                        raise ValueError(f"duplicate measurement: {key}")
                    current[key] = (row["fingerprint"], row["reject"], row["checksum"])
                    writer.writerow(row)
                out.flush()
                print(f"{threads} threads: {case} ({len(rows)} rows)", flush=True)
            if reference is None:
                reference = current
            elif current != reference:
                raise ValueError(f"fingerprint, rejection or checksum changed: {threads} threads")


if __name__ == "__main__":
    main()
