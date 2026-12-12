#!/usr/bin/env python3
"""Plan, verify and run CI lanes using the actual platform's nextest inventory.

No test source lists are maintained here. Ignored tests keep their legacy policy.
The generated configs and inventories are ephemeral CI artifacts, not sources.
"""
import argparse
from collections import Counter
import heapq
import json
import os
import re
from pathlib import Path
import subprocess
import sys
import time

EXAMPLE = "runtime::examples::test_runnable_example_files_compile_and_run"
LANES = ("core", "integration-1", "integration-2", "integration-3", "integration-4", "stress", "examples")
PLATFORMS = ("Linux", "macOS", "Windows")


def cases(inventory, matched=False):
    return {(binary, name): test["ignored"]
            for binary, suite in inventory["rust-suites"].items()
            for name, test in suite.get("testcases", {}).items()
            if not matched or test["filter-match"]["status"] == "matches"}


def legacy_stress(binary, name, platform):
    if binary != "willow_runtime" or "gc::stress_viewpoint_tests" not in name:
        return False
    return platform == "Linux" or any(part in name for part in (
        "stress_region_05", "stress_region_07", "stress_region_08"))


def weight(key, timings):
    # Measured representative costs: ordinary compile/run ~1.3-3.3 s;
    # a repeated codegen scaling test ~7 s; numerical release example ~22 s.
    # Other test binaries drive the CLI or compiler per test (~5 s on Linux),
    # while library unit tests run in-process (~0.05-0.5 s).
    # Exact timings supplied from prior JUnit runs supersede these seed costs.
    binary, name = key
    if name in timings:
        return max(float(timings[name]), 0.001)
    if binary != "willow::integration":
        return 5.0 if "::" in binary else 0.3
    if name.startswith(("lexer::", "parser::")):
        return 0.01
    if "performance::test_leibniz" in name:
        return 22.0
    if name.startswith(("codegen_scaling::", "codegen_invariants::")):
        return 7.0
    return 2.0


def units(keys, timings, cap):
    """Split tests into per-binary `::` prefix groups of at most `cap` weight.

    A group is a whole binary, a whole subtree, or the tests directly inside
    one module, so a lane's filter names prefixes instead of thousands of
    tests. O(T * D) for T tests of path depth D."""
    def leaves(items, at):
        # An oversized flat module splits by its tests' leaf-name prefixes,
        # one character deeper per level, which a filter names as one regex.
        if sum(weight(key, timings) for key in items) <= cap:
            return [items]
        groups, buckets = [], {}
        for key in items:
            leaf = key[1].rsplit("::", 1)[-1]
            if len(leaf) == at:
                groups.append([key])
            else:
                buckets.setdefault(leaf[at], []).append(key)
        for _, bucket in sorted(buckets.items()):
            groups += leaves(bucket, at + 1)
        return groups

    def split(items, depth):
        if sum(weight(key, timings) for key in items) <= cap:
            return [items]
        direct, children = [], {}
        for key in items:
            parts = key[1].split("::")
            if len(parts) == depth + 1:
                direct.append(key)
            else:
                children.setdefault(parts[depth], []).append(key)
        groups = leaves(direct, 0) if direct else []
        for _, child in sorted(children.items()):
            groups += split(child, depth + 1)
        return groups
    binaries = {}
    for key in sorted(keys):
        binaries.setdefault(key[0], []).append(key)
    return [group for _, items in sorted(binaries.items()) for group in split(items, 0)]


def plan(inventory, platform, timings=None):
    if platform not in PLATFORMS:
        raise ValueError(f"unsupported platform: {platform}")
    timings = timings or {}
    lanes = {lane: [] for lane in LANES}
    pool = []
    for key, ignored in cases(inventory).items():
        binary, name = key
        if ignored:
            if legacy_stress(binary, name, platform):
                lanes["stress"].append(key)
        elif binary == "willow::integration" and name == EXAMPLE:
            lanes["examples"].append(key)
        else:
            pool.append(key)
    # Every other test is balanced across the core and integration lanes, so
    # no lane holds whole test binaries the slowest runner cannot finish.
    # Longest estimated processing time first, with stable tie breaking.
    # O(T log T + U log S), O(T + S) memory; each test is assigned exactly once.
    shards = [lane for lane in LANES if lane == "core" or lane.startswith("integration-")]
    total = sum(weight(key, timings) for key in pool)
    groups = units(pool, timings, total / (len(shards) * 16))
    pending = [(0.0, lane) for lane in shards]
    heapq.heapify(pending)
    for cost, group in sorted(((sum(weight(key, timings) for key in group), group) for group in groups),
                              key=lambda item: (-item[0], item[1])):
        total, lane = heapq.heappop(pending)
        lanes[lane].extend(group)
        heapq.heappush(pending, (total + cost, lane))
    return {lane: sorted(items) for lane, items in lanes.items()}


def verify(inventory, lanes, platform):
    original = cases(inventory)
    expected = Counter(key for key, ignored in original.items()
                       if not ignored or legacy_stress(*key, platform))
    actual = Counter(tuple(key) for items in lanes.values() for key in items)
    if expected != actual:
        raise ValueError(f"coverage mismatch: missing={expected - actual}, extra={actual - expected}")
    if lanes["examples"] != [("willow::integration", EXAMPLE)]:
        raise ValueError("example audit must run exactly once in its own lane")
    if not lanes["stress"] or any(not original[tuple(key)] for key in lanes["stress"]):
        raise ValueError("stress lane must preserve the ignored stress selection")


