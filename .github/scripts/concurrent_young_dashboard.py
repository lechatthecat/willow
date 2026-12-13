#!/usr/bin/env python3
"""Separate research dashboards; no production acceptance or default-switch gate."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import time


MODES = ("direct", "brooks", "side", "brooks-stable", "side-stable")


def paranoid():
    path = Path("/proc/sys/kernel/perf_event_paranoid")
    return int(path.read_text()) if path.exists() else None


def summarize(rows):
    summary = {key: statistics.median(row[key] for row in rows)
               for key in ("throughput", "p50_ns", "p99_ns", "max_ns", "end_to_end_ns",
                           "gc_cpu_ns", "mutator_cpu_ns", "peak_rss_bytes")}
    summary.update({key: statistics.median(row["stats"].get(key, 0) for row in rows)
                    for key in ("loads", "cas", "cas_failures", "moved", "busy", "budget_failures",
                                "retired_failures", "metadata_bytes", "peak_payload_bytes", "max_retired_ns")})
    summary["cas_failure_fraction"] = statistics.median(r["stats"].get("cas_failures", 0) / max(1, r["stats"].get("cas", 0)) for r in rows)
    summary["gc_cpu_utilization"] = statistics.median(r["gc_cpu_ns"] / r["elapsed_ns"] for r in rows)
    summary["mutator_cpu_utilization"] = statistics.median(r["mutator_cpu_ns"] / (r["workers"] * r["elapsed_ns"]) for r in rows)
    return summary


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--repeats", type=int, default=5)
    parser.add_argument("--requests", type=int, default=4096)
    args = parser.parse_args()
    if args.repeats < 1 or args.requests < 1:
        parser.error("positive repeats and requests required")
    args.output.mkdir(parents=True, exist_ok=False)
    binary = args.binary.resolve()
    before = paranoid()
    metadata = {"schema": 1, "platform": platform.platform(), "machine": platform.machine(),
                "revision": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
                "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
                "perf_event_paranoid_before": before, "requests_per_worker": args.requests,
                "repeats": args.repeats, "time_ns": time.time_ns(),
                "cpu_count": os.cpu_count(),
                "governor": Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor").read_text().strip() if Path("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor").exists() else None,
                "measurement_policy": "sequential processes; no affinity pinning; permissions unchanged",
                "source_sha256": {str(p): hashlib.sha256(p.read_bytes()).hexdigest()
                                  for p in [Path("example/concurrent_young.rs"), Path(".github/scripts/concurrent_young_dashboard.py"),
                                            *Path("crates/willow_runtime/src/concurrent_young").glob("*.rs")]},
                "scope": "fixed-arena graph requests; direct is a no-relocation control, not production R2"}
    (args.output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
    cases = [(64, 2, 1), (1024, 2, 1), (1024, 16, 1), (1024, 2, 4)]
    rows = []
    env = {key: value for key, value in os.environ.items() if not key.startswith("WILLOW_")}
    env["WILLOW_WORKERS"] = "1"
    try:
        if before is not None and before != 1:
            raise RuntimeError(f"measurement requires perf_event_paranoid=1; observed {before}")
        for objects, fields, workers in cases:
            for repeat in range(args.repeats):
                # Rotate order across processes to avoid always warming the same candidate.
                modes = list(MODES)
                modes = modes[repeat % len(MODES):] + modes[:repeat % len(MODES)]
                checksums = []
                for mode in modes:
                    run = subprocess.run([str(binary), mode, str(objects), str(args.requests), str(workers), str(fields)],
                                         text=True, capture_output=True, timeout=180, env=env)
                    if run.returncode:
                        raise RuntimeError(f"{mode}: {run.stderr}")
                    row = json.loads(run.stdout)
                    assert all(row.get(key) is not None for key in ("gc_cpu_ns", "mutator_cpu_ns", "peak_rss_bytes")), row
                    row["repeat"] = repeat
                    rows.append(row)
                    checksums.append(row["checksum"])
                    (args.output / "trials.json").write_text(json.dumps(rows, indent=2) + "\n")
                assert len(set(checksums)) == 1, "differential workload checksum mismatch"
        summary = []
        for objects, fields, workers in cases:
            group = {mode: summarize([r for r in rows if (r["objects"], r["fields"], r["workers"], r["mode"]) == (objects, fields, workers, mode)])
                     for mode in MODES}
            summary.append({"objects": objects, "fields": fields, "workers": workers, "modes": group})
        (args.output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        for mode in MODES[1:]:
            lines = [f"# {mode} relocation research", "", "Direct control has no collector. Ratios do not compare against production R2.", "",
                     "| Objects | Fields | Workers | Requests/s | p99 us | Throughput / direct | RSS bytes | Collector CPU ms | Mutator CPU ms |",
                     "|---:|---:|---:|---:|---:|---:|---:|---:|---:|"]
            for row in summary:
                value, direct = row["modes"][mode], row["modes"]["direct"]
                lines.append(f"| {row['objects']} | {row['fields']} | {row['workers']} | {value['throughput']:.0f} | {value['p99_ns']/1000:.1f} | {value['throughput']/direct['throughput']:.3f} | {value['peak_rss_bytes']:.0f} | {value['gc_cpu_ns']/1e6:.2f} | {value['mutator_cpu_ns']/1e6:.2f} |")
            lines.extend(["", "| Objects | Fields | Workers | Metadata bytes | Peak payload bytes | CAS failure fraction | Busy moves | Budget failures | Max retired us | GC utilization | Mutator utilization |",
                          "|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|"])
            for row in summary:
                value = row["modes"][mode]
                lines.append(f"| {row['objects']} | {row['fields']} | {row['workers']} | {value['metadata_bytes']:.0f} | {value['peak_payload_bytes']:.0f} | {value['cas_failure_fraction']:.4f} | {value['busy']:.0f} | {value['budget_failures']:.0f} | {value['max_retired_ns']/1000:.2f} | {value['gc_cpu_utilization']:.3f} | {value['mutator_cpu_utilization']:.3f} |")
            (args.output / f"dashboard-{mode}.md").write_text("\n".join(lines) + "\n")
    finally:
        metadata["perf_event_paranoid_after"] = paranoid()
        (args.output / "metadata.json").write_text(json.dumps(metadata, indent=2) + "\n")
        if metadata["perf_event_paranoid_after"] != before:
            raise RuntimeError("measurement permission setting changed")


if __name__ == "__main__":
    main()
