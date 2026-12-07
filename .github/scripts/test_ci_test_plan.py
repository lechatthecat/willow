import copy
from pathlib import Path
import re
import unittest

from ci_test_plan import EXAMPLE, cases, expression, plan, verify


def inventory(count=100):
    suites = {}
    for binary, tests in {
        "willow::integration": [(f"module::case_{n}", False) for n in range(count)] + [(EXAMPLE, False), ("manual", True)],
        "willow_compiler": [("unit_test", False), ("manual_unit", True)],
        "willow_runtime": [("gc::stress_viewpoint_tests::stress_region_" + suffix, True)
                           for suffix in ("01", "05", "07", "08")] + [("runtime_test", False)],
    }.items():
        suites[binary] = {"testcases": {name: {"ignored": ignored, "filter-match": {"status": "matches"}}
                                      for name, ignored in tests}}
    return {"rust-suites": suites}


class PlanTests(unittest.TestCase):
    def test_deadline_exempt_binaries_have_no_direct_subprocess_bypasses(self):
        root = Path(__file__).resolve().parents[2]
        files = list((root / "tests/integration").rglob("*.rs"))
        files += [root / "tests" / (name + ".rs") for name in
                  ("continuation_calls", "parallel_query", "source_root_lifetimes", "spawn_argument_order")]
        # Process creation is centralized. The process module alone contains a
        # deliberate inherited-group descendant for termination regression tests.
        for path in files:
            if path.name == "process.rs": continue
            with self.subTest(path=str(path.relative_to(root))):
                self.assertIsNone(re.search(r"\.(?:output|status|spawn)\s*\(\s*\)|SharedChild", path.read_text(encoding="utf-8")))

    def test_four_ci_targets_preserve_native_inventory_and_stress_policy(self):
        for target, platform in [("x86_64-unknown-linux-gnu", "Linux"),
                                 ("aarch64-apple-darwin", "macOS"),
                                 ("x86_64-apple-darwin", "macOS"),
                                 ("x86_64-pc-windows-msvc", "Windows")]:
            with self.subTest(target=target):
                data = inventory()
                # Different platform inventories remain distinct, not a union
                # that silently invents unavailable platform tests.
                data["rust-suites"]["willow::integration"]["testcases"][target] = {"ignored": False}
                lanes = plan(data, platform)
                verify(data, lanes, platform)
                self.assertEqual(len(lanes["stress"]), 4 if platform == "Linux" else 3)
                self.assertFalse(any("manual" in name for keys in lanes.values() for _, name in keys))

    def test_missing_duplicate_and_unexpected_cases_fail_closed(self):
        data = inventory()
        baseline = plan(data, "Linux")
        for mutation in ("missing", "duplicate", "unexpected", "missing-example", "missing-stress"):
            lanes = copy.deepcopy(baseline)
            if mutation == "missing": lanes["core"].pop()
            if mutation == "duplicate": lanes["integration-1"].append(lanes["core"][0])
            if mutation == "unexpected": lanes["core"].append(("other", "other"))
            if mutation == "missing-example": lanes["examples"].clear()
            if mutation == "missing-stress": lanes["stress"].clear()
            with self.subTest(mutation=mutation), self.assertRaises(ValueError):
                verify(data, lanes, "Linux")

    def test_deterministic_balancing_and_linear_assignment_counts(self):
        for count in (100, 1000, 10000):
            data = inventory(count)
            lanes = plan(data, "Linux")
            verify(data, lanes, "Linux")
            shards = [len(lanes[f"integration-{n}"]) for n in range(1, 5)]
            self.assertEqual(sum(shards), count)
            # Lanes take whole prefix groups of at most total/64 weight;
            # longest-first assignment keeps them within one group.
            self.assertLessEqual(max(shards) - min(shards), max(1, count // 64))
            self.assertEqual(lanes, plan(data, "Linux"))

    def test_measured_long_tests_are_spread_between_lanes(self):
        timings = {f"module::case_{n}": 100 for n in range(4)}
        lanes = plan(inventory(20), "Linux", timings)
        for n in range(1, 5):
            self.assertEqual(sum(name in timings for _, name in lanes[f"integration-{n}"]), 1)

    def test_selection_uses_exact_binary_and_test_names(self):
        self.assertEqual(expression([]), "none()")
        universe = [("willow::integration", name) for name in ("m::a", "m::b", "m::n::c", "top")]
        universe.append(("other", "x"))
        pick = lambda *names: expression([("willow::integration", n) for n in names], universe)
        self.assertEqual(pick("m::a"), "(binary_id(=willow::integration) & (test(=m::a)))")
        # Whole subtrees, direct module tests and whole binaries collapse.
        self.assertEqual(pick("m::n::c"), "(binary_id(=willow::integration) & (test(/^m::n::/)))")
        self.assertEqual(pick("m::a", "m::b"), "(binary_id(=willow::integration) & (test(/^m::[^:]+$/)))")
        self.assertEqual(pick("m::a", "m::b", "m::n::c", "top"), "binary_id(=willow::integration)")
        with self.assertRaises(ValueError):
            expression([("b", "bad name")])

    def test_filter_size_is_bounded_by_prefix_groups_not_tests(self):
        # nextest parses filters recursively: a term per test overflowed the
        # 1 MiB Windows main stack. Shard filters must grow with modules only.
        for count in (100, 1000, 10000):
            data = inventory(0)
            for module in range(50):
                data["rust-suites"]["willow::integration"]["testcases"].update(
                    {f"m{module}::s::case_{n}": {"ignored": False, "filter-match": {"status": "matches"}}
                     for n in range(count // 50)})
            lanes = plan(data, "Linux")
            verify(data, lanes, "Linux")
            universe = set(cases(data))
            for lane, keys in lanes.items():
                with self.subTest(count=count, lane=lane):
                    self.assertLessEqual(expression(keys, universe).count("test("), 200)

    def test_matched_inventory_excludes_skipped_tests(self):
        data = inventory(1)
        data["rust-suites"]["willow_compiler"]["testcases"]["unit_test"]["filter-match"] = {"status": "mismatch"}
        self.assertNotIn(("willow_compiler", "unit_test"), cases(data, matched=True))


if __name__ == "__main__":
    unittest.main()
