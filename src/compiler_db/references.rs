//! Compiler-owned symbol-use and reverse-reference queries. Coordinates are
//! payloads only; keys use semantic owners and declaration-local ordinals.
use super::incremental::SyntaxQueries;
use crate::ai::{Location, symbols::Reference};
use anyhow::Result;
use std::collections::{BTreeMap, HashMap};

#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) struct SymbolId(pub String);
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(crate) struct SymbolUseId {
    pub(crate) owner: SymbolId,
    pub(crate) ordinal: usize,
}

/// A sweep assigns innermost semantic owners in O((N+R) log(N+R)) time.
/// Offsets select ownership in this revision but are never returned as keys.
pub(crate) fn owners(points: &[Location], ranges: &[(Location, String)]) -> Vec<String> {
    let mut events = Vec::with_capacity(points.len() + 2 * ranges.len());
    for (i, (location, _)) in ranges.iter().enumerate() {
        events.push((location.path.as_str(), location.start, 1u8, i));
        events.push((location.path.as_str(), location.end, 0u8, i));
    }
    for (i, location) in points.iter().enumerate() {
        events.push((location.path.as_str(), location.start, 2u8, i));
    }
    events.sort_unstable();
    let mut active = BTreeMap::new();
    let mut path = "";
    let mut result = vec![String::new(); points.len()];
    for (current, _, kind, i) in events {
        if path != current {
            active.clear();
            path = current;
        }
        if kind == 2 {
            result[i] = serde_json::to_string(&(
                current,
                active
                    .first_key_value()
                    .map(|(_, owner)| *owner)
                    .unwrap_or("module"),
            ))
            .expect("owner serializes");
        } else {
            let (location, owner) = &ranges[i];
            let key = (std::cmp::Reverse(location.start), location.end, i);
            if kind == 1 {
                active.insert(key, owner.as_str());
            } else {
                active.remove(&key);
            }
        }
    }
    result
}

