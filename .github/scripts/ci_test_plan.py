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


def weight(name, timings):
    # Measured local representative costs: ordinary compile/run ~1.3-3.3 s;
    # a repeated codegen scaling test ~7 s; numerical release example ~22 s.
    # Exact timings supplied from prior JUnit runs supersede these seed costs.
    if name in timings:
        return max(float(timings[name]), 0.001)
    if name.startswith(("lexer::", "parser::")):
        return 0.01
    if "performance::test_leibniz" in name:
        return 22.0
    if name.startswith(("codegen_scaling::", "codegen_invariants::")):
        return 7.0
    return 2.0


def plan(inventory, platform, timings=None):
    if platform not in PLATFORMS:
        raise ValueError(f"unsupported platform: {platform}")
    lanes = {lane: [] for lane in LANES}
    integration = []
    for key, ignored in cases(inventory).items():
        binary, name = key
        if ignored:
            if legacy_stress(binary, name, platform):
                lanes["stress"].append(key)
        elif binary == "willow::integration":
            if name == EXAMPLE:
                lanes["examples"].append(key)
            else:
                integration.append(key)
        else:
            lanes["core"].append(key)
    # Longest estimated processing time first, with stable tie breaking.
    # O(T log T + T log S), O(T + S) memory; each test is assigned exactly once.
    pending = [(0.0, lane) for lane in LANES if lane.startswith("integration-")]
    heapq.heapify(pending)
    for key in sorted(integration, key=lambda k: (-weight(k[1], timings or {}), k)):
        total, lane = heapq.heappop(pending)
        lanes[lane].append(key)
        heapq.heappush(pending, (total + weight(key[1], timings or {}), lane))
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


def expression(keys):
    # Anchored exact predicates: avoid substring matches and shell argv limits.
    by_binary = {}
    for binary, name in keys:
        by_binary.setdefault(binary, []).append(name)
    return " | ".join(f"(binary_id(={binary}) & ({' | '.join(f'test(={n})' for n in names)}))"
                      for binary, names in sorted(by_binary.items())) or "none()"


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
    # Archive consumers never rebuild test binaries. The compiler's runtime
    # auto-build and fixture-specific Rust bridge builds remain unchanged.
    reuse = ["--archive-file", str(args.archive), "--workspace-remap", os.getcwd(), "--extract-to", os.getcwd(), "--extract-overwrite"] if args.archive else ["--locked", "--workspace"]
    if args.action == "prepare":
        inventory_path = args.directory / "inventory.json"
        invoke(["cargo", "nextest", "list", *reuse, "--message-format", "json"], inventory_path)
        inventory = json.loads(inventory_path.read_text(encoding="utf-8"))
        timings = json.loads(args.timings.read_text(encoding="utf-8")) if args.timings else {}
        lanes = plan(inventory, args.platform, timings)
        verify(inventory, lanes, args.platform)
        base = Path(".config/nextest.toml").read_text(encoding="utf-8")
        for lane, selected in lanes.items():
            config = args.directory / f"{lane}.toml"
            # Add a profile inheriting ci. Keep all global overrides via profile ci.
            config.write_text(base.replace("[profile.ci]\n", "[profile.ci]\ndefault-filter = " + json.dumps(expression(selected)) + "\n", 1))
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
