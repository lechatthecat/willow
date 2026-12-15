//! Human coordinates belong to the captured revision, never the live filesystem.
use super::{SemanticDiff, Side, tree::Tree};
use crate::ai::direct::SourceIndex;
use std::collections::BTreeMap;

type Ranges = BTreeMap<String, BTreeMap<(usize, usize), Option<PositionRange>>>;

#[derive(Debug, Default)]
pub(super) struct HumanLocations {
    base: Ranges,
    target: Ranges,
    #[cfg(test)]
    work: (usize, usize, usize),
}

#[derive(Debug, PartialEq, Eq)]
struct PositionRange {
    start: (usize, usize),
    end: (usize, usize),
}

impl HumanLocations {
    pub(super) fn new(report: &SemanticDiff, base: &Tree, target: &Tree) -> Self {
        let mut result = Self::default();
        for cause in report.changes.iter().flat_map(|change| &change.cause) {
            if let (Some(side), Some(location)) = (cause.side, &cause.location) {
                result.add(side, &location.path, location.start, location.end);
            }
        }
        if let Some(assumptions) = &report.summary.assumptions {
            for (side, functions) in [
                (Side::Base, &assumptions.base),
                (Side::Target, &assumptions.target),
            ] {
                for evidence in functions.values().flat_map(|contracts| contracts.values()) {
                    if let Some(location) = &evidence.location
                        && let Some(path) = &location.path
                    {
                        result.add(side, path, location.start, location.end);
                    }
                }
            }
        }
        result.resolve(base, target);
        result
    }

    fn add(&mut self, side: Side, path: &str, start: usize, end: usize) {
        let ranges = match side {
            Side::Base => &mut self.base,
            Side::Target => &mut self.target,
        };
        if let Some(spans) = ranges.get_mut(path) {
            spans.entry((start, end)).or_insert(None);
        } else {
            ranges.insert(path.into(), [((start, end), None)].into());
        }
    }

    fn resolve(&mut self, base: &Tree, target: &Tree) {
        for (files, tree) in [(&mut self.base, base), (&mut self.target, target)] {
            for (path, ranges) in files {
                let source = tree
                    .get(path)
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .or_else(|| crate::ai::bundled_source(path));
                let Some(source) = source else { continue };
                // Index each referenced file once; deduplicate spans shared by
                // caller chains and assumptions. Discard source text afterward.
                #[cfg(test)]
                {
                    self.work.0 += 1;
                    self.work.1 += source.len();
                    self.work.2 += ranges.len() * 2;
                }
                let index = SourceIndex::new(source.to_owned());
                for (&(start, end), position) in ranges {
                    if start <= end
                        && let (Ok(start), Ok(end)) = (index.position(start), index.position(end))
                    {
                        *position = Some(PositionRange { start, end });
                    }
                }
            }
        }
    }