#[derive(Default)]
pub(crate) struct ReferenceQueries {
    tracking: std::cell::RefCell<std::rc::Weak<std::cell::RefCell<SyntaxQueries>>>,
}
impl ReferenceQueries {
    pub(crate) fn set_tracking(&self, syntax: &std::rc::Rc<std::cell::RefCell<SyntaxQueries>>) {
        *self.tracking.borrow_mut() = std::rc::Rc::downgrade(syntax);
    }
    pub(crate) fn capture(
        &self,
        references: Vec<Reference>,
        ranges: &[(Location, String)],
    ) -> Result<Vec<Reference>> {
        let Some(syntax) = self.tracking.borrow().upgrade() else {
            return Ok(references);
        };
        let points: Vec<_> = references.iter().map(|r| r.location.clone()).collect();
        let owners = owners(&points, ranges);
        let mut ordinals = HashMap::<String, usize>::new();
        let mut uses = Vec::new();
        let mut members = BTreeMap::<SymbolId, Vec<SymbolUseId>>::new();
        for (reference, owner) in references.iter().zip(owners) {
            let ordinal = ordinals.entry(owner.clone()).or_default();
            let id = SymbolUseId {
                owner: SymbolId(owner),
                ordinal: *ordinal,
            };
            *ordinal += 1;
            members
                .entry(SymbolId(reference.target.clone()))
                .or_default()
                .push(id.clone());
            uses.push((id, serde_json::to_value(reference)?));
        }
        let mut syntax = syntax.borrow_mut();
        syntax.capture_references(uses, &members)?;
        for symbol in members.keys() {
            syntax.read_references(symbol.clone())?;
        }
        // All query dependencies are still evaluated above. The presentation
        // payload already exists in typed form; encoding and decoding it again
        // would rebuild an identical tree solely to sort it. Target is part of
        // the stable sort key, so bypassing target grouping preserves ties.
        Ok(Self::sorted(references))
    }
    /// A retained-snapshot patch carries only affected owners' references;
    /// unchanged owners keep theirs in the retained snapshot. Capturing this
    /// partial inventory would mark every other use removed, so the tracked
    /// reference table keeps its last complete inventory instead.
    pub(crate) fn patch(references: Vec<Reference>) -> Vec<Reference> {
        Self::sorted(references)
    }
    fn sorted(mut result: Vec<Reference>) -> Vec<Reference> {
        result.sort_by(|a, b| {
            (
                &a.location.path,
                a.location.start,
                a.location.end,
                &a.target,
                &a.role,
            )
                .cmp(&(
                    &b.location.path,
                    b.location.start,
                    b.location.end,
                    &b.target,
                    &b.role,
                ))
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn capture_decoding_oracle(
        syntax: &mut SyntaxQueries,
        references: &[Reference],
        ranges: &[(Location, String)],
    ) -> Vec<Reference> {
        let points: Vec<_> = references.iter().map(|r| r.location.clone()).collect();
        let owners = owners(&points, ranges);
        let mut ordinals = HashMap::<String, usize>::new();
        let mut uses = Vec::new();
        let mut wires = HashMap::new();
        let mut members = BTreeMap::<SymbolId, Vec<SymbolUseId>>::new();
        for (reference, owner) in references.iter().zip(owners) {
            let ordinal = ordinals.entry(owner.clone()).or_default();
            let id = SymbolUseId {
                owner: SymbolId(owner),
                ordinal: *ordinal,
            };
            *ordinal += 1;
            members
                .entry(SymbolId(reference.target.clone()))
                .or_default()
                .push(id.clone());
            let wire = serde_json::to_value(reference).unwrap();
            wires.insert(id.clone(), wire.clone());
            uses.push((id, wire));
        }
        syntax.capture_references(uses, &members).unwrap();
        let mut decoded = Vec::new();
        for symbol in members.keys() {
            let semantic = syntax.references(symbol.clone()).unwrap();
            assert_eq!(semantic.len(), members[symbol].len());
            for (id, value) in members[symbol].iter().zip(semantic) {
                let wire = &wires[id];
                let mut canonical = wire.clone();
                canonical.as_object_mut().unwrap().remove("location");
                assert_eq!(value, canonical);
                decoded.push(serde_json::from_value(wire.clone()).unwrap());
            }
        }
        ReferenceQueries::sorted(decoded)
    }

    #[test]
    fn reference_capture_keeps_query_dependencies_without_redecoding_typed_payloads() {
        use crate::compiler_db::incremental::COMPACT_DECODINGS;
        use crate::parser::ast::Type;
        use std::{cell::RefCell, rc::Rc};
        for count in [1usize, 8, 64, 256] {
            let input: Vec<_> = (0..count)
                .map(|i| Reference {
                    identity: Some(crate::ai::SymbolIdentity {
                        package: crate::package::PackageIdentity {
                            name: "package".into(),
                            version: "1.0.0".into(),
                            revision: None,
                            source: crate::package::PackageSourceIdentity::Path {
                                path: "library".into(),
                            },
                        },
                        module: "module".into(),
                        symbol: format!("symbol{i}"),
                    }),
                    target: format!("target{}", i % 3),
                    location: Location {
                        path: if i.is_multiple_of(2) { "a" } else { "b" }.into(),
                        start: 10,
                        end: 11,
                        display: Some(Box::new(crate::ai::DisplayPosition {
                            line: 1,
                            column: 11,
                        })),
                    },
                    role: "call".into(),
                    ty: Some(Type::Generic(
                        "Box".into(),
                        vec![Type::Named(format!("Type{i}"))],
                    )),
                })
                .collect();
            let ranges = vec![
                (
                    Location {
                        path: "a".into(),
                        start: 0,
                        end: 2000,
                        display: None,
                    },
                    "function:outer".into(),
                ),
                (
                    Location {
                        path: "a".into(),
                        start: 5,
                        end: 1500,
                        display: None,
                    },
                    "function:inner".into(),
                ),
            ];
            let mut moved = input.clone();
            for reference in &mut moved {
                reference.location.start += 100;
                reference.location.end += 100;
                reference.location.display.as_mut().unwrap().column += 100;
            }
            let mut retargeted = moved.clone();
            retargeted[0].target = "replacement".into();
            retargeted[0].role = "read".into();
            let deleted = retargeted[1..].to_vec();
            let mut actual = SyntaxQueries::default().candidate().unwrap();
            let mut oracle = SyntaxQueries::default().candidate().unwrap();
            for references in [input.clone(), moved, retargeted, deleted, vec![], input] {
                let syntax = Rc::new(RefCell::new(actual.candidate().unwrap()));
                let query = ReferenceQueries::default();
                query.set_tracking(&syntax);
                COMPACT_DECODINGS.set(0);
                let result = query.capture(references.clone(), &ranges).unwrap();
                assert_eq!(
                    COMPACT_DECODINGS.get(),
                    0,
                    "capture decoded checked payloads: count={count}"
                );
                let mut expected_queries = oracle.candidate().unwrap();
                COMPACT_DECODINGS.set(0);
                let expected = capture_decoding_oracle(&mut expected_queries, &references, &ranges);
                assert_eq!(
                    COMPACT_DECODINGS.get(),
                    references.len(),
                    "oracle decodes one canonical record per occurrence"
                );
                assert_eq!(result, expected);
                assert_eq!(
                    serde_json::to_vec(&result).unwrap(),
                    serde_json::to_vec(&expected).unwrap()
                );
                assert_eq!(
                    syntax.borrow().stats(),
                    expected_queries.stats(),
                    "query evaluation and dependency counters must match exactly"
                );
                for target in ["target0", "target1", "target2", "replacement"] {
                    assert_eq!(
                        syntax
                            .borrow_mut()
                            .references(SymbolId(target.into()))
                            .unwrap(),
                        expected_queries
                            .references(SymbolId(target.into()))
                            .unwrap()
                    );
                }
                actual = Rc::try_unwrap(syntax).ok().unwrap().into_inner();
                oracle = expected_queries;
            }
        }
    }

    #[test]
    fn review_owner_identity_is_stable_across_offsets_and_nested_ranges() {
        let location = |path: &str, start, end| Location {
            display: None,
            path: path.into(),
            start,
            end,
        };
        for shift in [0, 10, 1000] {
            let ranges = vec![
                (location("a", shift, shift + 100), "class:C".into()),
                (
                    location("a", shift + 10, shift + 30),
                    "class:C/method:f".into(),
                ),
                (
                    location("a", shift + 40, shift + 80),
                    "class:C/method:g".into(),
                ),
                (location("b", shift, shift + 100), "function:f".into()),
            ];
            let points = vec![
                location("a", shift + 11, shift + 12),
                location("a", shift + 31, shift + 32),
                location("a", shift + 41, shift + 42),
                location("b", shift + 11, shift + 12),
            ];
            let identities = owners(&points, &ranges);
            assert_eq!(
                identities,
                vec![
                    r#"["a","class:C/method:f"]"#,
                    r#"["a","class:C"]"#,
                    r#"["a","class:C/method:g"]"#,
                    r#"["b","function:f"]"#
                ]
            );
        }
    }
}
