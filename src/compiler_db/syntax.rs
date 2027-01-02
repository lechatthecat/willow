//! Revision syntax correspondence. The artifact representation is flat for
//! executable syntax, so these passes do not recurse with expression depth.
use crate::id_collections::IdSet;
use crate::{
    diagnostics::Span,
    parser::ast::{BodyId, ExprId, Program},
};
use anyhow::Result;
use serde_json::Value;
use std::collections::{HashMap, HashSet};

type TokenPositions = HashMap<(crate::diagnostics::FileId, usize), (usize, usize, usize)>;
#[derive(Default, Debug)]
struct TokenBoundaries {
    starts: TokenPositions,
    ends: TokenPositions,
}

#[derive(Default, Debug)]
pub(crate) struct Correspondence {
    pub spans: HashMap<Span, Span>,
    pub unchanged: HashSet<BodyId>,
    pub unchanged_initializers: IdSet<ExprId>,
    token_ranges: Vec<(Span, Span)>,
    token_boundaries: TokenBoundaries,
}

mod key;
mod transport;

pub(crate) fn move_program(
    program: &Program,
    map: &dyn Fn(Span) -> Option<Span>,
) -> Result<Program> {
    let bytes = serde_json::to_vec(&transport::Mapped {
        value: program,
        map,
        ids: transport::Ids::Keep,
        tag_spans: false,
    })?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Serialized facts whose source locations are replaced by `map`.
pub(crate) fn located(
    value: &impl serde::Serialize,
    map: &dyn Fn(Span) -> Option<Span>,
) -> serde_json::Result<Value> {
    serde_json::to_value(transport::Mapped {
        value,
        map,
        ids: transport::Ids::Keep,
        tag_spans: false,
    })
}

/// Imported ASTs and their typed tables travel together. Rebind *keys* as
/// well as values and preserve the accepted declaration's root body identity.
/// The normal parser and artifact decoder pay no per-ID lookup cost.
pub(crate) fn rebind_body<T: serde::Serialize + serde::de::DeserializeOwned>(
    value: &T,
    foreign: BodyId,
    local: BodyId,
) -> Result<T> {
    use crate::parser::ast::PatternId;
    use std::cell::RefCell;
    let mut ids = HashMap::new();
    ids.insert(("willow::parser::BodyId", foreign.raw()), local.raw());
    let ids = RefCell::new(ids);
    let map = |name: &'static str, raw: u64| {
        if raw == 0 {
            return 0;
        }
        *ids.borrow_mut()
            .entry((name, raw))
            .or_insert_with(|| match name {
                "willow::parser::BodyId" => BodyId::fresh().raw(),
                "willow::parser::PatternId" => PatternId::fresh().raw(),
                _ => ExprId::fresh().raw(),
            })
    };
    let bytes = serde_json::to_vec(&transport::Mapped {
        value,
        map: &Some,
        ids: transport::Ids::Rebind(&map),
        tag_spans: false,
    })?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Structural artifacts still use their existing JSON wire; metadata is erased
/// while its Rust type is available, never by inspecting the resulting JSON.
pub(crate) fn semantic_artifact(value: &impl serde::Serialize) -> Result<Value> {
    Ok(serde_json::to_value(transport::Mapped {
        value,
        map: &|_| None,
        ids: transport::Ids::Erase,
        tag_spans: false,
    })?)
}

// Private artifact discriminant, emitted only by the typed transport above.
// Unlike historical coordinate-shape probing, this cannot erase ordinary data
// with fields named file_id/start/end/line/col.
const SPAN_TAG: &str = "$willow::syntax::Span";
pub(crate) fn artifact(value: impl serde::Serialize) -> serde_json::Result<Value> {
    serde_json::to_value(transport::Mapped {
        value: &value,
        map: &Some,
        ids: transport::Ids::Keep,
        tag_spans: true,
    })
}
pub(crate) fn decode_artifact<T: serde::de::DeserializeOwned>(
    mut value: Value,
) -> serde_json::Result<T> {
    tagged_spans(&mut value, &Some, true)?;
    serde_json::from_value(value)
}
fn tagged_spans(
    value: &mut Value,
    map: &dyn Fn(Span) -> Option<Span>,
    unwrap: bool,
) -> serde_json::Result<()> {
    match value {
        Value::Object(object) => {
            if let Some(wire) = object.get_mut(SPAN_TAG) {
                let span = serde_json::from_value(wire.clone())?;
                *wire = serde_json::to_value(map(span).unwrap_or(span))?;
                if unwrap {
                    *value = wire.take();
                }
            } else {
                for value in object.values_mut() {
                    tagged_spans(value, map, unwrap)?;
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                tagged_spans(value, map, unwrap)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Equality payloads are exact canonical bytes, not just a digest. JSON strings
/// here are the existing query table envelope, never an AST representation.
fn key_value(bytes: &[u8]) -> Value {
    Value::String(hex_key(bytes))
}
pub(crate) fn hex_key(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut text = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        text.push(char::from(HEX[usize::from(byte >> 4)]));
        text.push(char::from(HEX[usize::from(byte & 15)]));
    }
    text
}
fn encoded(value: &impl serde::Serialize, mode: key::Mode) -> Value {
    let (bytes, _) = key::encode(value, mode);
    key_value(&bytes)
}
pub(crate) fn semantic(value: &impl serde::Serialize) -> Value {
    encoded(value, key::Mode::default())
}
pub(crate) fn without_spans(value: &impl serde::Serialize) -> Value {
    encoded(
        value,
        key::Mode {
            ids: true,
            ..Default::default()
        },
    )
}
pub(crate) fn without_ids(value: &impl serde::Serialize) -> Vec<u8> {
    key::encode(
        value,
        key::Mode {
            spans: true,
            ..Default::default()
        },
    )
    .0
}
pub(crate) fn header(value: &impl serde::Serialize) -> Value {
    encoded(
        value,
        key::Mode {
            headers: true,
            ..Default::default()
        },
    )
}
pub(crate) fn spans(value: &impl serde::Serialize) -> Vec<Span> {
    key::encode(
        value,
        key::Mode {
            collect_spans: true,
            ..Default::default()
        },
    )
    .1
}
#[derive(Clone)]
pub(crate) struct Input {
    pub semantic: Value,
    pub spans: Vec<Span>,
}
pub(crate) fn input(value: &impl serde::Serialize) -> Input {
    input_mode(value, key::Mode::default())
}
pub(crate) fn header_input(value: &impl serde::Serialize, initializers: bool) -> Input {
    input_mode(
        value,
        key::Mode {
            headers: true,
            initializers,
            ..Default::default()
        },
    )
}
/// Specializations retain syntax identities in their dependency key: freshly
/// instantiated outputs must never be replayed against different node IDs.
pub(crate) fn identified_input(value: &impl serde::Serialize) -> Input {
    input_mode(
        value,
        key::Mode {
            ids: true,
            ..Default::default()
        },
    )
}
fn input_mode(value: &impl serde::Serialize, mode: key::Mode) -> Input {
    let (bytes, spans) = key::encode(
        value,
        key::Mode {
            collect_spans: true,
            ..mode
        },
    );
    Input {
        semantic: key_value(&bytes),
        spans,
    }
}

fn named<T>(
    old: &[T],
    new: &mut [T],
    name: impl Fn(&T) -> String,
    mut visit: impl FnMut(&T, &mut T),
) {
    let mut names = HashMap::new();
    for value in old {
        names
            .entry(name(value))
            .and_modify(|v| *v = None)
            .or_insert(Some(value));
    }
    let mut unique = HashSet::new();
    let mut duplicates = HashSet::new();
    for value in new.iter() {
        let key = name(value);
        if !unique.insert(key.clone()) {
            duplicates.insert(key);
        }
    }
    for value in new {
        let key = name(value);
        if !duplicates.contains(&key)
            && let Some(Some(previous)) = names.get(&key)
        {
            visit(previous, value);
        }
    }
}
impl Correspondence {
    fn metadata(&mut self, old: &impl serde::Serialize, new: &impl serde::Serialize) {
        self.spans.extend(spans(old).into_iter().zip(spans(new)));
    }
    fn retain<T: serde::Serialize + serde::de::DeserializeOwned>(&mut self, old: &T, new: &mut T) {
        let local: HashMap<_, _> = spans(old).into_iter().zip(spans(new)).collect();
        *new = self
            .remap_with_spans(old, &local)
            .expect("typed syntax relocation");
        self.spans.extend(local);
    }
    fn block(
        &mut self,
        old: &crate::parser::ast::Block,
        new: &mut crate::parser::ast::Block,
        contracts: bool,
    ) {
        self.token_ranges.push((old.span, new.span));
        if contracts && semantic(old) == semantic(new) {
            self.retain(old, new);
            self.unchanged.insert(old.id);
        } else {
            new.id = old.id;
        }
    }
    fn signature(
        &mut self,
        old: &impl serde::Serialize,
        new: &impl serde::Serialize,
        a: Span,
        b: Span,
        old_body: Option<Span>,
        new_body: Option<Span>,
    ) {
        self.spans.insert(a, b);
        let mode = key::Mode {
            headers: true,
            initializers: true,
            collect_spans: true,
            ..Default::default()
        };
        let (old_key, old_spans) = key::encode(old, mode);
        let (new_key, new_spans) = key::encode(new, mode);
        if old_key == new_key {
            self.spans.extend(old_spans.into_iter().zip(new_spans));
        }
        if let (Some(x), Some(y)) = (old_body, new_body) {
            self.token_ranges
                .push((Span { end: x.start, ..a }, Span { end: y.start, ..b }));
        }
    }
    pub(crate) fn reconcile(&mut self, old: &Program, new: &mut Program) {
        use crate::parser::ast::*;
        self.metadata(&old.module, &new.module);
        self.metadata(&old.imports, &new.imports);
        self.metadata(&old.type_uses, &new.type_uses);
        let name = |item: &Item| match item {
            Item::Effect(e) => format!("effect:{}", e.name),
            Item::Function(f) => format!("function:{}", f.name),
            Item::Class(c) => format!("class:{}", c.name),
            Item::Enum(e) => format!("enum:{}", e.name),
            Item::Interface(i) => format!("interface:{}", i.name),
        };
        named(&old.items, &mut new.items, name, |old, new| {
            match (old, new) {
                (Item::Function(a), Item::Function(b)) => {
                    self.signature(a, b, a.span, b.span, Some(a.body.span), Some(b.body.span));
                    let contracts = semantic(&(&a.requires, &a.ensures))
                        == semantic(&(&b.requires, &b.ensures));
                    if contracts {
                        self.retain(&a.requires, &mut b.requires);
                        self.retain(&a.ensures, &mut b.ensures);
                    }
                    self.block(&a.body, &mut b.body, contracts);
                }
                (Item::Class(a), Item::Class(b)) => {
                    self.spans.insert(a.span, b.span);
                    named(
                        &a.methods,
                        &mut b.methods,
                        |m| m.name.clone(),
                        |a, b| {
                            self.signature(
                                a,
                                b,
                                a.span,
                                b.span,
                                Some(a.body.span),
                                Some(b.body.span),
                            );
                            self.block(&a.body, &mut b.body, true);
                        },
                    );
                    for (a, b) in a.constructors.iter().zip(&mut b.constructors) {
                        self.signature(a, b, a.span, b.span, Some(a.body.span), Some(b.body.span));
                        self.block(&a.body, &mut b.body, true);
                    }
                    named(
                        &a.fields,
                        &mut b.fields,
                        |f| f.name.clone(),
                        |a, b| {
                            self.signature(a, b, a.span, b.span, None, None);
                            if let (Some(a), Some(b)) = (&a.initializer, &mut b.initializer)
                                && semantic(a) == semantic(b)
                            {
                                self.retain(a, b);
                                self.unchanged_initializers.insert(a.id());
                            }
                        },
                    );
                }
                (Item::Interface(a), Item::Interface(b)) => {
                    self.spans.insert(a.span, b.span);
                    named(
                        &a.methods,
                        &mut b.methods,
                        |m| m.name.clone(),
                        |a, b| {
                            self.signature(
                                a,
                                b,
                                a.span,
                                b.span,
                                a.default_body.as_ref().map(|b| b.span),
                                b.default_body.as_ref().map(|b| b.span),
                            );
                            if let (Some(a), Some(b)) = (&a.default_body, &mut b.default_body) {
                                self.block(a, b, true);
                            }
                        },
                    );
                }
                (Item::Effect(a), Item::Effect(b)) => {
                    self.spans.insert(a.span, b.span);
                    if semantic(a) == semantic(b) {
                        self.metadata(a, b);
                    }
                }
                (Item::Enum(a), Item::Enum(b)) => {
                    self.spans.insert(a.span, b.span);
                    if semantic(a) == semantic(b) {
                        self.metadata(a, b);
                    }
                }
                _ => unreachable!("declarations matched by kind"),
            }
        });
    }
}

impl Correspondence {
    pub(crate) fn map_tokens(&mut self, old: &[(String, Span)], new: &[(String, Span)]) {
        for (a, b) in self.token_ranges.drain(..) {
            let from = old.partition_point(|(_, span)| span.start < a.start);
            let to = old.partition_point(|(_, span)| span.start < a.end);
            let next_from = new.partition_point(|(_, span)| span.start < b.start);
            let next_to = new.partition_point(|(_, span)| span.start < b.end);
            let previous = &old[from..to];
            let current = &new[next_from..next_to];
            let prefix = previous
                .iter()
                .zip(current)
                .take_while(|(a, b)| a.0 == b.0)
                .count();
            // Compare disjoint tails, so identical ranges are visited only once.
            // No edit-distance table or search across repeated tokens is needed.
            let suffix = previous[prefix..]
                .iter()
                .rev()
                .zip(current[prefix..].iter().rev())
                .take_while(|(a, b)| a.0 == b.0)
                .count();
            let matched = previous[..prefix].iter().zip(&current[..prefix]).chain(
                previous[previous.len() - suffix..]
                    .iter()
                    .zip(&current[current.len() - suffix..]),
            );
            for ((_, a), (_, b)) in matched {
                self.spans.insert(*a, *b);
                self.token_boundaries
                    .ends
                    .insert((a.file_id, a.end), (b.end, b.line, b.col));
                self.token_boundaries
                    .starts
                    .insert((a.file_id, a.start), (b.start, b.line, b.col));
            }
        }
    }
    /// Rebase presentation metadata after semantic reuse. The semantic result
    /// retains its stable IDs while diagnostics and AI references follow edits.
    pub(crate) fn remap<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        value: &T,
    ) -> Result<T> {
        self.remap_with_spans(value, &HashMap::new())
    }

    pub(crate) fn remap_with_spans<T: serde::Serialize + serde::de::DeserializeOwned>(
        &self,
        value: &T,
        local: &HashMap<Span, Span>,
    ) -> Result<T> {
        let map = |old| {
            Some(
                local
                    .get(&old)
                    .copied()
                    .or_else(|| relocate_span(&self.spans, &self.token_boundaries, old))
                    .unwrap_or(old),
            )
        };
        let mut value = serde_json::to_value(transport::Mapped {
            value,
            map: &map,
            ids: transport::Ids::Keep,
            tag_spans: false,
        })?;
        tagged_spans(&mut value, &map, false)?;
        Ok(serde_json::from_value(value)?)
    }

    /// The current coordinates of one retained span, or `None` when it does
    /// not follow an unchanged token sequence.
    /// Files containing at least one relocated coordinate.
    pub(crate) fn moved_files(&self) -> HashSet<crate::diagnostics::FileId> {
        self.spans
            .iter()
            .filter(|(old, new)| old != new)
            .map(|(old, _)| old.file_id)
            .collect()
    }
    pub(crate) fn span(&self, old: Span) -> Option<Span> {
        relocate_span(&self.spans, &self.token_boundaries, old)
    }
}

fn relocate_span(
    spans: &HashMap<Span, Span>,
    boundaries: &TokenBoundaries,
    old: Span,
) -> Option<Span> {
    if let Some(new) = spans.get(&old) {
        return Some(*new);
    }
    let &(start, line, col) = boundaries
        .starts
        .get(&(old.file_id, old.start))
        .or_else(|| boundaries.ends.get(&(old.file_id, old.start)))?;
    let &(end, _, _) = boundaries
        .ends
        .get(&(old.file_id, old.end))
        .or_else(|| boundaries.starts.get(&(old.file_id, old.end)))?;
    // Analysis may narrow an AST range to several source tokens (for example
    // a member call before its first argument). Such ranges are not exact
    // AST/token spans, but both ends follow the already matched unchanged
    // token sequence.
    (start <= end).then_some(Span {
        start,
        end,
        line,
        col,
        ..old
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{
        ast::*,
        iter::{AstEvent, AstWalk},
    };

    #[test]
    fn narrowed_reference_ranges_follow_matched_token_boundaries() {
        let old = Span::new(10, 30, 1, 1);
        let new = Span::new(20, 40, 2, 1);
        let mut correspondence = Correspondence {
            token_ranges: vec![(old, new)],
            ..Default::default()
        };
        correspondence.map_tokens(
            &[
                ("member".into(), Span::new(12, 18, 1, 3)),
                ("arg".into(), Span::new(19, 22, 1, 10)),
            ],
            &[
                ("member".into(), Span::new(22, 28, 2, 3)),
                ("arg".into(), Span::new(29, 32, 2, 10)),
            ],
        );
        assert_eq!(
            correspondence.remap(&Span::new(12, 19, 1, 3)).unwrap(),
            Span::new(22, 29, 2, 3)
        );
        // An unmatched endpoint must not manufacture a source correspondence.
        assert_eq!(
            correspondence.remap(&Span::new(12, 17, 1, 3)).unwrap(),
            Span::new(12, 17, 1, 3)
        );
    }

    #[test]
    fn composite_span_end_does_not_absorb_inserted_whitespace() {
        let mut correspondence = Correspondence {
            token_ranges: vec![(Span::new(0, 3, 1, 1), Span::new(10, 15, 2, 1))],
            ..Default::default()
        };
        correspondence.map_tokens(
            &[
                ("a".into(), Span::new(0, 1, 1, 1)),
                ("b".into(), Span::new(1, 2, 1, 2)),
                ("c".into(), Span::new(2, 3, 1, 3)),
            ],
            &[
                ("a".into(), Span::new(10, 11, 2, 1)),
                ("b".into(), Span::new(11, 12, 2, 2)),
                ("c".into(), Span::new(14, 15, 2, 5)),
            ],
        );
        assert_eq!(
            correspondence.remap(&Span::new(0, 2, 1, 1)).unwrap(),
            Span::new(10, 12, 2, 1)
        );
        assert_eq!(
            correspondence.remap(&Span::new(1, 3, 1, 2)).unwrap(),
            Span::new(11, 15, 2, 2)
        );
    }

    #[test]
    fn changed_token_ranges_relocate_only_matching_ends_with_linear_storage() {
        for count in [1, 8, 64, 512] {
            for (removed, inserted) in [(1, 1), (1, 3), (3, 1), (0, 1), (1, 0)] {
                // Repeated tokens must not trigger a search across the changed
                // middle. Both tails have stable, disjoint correspondences.
                let tokens = |middle: usize, offset: usize, line: usize, label: &str| {
                    (0..count * 2 + middle)
                        .map(|index| {
                            let value = if index < count {
                                "prefix"
                            } else if index < count + middle {
                                label
                            } else {
                                "suffix"
                            };
                            (
                                value.to_owned(),
                                Span::new(
                                    offset + index * 2,
                                    offset + index * 2 + 1,
                                    line,
                                    index * 2 + 1,
                                ),
                            )
                        })
                        .collect::<Vec<_>>()
                };
                let old = tokens(removed, 0, 1, "old");
                let new = tokens(inserted, 10000, 2, "new");
                let mut correspondence = Correspondence {
                    token_ranges: vec![(
                        Span::new(0, old.len() * 2, 1, 1),
                        Span::new(10000, 10000 + new.len() * 2, 2, 1),
                    )],
                    ..Default::default()
                };
                correspondence.map_tokens(&old, &new);
                assert_eq!(correspondence.spans.len(), count * 2);
                assert_eq!(correspondence.token_boundaries.starts.len(), count * 2);
                assert_eq!(correspondence.token_boundaries.ends.len(), count * 2);
                for index in 0..count {
                    assert_eq!(correspondence.span(old[index].1), Some(new[index].1));
                    assert_eq!(
                        correspondence.span(old[count + removed + index].1),
                        Some(new[count + inserted + index].1)
                    );
                }
                for (_, span) in &old[count..count + removed] {
                    assert_eq!(correspondence.span(*span), None);
                }
            }
        }
    }

    fn parse(source: &str) -> Program {
        let tokens = crate::lexer::Lexer::new(source).tokenize().unwrap();
        let (program, errors) = crate::parser::Parser::new(tokens).parse();
        assert!(errors.is_empty(), "{errors:?}");
        program
    }

    fn ids(program: &Program, name: &str) -> Vec<String> {
        let body = program
            .items
            .iter()
            .find_map(|item| match item {
                Item::Function(f) if f.name == name => Some(&f.body),
                _ => None,
            })
            .unwrap();
        AstWalk::new(AstEvent::Block(body))
            .filter_map(|event| match event {
                AstEvent::Block(b) => Some(format!("body:{:?}", b.id)),
                AstEvent::Expr(e) => Some(format!("expr:{:?}", e.id())),
                AstEvent::Pattern(p) => Some(format!("pattern:{:?}", p.id())),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn spawn_presence_invalidates_bodies_but_relocation_does_not() {
        for call in ["f()", "value.read()", "Library::read()"] {
            for (before, after, unchanged) in [
                (call.to_owned(), format!("spawn {call}"), false),
                (format!("spawn {call}"), call.to_owned(), false),
                (format!("spawn {call}"), format!("spawn  {call}"), true),
            ] {
                let old = parse(&format!("fn main() {{ let task = {before}; }}"));
                let mut new = parse(&format!("\nfn main() {{ let task = {after}; }}"));
                let mut correspondence = Correspondence::default();
                correspondence.reconcile(&old, &mut new);
                let Item::Function(f) = &new.items[0] else {
                    panic!()
                };
                assert_eq!(
                    correspondence.unchanged.contains(&f.body.id),
                    unchanged,
                    "{before} -> {after}"
                );
            }
        }
    }

    #[test]
    fn contracts_unchanged_preserve_expression_ids() {
        let old = parse("fn f(x:i64)->i64 requires x > 0 ensures result == x { return x; }");
        let mut new = parse("\nfn f(x:i64)->i64 requires x > 0 ensures result == x { return x; }");
        let mut correspondence = Correspondence::default();
        correspondence.reconcile(&old, &mut new);
        let (Item::Function(a), Item::Function(b)) = (&old.items[0], &new.items[0]) else {
            panic!()
        };
        for (a, b) in a
            .requires
            .iter()
            .chain(&a.ensures)
            .zip(b.requires.iter().chain(&b.ensures))
        {
            assert_eq!(a.id(), b.id());
        }
        assert!(correspondence.unchanged.contains(&b.body.id));
    }

    #[test]
    fn contracts_changes_invalidate_body_even_when_statements_match() {
        for (before, after) in [
            ("requires true", "requires false"),
            ("", "ensures true"),
            ("ensures true", ""),
        ] {
            let old = parse(&format!("fn f() {before} {{}}"));
            let mut new = parse(&format!("fn f() {after} {{}}"));
            let mut correspondence = Correspondence::default();
            correspondence.reconcile(&old, &mut new);
            let Item::Function(f) = &new.items[0] else {
                panic!()
            };
            assert!(!correspondence.unchanged.contains(&f.body.id));
        }
    }

    #[test]
    fn whitespace_preserves_nested_identities_and_current_coordinates() {
        let old = parse(
            "fn f(x: i64) -> i64 { let g = |y: i64| { return match y { 0 => 1, _ => x }; }; return g(2); }",
        );
        let mut new = parse(
            "\n// prefix\nfn f(x: i64) -> i64 {\n let g = |y: i64| {\n return match y { 0 => 1, _ => x }; };\n return g(2); }\n",
        );
        let expected = semantic(&new);
        let mut correspondence = Correspondence::default();
        correspondence.reconcile(&old, &mut new);
        assert_eq!(ids(&old, "f"), ids(&new, "f"));
        assert_eq!(semantic(&new), expected);
        assert!(correspondence.spans.iter().any(|(a, b)| a.start != b.start));
        let Item::Function(f) = &new.items[0] else {
            panic!()
        };
        assert_eq!(f.span.line, 3);
    }

    #[test]
    fn declaration_reordering_matches_owners_and_changed_body_keeps_only_root() {
        let old = parse("fn f() -> i64 { return 1; } fn g() -> i64 { return 7; }");
        let mut new = parse("fn g() -> i64 { return 7; } fn f() -> i64 { return 2; }");
        Correspondence::default().reconcile(&old, &mut new);
        assert_eq!(ids(&old, "g"), ids(&new, "g"));
        let before = ids(&old, "f");
        let after = ids(&new, "f");
        assert_eq!(before[0], after[0]);
        assert_ne!(before[1], after[1]);
    }
}

#[cfg(test)]
mod canonical_tests;
