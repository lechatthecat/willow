use crate::id_collections::IdMap;
use crate::semantic::async_borrows::ReferenceArgMode;
use crate::{
    diagnostics::Diagnostic,
    ir::lower::SemanticFacts,
    parser::ast::*,
    semantic::{TypeChecker, symbols::SymbolTable, type_checker::LambdaCapture},
};
use std::collections::HashMap;

/// The immutable output of checking one unit. No evaluator or mutable checker
/// state crosses the frontend/backend boundary.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct CheckedUnit {
    pub analysis_calls: IdMap<ExprId, Option<crate::semantic::ids::FunctionId>>,
    pub output_conversions: IdMap<ExprId, ExprId>,
    pub(crate) bodies: Vec<BodyId>,
    /// Injected default copies checked with their interface, not here.
    pub(crate) reused_bodies: Vec<BodyId>,
    pub diagnostics: Vec<Diagnostic>,
    pub symbols: SymbolTable,
    pub expr_types: IdMap<ExprId, Type>,
    pub reference_arg_modes: IdMap<ExprId, ReferenceArgMode>,
    pub shared_array_spawns: crate::id_collections::IdSet<ExprId>,
    pub array_loan_provenance: Vec<crate::semantic::type_checker::ArrayLoanProvenance>,
    pub enum_variant_resolutions: IdMap<ExprId, String>,
    pub pattern_resolutions: IdMap<PatternId, Pattern>,
    pub arm_leaves: HashMap<BodyId, bool>,
    #[serde(with = "super::map_entries")]
    pub normalized_types: HashMap<Type, Type>,
    pub static_call_classes: IdMap<ExprId, crate::semantic::ids::TypeId>,
    pub builtin_calls: crate::semantic::intrinsics::BuiltinCalls,
    pub lambda_captures: IdMap<ExprId, Vec<LambdaCapture>>,
}

impl From<TypeChecker> for CheckedUnit {
    fn from(checker: TypeChecker) -> Self {
        Self {
            analysis_calls: checker.analysis_calls,
            output_conversions: checker.output_conversions,
            bodies: checker.checked_bodies,
            reused_bodies: checker.reused_bodies,
            diagnostics: checker.errors,
            symbols: checker.symbols,
            expr_types: checker.expr_types,
            reference_arg_modes: checker.reference_arg_modes,
            shared_array_spawns: checker.shared_array_spawns,
            array_loan_provenance: checker.array_loan_provenance,
            enum_variant_resolutions: checker.enum_variant_resolutions,
            pattern_resolutions: checker.pattern_resolutions,
            arm_leaves: checker.arm_leaves,
            normalized_types: checker.normalized_types,
            static_call_classes: checker.static_call_classes,
            builtin_calls: checker.builtin_calls,
            lambda_captures: checker.lambda_captures,
        }
    }
}

impl CheckedUnit {
    pub fn tables(&self) -> SemanticFacts<'_> {
        SemanticFacts {
            analysis_calls: &self.analysis_calls,
            output_conversions: &self.output_conversions,
            symbols: &self.symbols,
            expr_types: &self.expr_types,
            enum_variant_resolutions: &self.enum_variant_resolutions,
            pattern_resolutions: &self.pattern_resolutions,
            arm_leaves: &self.arm_leaves,
            normalized_types: (&self.normalized_types).into(),
            static_call_classes: &self.static_call_classes,
            builtin_calls: &self.builtin_calls,
            lambda_captures: &self.lambda_captures,
            shared_array_spawns: &self.shared_array_spawns,
        }
    }
}

/// Declarations are written once per unit; executable maps live exclusively in
/// body artifacts. Rehydrating a unit is a source-order aggregation of those
/// artifacts, rather than another copy of their serialized contents.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CheckedDeclarations {
    pub symbols: SymbolTable,
    #[serde(with = "super::map_entries")]
    pub normalized_types: HashMap<Type, Type>,
}

impl CheckedDeclarations {
    /// The declaration-level subset of [`CheckedUnit::tables`]: enough to
    /// normalize a declared type, nothing body-level.
    pub fn tables(&self) -> crate::ir::lower::PartialCheckerTables<'_> {
        crate::ir::lower::PartialCheckerTables {
            mutable_capture_declarations: Default::default(),
            symbols: Some(&self.symbols),
            enums: Some(&self.symbols.enums),
            normalized_types: (&self.normalized_types).into(),
            ..crate::ir::lower::PartialCheckerTables::default()
        }
    }

    pub fn into_unit(self) -> CheckedUnit {
        CheckedUnit {
            analysis_calls: Default::default(),
            output_conversions: Default::default(),
            bodies: Vec::new(),
            reused_bodies: Vec::new(),
            diagnostics: Vec::new(),
            symbols: self.symbols,
            normalized_types: self.normalized_types,
            expr_types: Default::default(),
            reference_arg_modes: Default::default(),
            shared_array_spawns: Default::default(),
            array_loan_provenance: Default::default(),
            enum_variant_resolutions: Default::default(),
            pattern_resolutions: Default::default(),
            arm_leaves: HashMap::new(),
            static_call_classes: Default::default(),
            builtin_calls: Default::default(),
            lambda_captures: Default::default(),
        }
    }
}

/// Body-normalized annotation cache; declaration symbols have their own query.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CheckedTypes {
    #[serde(with = "super::map_entries")]
    pub normalized_types: HashMap<Type, Type>,
}
