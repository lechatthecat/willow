#!/usr/bin/env python3
"""Build and run equivalent Willow/Go scheduler microbenchmarks."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import queue
import shutil
import statistics
import subprocess
import tempfile
import threading
import time

from javatool import compile_java, java_command


ROOT = Path(__file__).resolve().parents[2]
SUITE = Path(__file__).resolve().parent
BUILD = SUITE / "build"
WILLOWC = ROOT / "target/release/willow"
GO = Path(shutil.which("go") or "/usr/local/go/bin/go")
LANGUAGES = ("willow", "go", "java")
DEFAULT_LANGUAGES = ("willow", "go")
METRIC_PREFIXES = ("GO_", "WILLOW_", "JAVA_")
# Result-count lines each benchmark prints after END (followed by an integer line).
RESULT_METRICS = frozenset(
    {
        "KEPT_OBJECTS",
        "RECEIVED",
        "CANCELLED",
        "LEAVES",
        "REQUESTS",
        "CHECKSUM",
        "LATENCY_P50_NS",
        "LATENCY_P99_NS",
        "LATENCY_MAX_NS",
        "SPAWN_LATENCY_MAX_NS",
        "SPAWN_DELAY_P50_NS",
        "SPAWN_DELAY_P90_NS",
        "SPAWN_DELAY_P99_NS",
        "SPAWN_DELAY_MAX_NS",
    }
)


def build(languages: tuple[str, ...] = DEFAULT_LANGUAGES) -> None:
    BUILD.mkdir(exist_ok=True)
    if "willow" in languages:
        subprocess.run(["cargo", "build", "--release", "-p", "willow", "-p", "willow_runtime"], cwd=ROOT, check=True)
        for source in (SUITE / "willow").glob("*.wi"):
            subprocess.run(
                # Go and Java do not check integer overflow either.
                [
                    str(WILLOWC),
                    "build",
                    str(source),
                    "-o",
                    str(BUILD / source.stem),
                    "--release",
                    "--overflow-checks=false",
                ],
                cwd=ROOT,
                check=True,
            )
    if "go" in languages:
        go_env = os.environ.copy()
        go_env["GOCACHE"] = str(BUILD / "go-cache")
        subprocess.run(
            [str(GO), "build", "-o", str(BUILD / "go-bench"), str(SUITE / "go/main.go")],
            cwd=SUITE,
            env=go_env,
            check=True,
        )
    if "java" in languages:
        compile_java(SUITE / "java" / "Bench.java", BUILD / "java")


def rss_bytes(pid: int) -> int:
    status = Path(f"/proc/{pid}/status").read_text()
    for line in status.splitlines():
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) * 1024
    # Some short-lived processes expose a reduced status file in containers.
    resident_pages = int(Path(f"/proc/{pid}/statm").read_text().split()[1])
    return resident_pages * os.sysconf("SC_PAGE_SIZE")


def cpu_runtime_ns(pid: int) -> int:
    stat = Path(f"/proc/{pid}/stat").read_text()
    # Strip pid + parenthesized comm so spaces in the executable name are safe.
    fields = stat[stat.rfind(")") + 2 :].split()
    ticks = int(fields[11]) + int(fields[12])  # process utime + stime
    return ticks * 1_000_000_000 // os.sysconf("SC_CLK_TCK")


def command(language: str, benchmark: str, values: list[int], workers: int) -> list[str]:
    args = [str(value) for value in values]
    if language == "go":
        return [str(BUILD / "go-bench"), benchmark, *args]
    if language == "java":
        return java_command(BUILD / "java", workers, [benchmark, *args])
    return [str(BUILD / benchmark), *args]


def one_run(language: str, benchmark: str, values: list[int], workers: int) -> dict[str, float | int | str]:
    env = os.environ.copy()
    env["GOMAXPROCS"] = str(workers)
    env["WILLOW_WORKERS"] = str(workers)
    # stderr goes to a file so a full stderr pipe cannot block the child.
    with tempfile.TemporaryFile() as errors:
        process = subprocess.Popen(
            command(language, benchmark, values, workers),
            cwd=ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=errors,
            bufsize=0,
        )
        output, markers, cpu, rss = collect(process, language, benchmark, values)
        return_code = process.wait()
        errors.seek(0)
        stderr = errors.read().decode(errors="replace")
    if return_code != 0:
        raise RuntimeError(f"{language} exited {return_code}: {stderr}\nstdout: {output}")
    return summarize(language, benchmark, values, output, markers, cpu, rss)


def collect(
    process: subprocess.Popen[bytes], language: str, benchmark: str, values: list[int]
) -> tuple[list[str], dict[str, int], dict[str, int], dict[str, int]]:
    assert process.stdout is not None
    lines: queue.Queue[tuple[int, bytes] | None] = queue.Queue()

    def read_stdout() -> None:
        while True:
            line = process.stdout.readline()
            if not line:
                break
            lines.put((time.monotonic_ns(), line))
        lines.put(None)

    reader = threading.Thread(target=read_stdout, daemon=True)
    reader.start()
    markers: dict[str, int] = {}
    cpu: dict[str, int] = {}
    rss: dict[str, int] = {}
    output: list[str] = []
    deadline = time.monotonic() + 180
    while True:
        if time.monotonic() > deadline:
            process.kill()
            raise TimeoutError(f"timed out: {language} {benchmark} {values}")
        try:
            item = lines.get(timeout=0.1)
        except queue.Empty:
            continue
        if item is None:
            break
        timestamp, raw_line = item
        value = raw_line.decode().strip()
        output.append(value)
        if value in {"BASELINE", "SPAWN_START", "SPAWN_DONE", "READY", "START", "END"}:
            markers[value] = timestamp
            if value in {"SPAWN_START", "SPAWN_DONE", "START", "END"}:
                cpu[value] = cpu_runtime_ns(process.pid)
            if value in {"BASELINE", "READY"}:
                rss[value] = rss_bytes(process.pid)
    return output, markers, cpu, rss


def summarize(
    language: str,
    benchmark: str,
    values: list[int],
    output: list[str],
    markers: dict[str, int],
    cpu: dict[str, int],
    rss: dict[str, int],
) -> dict[str, float | int | str]:
    result: dict[str, float | int | str] = {
        "language": language,
        "benchmark": benchmark,
        "count": values[0],
    }
    if benchmark == "idle_spawn":
        result["elapsed_ns"] = markers["SPAWN_DONE"] - markers["SPAWN_START"]
        result["cpu_ns"] = cpu["SPAWN_DONE"] - cpu["SPAWN_START"]
        result["rss_baseline_bytes"] = rss["BASELINE"]
        result["rss_ready_bytes"] = rss["READY"]
        result["rss_delta_bytes"] = rss["READY"] - rss["BASELINE"]
        result["rss_bytes_per_task"] = (rss["READY"] - rss["BASELINE"]) / values[0]
        result["runtime_allocated_bytes"] = int(output[output.index("READY") - 1])
    else:
        result["elapsed_ns"] = markers["END"] - markers["START"]
        result["cpu_ns"] = cpu["END"] - cpu["START"]
        operations = benchmark_operations(benchmark, values)
        result["operations"] = operations
        result["operations_per_second"] = operations * 1_000_000_000 / result["elapsed_ns"]
        metrics = {}
        for index, name in enumerate(output):
            if (name in RESULT_METRICS or name.startswith(METRIC_PREFIXES)) and name not in metrics:
                metrics[name] = int(output[index + 1])
        if metrics:
            result["metrics"] = metrics
        if benchmark == "server_sim":
            validate_server_sim(language, values, metrics)
            result["case"] = server_case(values)
    if len(values) > 1:
        result["rounds"] = values[1]
    return result


def server_case(values: list[int]) -> str:
    """Report key: one benchmark measured at several connection counts."""
    return f"server_sim_c{values[0]}"


def validate_server_sim(language: str, values: list[int], metrics: dict[str, int]) -> None:
    """Every request must have been served and answered with its own response."""
    connections, rounds = values[0], values[1]
    requests = connections * rounds
    # Each response adds seq + conn + 3 to the client's checksum.
    checksum = (
        connections * (rounds * (rounds - 1) // 2)
        + rounds * (connections * (connections - 1) // 2)
        + 3 * requests
    )
    if metrics.get("REQUESTS") != requests or metrics.get("CHECKSUM") != checksum:
        raise RuntimeError(f"{language} server_sim {values}: wrong result {metrics}")


def benchmark_operations(benchmark: str, values: list[int]) -> int:
    """Units of work inside START/END: tasks spawned+joined, or messages/switches."""
    if benchmark in {"yield_switch", "gc_scheduler", "server_sim"}:
        return values[0] * values[1]
    if benchmark == "spawn_join_tree":
        # values = [fanout, depth]: every non-root node is one spawn + one join.
        fanout, depth = values[0], values[1]
        return sum(fanout**level for level in range(1, depth + 1))
    return values[0]


BENCHMARKS = [
    "idle_spawn",
    "wake_fanout",
    "yield_switch",
    "ping_pong",
    "gc_scheduler",
    "channel_select_fan_in",
    "spawn_join_tree",
    "server_sim",
]


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("benchmark", choices=BENCHMARKS)
    parser.add_argument("values", nargs="+", type=int)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--workers", type=int, default=8)
    parser.add_argument("--no-build", action="store_true")
    parser.add_argument(
        "--languages",
        default=",".join(DEFAULT_LANGUAGES),
        help=f"comma-separated subset of {','.join(LANGUAGES)} (default: %(default)s)",
    )
    args = parser.parse_args()
    languages = tuple(dict.fromkeys(part.strip() for part in args.languages.split(",") if part.strip()))
    if not languages or any(language not in LANGUAGES for language in languages):
        parser.error(f"--languages must name one or more of {','.join(LANGUAGES)}")
    if not args.no_build:
        build(languages)
    results = [
        one_run(language, args.benchmark, args.values, args.workers)
        for language in languages
        for _ in range(args.trials)
    ]
    for result in results:
        print(json.dumps(result, sort_keys=True))
    for language in languages:
        timings = [int(r["elapsed_ns"]) for r in results if r["language"] == language]
        print(f"{language}: median_elapsed_ns={int(statistics.median(timings))}")


if __name__ == "__main__":
    main()