    pub(super) fn format(
        &self,
        side: Option<Side>,
        location: Option<(&str, usize, usize)>,
    ) -> String {
        let (path, start, end) = location.unwrap_or(("?", 0, 0));
        let files = match side {
            Some(Side::Base) => Some(&self.base),
            Some(Side::Target) => Some(&self.target),
            None => None,
        };
        let position = files
            .and_then(|files| files.get(path))
            .and_then(|ranges| ranges.get(&(start, end)))
            .and_then(Option::as_ref);
        let Some(PositionRange { start, end }) = position else {
            return format!("{path} (source location unavailable)");
        };
        // Ends remain exclusive, matching the underlying source spans.
        let mut result = format!("{path}:{}:{}", start.0, start.1);
        if end.0 != start.0 {
            result.push_str(&format!("-{}:{}", end.0, end.1));
        } else if end.1 != start.1 {
            result.push_str(&format!("-{}", end.1));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai::verify::semantic_diff::{Cause, CauseCertainty, Sides};
    use crate::ai::{
        Location,
        assumptions::{AssumedEffect, Assumption, AssumptionKind, AssumptionLocation},
    };

    #[test]
    fn semantic_diff_location_span_matrix() {
        // Expected values are literal editor coordinates, not computed through
        // the implementation under test. Include newline boundaries and EOF.
        for (source, start, end, expected) in [
            ("abc", 0, 0, "1:1"),
            ("abc", 0, 1, "1:1-2"),
            ("abc", 1, 3, "1:2-4"),
            ("abc", 3, 3, "1:4"),
            ("", 0, 0, "1:1"),
            ("a\nbc", 2, 4, "2:1-3"),
            ("a\nbc", 0, 4, "1:1-2:3"),
            ("a\nbc", 0, 2, "1:1-2:1"),
            ("a\n", 2, 2, "2:1"),
            ("\n\nabc", 2, 5, "3:1-4"),
            ("a\r\nbc", 3, 5, "2:1-3"),
            ("a\r\nbc", 0, 5, "1:1-2:3"),
            ("a\r\n", 3, 3, "2:1"),
            ("a\r\nb\nc", 4, 6, "2:2-3:2"),
            ("日本😀x", 6, 11, "1:3-5"),
            ("日本\r\n😀x", 8, 13, "2:1-3"),
            ("日本\r\n😀x", 3, 12, "1:2-2:2"),
            ("\tfoo", 1, 4, "1:2-5"),
            ("e\u{301}x", 3, 4, "1:3-4"),
            ("\r\n\r\nx", 4, 5, "3:1-2"),
        ] {
            let tree = [("main.wi".into(), source.as_bytes().to_vec())].into();
            let mut locations = HumanLocations::default();
            locations.add(Side::Target, "main.wi", start, end);
            locations.resolve(&Tree::new(), &tree);
            assert_eq!(
                locations.format(Some(Side::Target), Some(("main.wi", start, end))),
                format!("main.wi:{expected}"),
                "{source:?}, {start}..{end}",
            );
        }
    }

    #[test]
    fn semantic_diff_location_unavailable_is_explicit() {
        let tree = [
            ("unicode.wi".into(), "日".as_bytes().to_vec()),
            ("invalid.wi".into(), vec![255]),
        ]
        .into();
        let mut locations = HumanLocations::default();
        for (path, start, end) in [
            ("missing.wi", 0, 2),
            ("invalid.wi", 0, 1),
            ("unicode.wi", 1, 3),
            ("unicode.wi", 0, 4),
            ("unicode.wi", 3, 0),
        ] {
            locations.add(Side::Base, path, start, end);
        }
        locations.resolve(&tree, &Tree::new());
        for (path, spans) in &locations.base {
            for &(start, end) in spans.keys() {
                assert_eq!(
                    locations.format(Some(Side::Base), Some((path, start, end))),
                    format!("{path} (source location unavailable)")
                );
            }
        }
        assert_eq!(
            locations.format(None, None),
            "? (source location unavailable)"
        );
    }

    #[test]
    fn semantic_diff_locations_keep_revision_and_wire_evidence() {
        let base = "pub fn main() { println(1); }";
        let target = "// shifted\r\n// 日本\r\npub fn main() {}";
        let (a, b) = super::super::tests::captures(base, target);
        let mut report = super::super::compare(&a, &b, false).unwrap();
        let base_tree = [("main.wi".into(), base.as_bytes().to_vec())].into();
        let target_tree = [("main.wi".into(), target.as_bytes().to_vec())].into();
        // Also exercise an assumption on each revision at the same byte offset.
        let assumption = Assumption {
            effect: AssumedEffect::NoIo,
            function: "main.wi::function::main#0".into(),
            kind: AssumptionKind::Assumption,
            location: Some(AssumptionLocation {
                display: None,
                path: Some("main.wi".into()),
                start: 15,
                end: 18,
            }),
        };
        let evidence = [(
            "main.wi::function::main#0".into(),
            [("no_io".into(), assumption)].into(),
        )]
        .into();
        report.summary.assumptions = Some(Sides {
            base: evidence,
            target: Default::default(),
        });
        let mut target_assumption = report.summary.assumptions.as_ref().unwrap().base.clone();
        target_assumption
            .values_mut()
            .next()
            .unwrap()
            .values_mut()
            .next()
            .unwrap()
            .location
            .as_mut()
            .unwrap()
            .end = 15;
        report.summary.assumptions.as_mut().unwrap().target = target_assumption;
        let wire = serde_json::to_value(&report).unwrap();
        report.human_locations = HumanLocations::new(&report, &base_tree, &target_tree);
        assert_eq!(serde_json::to_value(&report).unwrap(), wire);
        let text = report.human(true);
        assert!(text.contains("assumption at main.wi:1:16-19"), "{text}");
        assert!(text.contains("assumption at main.wi:2:4"), "{text}");
        assert!(text.contains("    main.wi:1:17-24\n"), "{text}");
        assert!(!report.human(false).contains("    main.wi:"));
        // Captured coordinates remain usable after the capture's scratch tree
        // has gone away; unknown-side evidence cannot borrow another revision.
        report.changes[0].cause.push(Cause {
            certainty: CauseCertainty::MissingSource,
            chain: vec![],
            effect: vec![],
            side: None,
            location: Some(Location {
                display: None,
                path: "main.wi".into(),
                start: 15,
                end: 18,
            }),
        });
        assert!(
            report
                .human(true)
                .contains("main.wi (source location unavailable)")
        );
    }

    #[test]
    fn semantic_diff_location_index_work_is_per_unique_file_and_span() {
        for n in [8, 32, 128] {
            for files in [1, 4] {
                let source = "日x\r\n".repeat(n);
                let mut tree = Tree::new();
                let mut locations = HumanLocations::default();
                for file in 0..files {
                    let path = format!("module{file}.wi");
                    tree.insert(path.clone(), source.as_bytes().to_vec());
                    for span in 0..n {
                        for _ in 0..n {
                            locations.add(Side::Target, &path, span * 6, span * 6 + 4);
                        }
                    }
                }
                locations.resolve(&Tree::new(), &tree);
                assert_eq!(locations.work, (files, files * source.len(), files * n * 2));
                assert!(
                    locations
                        .target
                        .values()
                        .flat_map(|spans| spans.values())
                        .all(Option::is_some)
                );
                println!(
                    "location index n={n} files={files} source_bytes={} endpoint_lookups={}",
                    locations.work.1, locations.work.2
                );
            }
        }
    }
}