def expression(keys, candidates=None):
    """A nextest filter selecting exactly `keys` among `candidates`.

    Whole binaries, whole `::` subtrees and the tests directly inside one
    module collapse to one predicate each, so the filter stays short (nextest
    parses it recursively; thousands of terms overflow Windows' 1 MiB main
    stack). O(C * D) for C candidate tests of path depth D."""
    selected = set(keys)
    candidates = selected if candidates is None else set(candidates) | selected
    by_binary = {}
    for binary, name in candidates:
        if not re.fullmatch(r"[A-Za-z0-9_]+(::[A-Za-z0-9_]+)*", name):
            raise ValueError(f"unexpected test name: {name}")
        by_binary.setdefault(binary, []).append(name)

    def leaves(binary, names, at, start):
        # Selected tests among `names`, the tests directly inside one module
        # whose leaf names share their first `at` characters.
        chosen = [name for name in names if (binary, name) in selected]
        if not chosen:
            return []
        if len(chosen) == len(names) and (len(names) > 1 or at == 0):
            stem = names[0].rsplit("::", 1)[-1][:at]
            return [f"test(/^{start}{stem}[^:]{'+' if at == 0 else '*'}$/)"]
        terms, buckets = [], {}
        for name in names:
            leaf = name.rsplit("::", 1)[-1]
            if len(leaf) == at:
                terms += [f"test(={name})"] if (binary, name) in selected else []
            else:
                buckets.setdefault(leaf[at], []).append(name)
        for _, bucket in sorted(buckets.items()):
            terms += leaves(binary, bucket, at + 1, start)
        return terms

    def node(binary, names, depth, prefix):
        # Returns predicates selecting this node's selected tests.
        chosen = [name for name in names if (binary, name) in selected]
        if not chosen:
            return []
        if len(chosen) == len(names):
            return [f"test(/^{prefix}::/)"] if prefix else [None]
        direct, children = [], {}
        for name in names:
            parts = name.split("::")
            if len(parts) == depth + 1:
                direct.append(name)
            else:
                children.setdefault(parts[depth], []).append(name)
        terms = []
        start = prefix + "::" if prefix else ""
        terms += leaves(binary, direct, 0, start)
        for child, child_names in sorted(children.items()):
            terms += node(binary, child_names, depth + 1, f"{prefix}::{child}" if prefix else child)
        return terms

    parts = []
    for binary, names in sorted(by_binary.items()):
        terms = node(binary, sorted(names), 0, "")
        if terms == [None]:
            parts.append(f"binary_id(={binary})")
        elif terms:
            parts.append(f"(binary_id(={binary}) & ({' | '.join(terms)}))")
    return " | ".join(parts) or "none()"


def invoke(args, output=None):
    started = time.monotonic()
    print("CI_PHASE_START", json.dumps(args), flush=True)
    result = subprocess.run(args, stdout=subprocess.PIPE if output else None, check=False)
    if output:
        Path(output).write_bytes(result.stdout)
    print(f"CI_PHASE_END elapsed_s={time.monotonic()-started:.3f} exit={result.returncode}", flush=True)
    if result.returncode:
        raise SystemExit(result.returncode)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("prepare", "run"))
    parser.add_argument("--platform", required=True, choices=PLATFORMS)
    parser.add_argument("--directory", type=Path, default=Path("target/ci-plan"))
    parser.add_argument("--lane", choices=LANES)
    parser.add_argument("--timings", type=Path)
    parser.add_argument("--archive", type=Path)
    args = parser.parse_args()
    args.directory.mkdir(parents=True, exist_ok=True)
    # Archive consumers use the runtime archive shipped alongside test binaries.
    # Only explicit runtime-development fixtures and Rust bridges invoke Cargo.
    reuse = ["--archive-file", str(args.archive), "--workspace-remap", os.getcwd(), "--extract-to", os.getcwd(), "--extract-overwrite"] if args.archive else ["--locked", "--workspace"]
    if args.action == "prepare":
        inventory_path = args.directory / "inventory.json"
        invoke(["cargo", "nextest", "list", *reuse, "--message-format", "json"], inventory_path)
        inventory = json.loads(inventory_path.read_text(encoding="utf-8"))
        timings = json.loads(args.timings.read_text(encoding="utf-8")) if args.timings else {}
        lanes = plan(inventory, args.platform, timings)
        verify(inventory, lanes, args.platform)
        # Lanes list with --run-ignored all: every inventoried test is a candidate.
        universe = set(cases(inventory))
        base = Path(".config/nextest.toml").read_text(encoding="utf-8")
        for lane, selected in lanes.items():
            config = args.directory / f"{lane}.toml"
            # Add a profile inheriting ci. Keep all global overrides via profile ci.
            config.write_text(base.replace("[profile.ci]\n", "[profile.ci]\ndefault-filter = " + json.dumps(expression(selected, universe)) + "\n", 1))
            listed = args.directory / f"{lane}.json"
            invoke(["cargo", "nextest", "list", *reuse, "--config-file", str(config),
                    "--profile", "ci", "--message-format", "json", "--run-ignored", "all"], listed)
            if set(cases(json.loads(listed.read_text(encoding="utf-8")), matched=True)) != set(selected):
                raise ValueError(f"nextest selector mismatch: {lane}")
        (args.directory / "plan.json").write_text(json.dumps(lanes, indent=2))
        print(json.dumps({"platform": args.platform, "counts": {k: len(v) for k, v in lanes.items()}}))
    else:
        if not args.lane:
            parser.error("run requires --lane")
        invoke(["cargo", "nextest", "run", *reuse, "--config-file", str(args.directory / f"{args.lane}.toml"),
                "--profile", "ci", "--run-ignored", "all", "--no-tests", "fail"])


if __name__ == "__main__":
    main()
