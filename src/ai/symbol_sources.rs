use super::*;

/// Workspace units with their token names: the inputs of symbol, rename and
/// reference facts.
pub(super) struct SymbolSources<'a> {
    pub(super) frontend: &'a crate::Frontend,
    pub(super) captured: &'a HashMap<UnitId, CapturedUnit>,
    pub(super) paths: &'a HashMap<UnitId, String>,
    pub(super) names: &'a HashMap<UnitId, symbols::Names>,
}
impl SymbolSources<'_> {
    /// Sets symbols, rename scopes and links, and references: a patch
    /// updates the retained reference index, a full snapshot captures it.
    pub(super) fn finish(
        &self,
        functions: &[Function],
        semantic: &mut SemanticFacts,
        patch: bool,
    ) -> Result<()> {
        let (captured, paths, names) = (self.captured, self.paths, self.names);
        let (symbol_definitions, symbol_references) =
            symbols::finish(captured, paths, names, functions);
        semantic.symbols = symbol_definitions;
        semantic.rename_scopes = rename::scopes(
            captured,
            paths,
            names,
            &semantic.symbols,
            &mut semantic.selector_owners,
        );
        semantic.rename_links = rename::links(captured, paths, names, functions, &semantic.symbols);
        // Completed checks publish an immutable effects cache, not an editable
        // reference database. Sorting the already checked facts preserves the
        // exact snapshot while avoiding a second project-wide query inventory.
        semantic.references = if patch || self.frontend.db.inputs().incremental_check {
            crate::compiler_db::references::ReferenceQueries::patch(symbol_references)
        } else {
            let ranges: Vec<_> = captured
                .values()
                .flat_map(|unit| &unit.symbol_owners)
                .filter_map(|(span, owner)| {
                    Some((
                        Location {
                            display: None,
                            path: paths.get(&crate::module::ModuleId(span.file_id.0))?.clone(),
                            start: span.start,
                            end: span.end,
                        },
                        owner.clone(),
                    ))
                })
                .collect();
            self.frontend
                .db
                .references
                .capture(symbol_references, &ranges)?
        };
        Ok(())
    }
}
