//! Serialization of compiler-owned declaration/reference evidence.
use super::*;
use crate::qualified_name::QualifiedName;
use crate::semantic::analysis_symbols::{Declaration, Facts};

/// Declaration categories used by semantic queries. Unknown wire spellings are
/// retained for snapshot compatibility but never interpreted as a known kind.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SymbolKind {
    Effect,
    Module,
    Import,
    Function,
    Const,
    Class,
    Interface,
    Enum,
    Field,
    StaticField,
    Static,
    Method,
    Constructor,
    Variant,
    Parameter,
    Binding,
    TypeParameter,
    BuiltinType,
    BuiltinFunction,
    BuiltinMethod,
    Unknown(String),
}

impl SymbolKind {
    /// Wire/display spelling; semantic decisions must match enum variants.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Effect => "effect",
            Self::Module => "module",
            Self::Import => "import",
            Self::Function => "function",
            Self::Const => "const",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Enum => "enum",
            Self::Field => "field",
            Self::StaticField => "static-field",
            Self::Static => "static",
            Self::Method => "method",
            Self::Constructor => "constructor",
            Self::Variant => "variant",
            Self::Parameter => "parameter",
            Self::Binding => "binding",
            Self::TypeParameter => "type-parameter",
            Self::BuiltinType => "builtin-type",
            Self::BuiltinFunction => "builtin-function",
            Self::BuiltinMethod => "builtin-method",
            Self::Unknown(value) => value,
        }
    }
}

impl SymbolKind {
    fn known(value: &str) -> Option<Self> {
        Some(match value {
            "effect" => Self::Effect,
            "module" => Self::Module,
            "import" => Self::Import,
            "function" => Self::Function,
            "const" => Self::Const,
            "class" => Self::Class,
            "interface" => Self::Interface,
            "enum" => Self::Enum,
            "field" => Self::Field,
            "static-field" => Self::StaticField,
            "static" => Self::Static,
            "method" => Self::Method,
            "constructor" => Self::Constructor,
            "variant" => Self::Variant,
            "parameter" => Self::Parameter,
            "binding" => Self::Binding,
            "type-parameter" => Self::TypeParameter,
            "builtin-type" => Self::BuiltinType,
            "builtin-function" => Self::BuiltinFunction,
            "builtin-method" => Self::BuiltinMethod,
            _ => return None,
        })
    }
}

impl From<String> for SymbolKind {
    fn from(value: String) -> Self {
        Self::known(&value).unwrap_or(Self::Unknown(value))
    }
}

impl From<&str> for SymbolKind {
    fn from(value: &str) -> Self {
        Self::known(value).unwrap_or_else(|| Self::Unknown(value.to_owned()))
    }
}

impl Ord for SymbolKind {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str()
            .cmp(other.as_str())
            .then_with(|| matches!(self, Self::Unknown(_)).cmp(&matches!(other, Self::Unknown(_))))
    }
}

impl PartialOrd for SymbolKind {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for SymbolKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for SymbolKind {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for SymbolKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::from)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SymbolOrigin {
    #[default]
    Source,
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Symbol {
    #[serde(default)]
    pub identity: Option<SymbolIdentity>,
    pub id: String,
    pub name: String,
    /// Live compiler owner spelling for standalone direct selectors. This is
    /// display metadata, not an additional persisted semantic fact.
    #[serde(skip)]
    pub source_name: Option<String>,
    #[serde(skip)]
    pub origin: SymbolOrigin,
    /// Only the declaration binders persist: a restored snapshot must render
    /// declarations exactly like the live session.
    #[serde(
        default,
        rename = "binders",
        skip_serializing_if = "DeclarationDetails::has_no_binders",
        with = "binders"
    )]
    pub details: DeclarationDetails,
    pub kind: SymbolKind,
    pub location: Option<Location>,
    pub ty: Option<Type>,
}

impl Symbol {
    pub fn is_builtin(&self) -> bool {
        self.origin == SymbolOrigin::Builtin
    }
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Origin was historically encoded only in the stable ID. Decode it at
        // the snapshot boundary so live consumers use the typed classification.
        #[derive(Deserialize)]
        #[serde(remote = "Symbol", deny_unknown_fields)]
        struct StoredSymbol {
            #[serde(default)]
            identity: Option<SymbolIdentity>,
            id: String,
            name: String,
            #[serde(skip)]
            source_name: Option<String>,
            #[serde(skip)]
            origin: SymbolOrigin,
            #[serde(default, rename = "binders", with = "binders")]
            details: DeclarationDetails,
            kind: SymbolKind,
            location: Option<Location>,
            ty: Option<Type>,
        }

        let mut symbol = StoredSymbol::deserialize(deserializer)?;
        symbol.origin = if symbol.id.starts_with("builtin:") {
            SymbolOrigin::Builtin
        } else {
            SymbolOrigin::Source
        };
        Ok(symbol)
    }
}
/// Live declaration presentation metadata, captured before bodies are offloaded.
/// It does not alter persisted symbol facts or selector identities.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DeclarationDetails {
    /// Live lexical extent for type-parameter rename; never serialized.
    pub type_parameter_scope: Option<Span>,
    pub effect_contracts: Vec<String>,
    pub interaction_bound: Option<crate::parser::ast::InteractionRow>,
    pub public_api: bool,
    pub is_public: bool,
    pub is_protected: bool,
    pub is_static: bool,
    pub is_mut: bool,
    pub is_open: bool,
    pub is_override: bool,
    pub parameters: Vec<Type>,
    pub parameter_modes: Vec<String>,
    pub constraint_parameter: Option<String>,
    pub constraint_alternatives: Vec<Type>,
    pub constant_value: Option<ConstValue>,
    pub is_async: bool,
    pub is_const: bool,
    pub type_params: Vec<String>,
    /// Interface bounds of `type_params`, `(parameter, interfaces)`, as
    /// written; parameters without a bound are absent.
    pub bounds: Vec<(String, Vec<Type>)>,
    /// Shared class binders for methods, avoiding a copy per member.
    pub owner_type_params: std::sync::Arc<[String]>,
    pub extends: Vec<Type>,
    pub implements: Vec<Type>,
    /// Payload types of an enum variant; empty for unit variants.
    pub payload: Vec<Type>,
}

impl DeclarationDetails {
    pub(super) fn interaction_facts(&self) -> Option<super::effect_states::InteractionFacts> {
        let row = self.interaction_bound.clone()?;
        Some(super::effect_states::InteractionFacts {
            names: row.markers.clone(),
            unknown: row.unknown_builtin || row.unknown_custom,
            declaration: self
                .effect_contracts
                .iter()
                .find(|name| name.starts_with("uses {"))
                .cloned(),
            declared: Some(row),
        })
    }

    fn has_no_binders(&self) -> bool {
        self.type_params.is_empty()
            && self.owner_type_params.is_empty()
            && self.interaction_bound.is_none()
    }
}

/// Persisted form of [`DeclarationDetails`]: its own and its owner's binders.
mod binders {
    use super::{DeclarationDetails, Type};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize)]
    struct Borrowed<'a> {
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        own: &'a [String],
        #[serde(skip_serializing_if = "<[String]>::is_empty")]
        owner: &'a [String],
        #[serde(skip_serializing_if = "<[(String, Vec<Type>)]>::is_empty")]
        bounds: &'a [(String, Vec<Type>)],
        #[serde(skip_serializing_if = "Option::is_none")]
        interactions: Option<&'a crate::parser::ast::InteractionRow>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Owned {
        #[serde(default)]
        own: Vec<String>,
        #[serde(default)]
        owner: Vec<String>,
        #[serde(default)]
        bounds: Vec<(String, Vec<Type>)>,
        #[serde(default)]
        interactions: Option<crate::parser::ast::InteractionRow>,
    }

    pub(super) fn serialize<S: Serializer>(
        details: &DeclarationDetails,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        Borrowed {
            own: &details.type_params,
            owner: &details.owner_type_params,
            bounds: &details.bounds,
            interactions: details.interaction_bound.as_ref(),
        }
        .serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<DeclarationDetails, D::Error> {
        let binders = Owned::deserialize(deserializer)?;
        Ok(DeclarationDetails {
            type_params: binders.own,
            owner_type_params: binders.owner.into(),
            bounds: binders.bounds,
            interaction_bound: binders.interactions,
            ..Default::default()
        })
    }
}

fn written_bounds(bounds: &[crate::parser::ast::TypeBound]) -> Vec<(String, Vec<Type>)> {
    bounds
        .iter()
        .map(|bound| (bound.parameter.clone(), bound.interfaces.clone()))
        .collect()
}

pub(super) fn details(
    program: &Program,
    checked: &crate::semantic::symbols::SymbolTable,
) -> HashMap<Span, DeclarationDetails> {
    details_of(program.items.iter(), checked)
}
fn canonical_contract_name(
    contract: &crate::parser::ast::EffectContract,
    checked: &crate::semantic::symbols::SymbolTable,
) -> String {
    if contract.kind == crate::parser::ast::EffectContractKind::NoNamed
        && let Some(name) = contract
            .interaction
            .as_ref()
            .and_then(|clause| clause.names.first())
        && let Some(effect) = checked.lookup_effect(&name.name)
    {
        return format!("no_{}", effect.canonical);
    }
    contract.display_name().into_owned()
}

fn parameter_modes(params: &[Param]) -> Vec<String> {
    params
        .iter()
        .map(|p| {
            match p.mode {
                ParamMode::Value => "value",
                ParamMode::Reference { mutable: false, .. } => "reference",
                ParamMode::Reference { mutable: true, .. } => "mutable-reference",
            }
            .to_owned()
        })
        .collect::<Vec<_>>()
}

fn interaction_bound(
    checked: &crate::semantic::symbols::SymbolTable,
    contracts: &[crate::parser::ast::EffectContract],
    params: &[Param],
) -> Option<crate::parser::ast::InteractionRow> {
    let clause = contracts
        .iter()
        .find(|contract| contract.kind == crate::parser::ast::EffectContractKind::Uses)?
        .interaction
        .as_ref()?;
    crate::semantic::type_checker::interaction_bounds::qualify_clause(clause, params, &|name| {
        checked
            .lookup_effect(name)
            .map(|effect| effect.canonical.clone())
    })
    .resolved
    .clone()
}

/// `checked` supplies resolved payload types and canonical effect identities,
/// including imports used by generic template declarations.
pub(super) fn details_of<'a>(
    items: impl Iterator<Item = &'a Item>,
    checked: &crate::semantic::symbols::SymbolTable,
) -> HashMap<Span, DeclarationDetails> {
    let mut result = HashMap::new();
    for item in items {
        match item {
            Item::Effect(_) => {}
            Item::Function(f) => {
                result.insert(
                    f.span,
                    DeclarationDetails {
                        interaction_bound: interaction_bound(
                            checked,
                            &f.effect_contracts,
                            &f.params,
                        ),
                        effect_contracts: f
                            .effect_contracts
                            .iter()
                            .map(|c| canonical_contract_name(c, checked))
                            .collect(),
                        public_api: f.public(),
                        is_public: f.public(),
                        parameter_modes: parameter_modes(&f.params),
                        constant_value: f.constant.clone(),
                        type_params: f.type_params.clone(),
                        bounds: written_bounds(&f.bounds),
                        is_const: f.constant.is_some(),
                        ..Default::default()
                    },
                );
            }
            Item::Class(c) => {
                result.insert(
                    c.span,
                    DeclarationDetails {
                        public_api: c.public(),
                        is_public: c.public(),
                        is_open: c.is_open(),
                        type_params: c.type_params.clone(),
                        bounds: written_bounds(&c.bounds),
                        extends: c
                            .base_class
                            .iter()
                            .map(|base| Type::Named(base.spelling()))
                            .collect(),
                        implements: c
                            .implements
                            .iter()
                            .take(c.source_implements_len)
                            .cloned()
                            .collect(),
                        ..Default::default()
                    },
                );
                let owner_params: std::sync::Arc<[String]> = c.type_params.clone().into();
                for f in &c.fields {
                    let constant_value = f.static_array_value();
                    result.insert(
                        f.span,
                        DeclarationDetails {
                            public_api: c.public() && (f.public() || f.protected()),
                            is_public: f.public(),
                            is_protected: f.protected(),
                            is_static: f.is_static(),
                            is_const: f.is_static_constant(),
                            constant_value,
                            is_mut: f.is_mut(),
                            owner_type_params: owner_params.clone(),
                            ..Default::default()
                        },
                    );
                }
                for constructor in &c.constructors {
                    result.insert(
                        constructor.span,
                        DeclarationDetails {
                            public_api: c.public()
                                && (constructor.public() || constructor.protected()),
                            is_public: constructor.public(),
                            is_protected: constructor.protected(),
                            parameters: constructor.params.iter().map(|p| p.ty.clone()).collect(),
                            parameter_modes: parameter_modes(&constructor.params),
                            owner_type_params: owner_params.clone(),
                            ..Default::default()
                        },
                    );
                }
                for m in &c.methods {
                    if c.span.contains(m.span) {
                        result.insert(
                            m.span,
                            DeclarationDetails {
                                interaction_bound: interaction_bound(
                                    checked,
                                    &m.effect_contracts,
                                    &m.params,
                                ),
                                effect_contracts: m
                                    .effect_contracts
                                    .iter()
                                    .map(|c| canonical_contract_name(c, checked))
                                    .collect(),
                                public_api: c.public() && (m.public() || m.protected()),
                                is_public: m.public(),
                                is_protected: m.protected(),
                                is_static: m.is_static(),
                                is_open: m.is_open(),
                                is_override: m.is_override(),
                                parameter_modes: parameter_modes(&m.params),
                                constraint_parameter: m
                                    .constraint
                                    .as_ref()
                                    .map(|c| c.parameter.clone()),
                                constraint_alternatives: m
                                    .constraint
                                    .as_ref()
                                    .map(|c| c.alternatives.clone())
                                    .unwrap_or_default(),
                                type_params: m.type_params.clone(),
                                bounds: written_bounds(&m.bounds),
                                owner_type_params: owner_params.clone(),
                                ..Default::default()
                            },
                        );
                    }
                }
            }
            Item::Interface(i) => {
                result.insert(
                    i.span,
                    DeclarationDetails {
                        public_api: i.public,
                        is_public: i.public,
                        type_params: i.type_params.clone(),
                        bounds: written_bounds(&i.bounds),
                        extends: i.extends.iter().cloned().map(Type::Named).collect(),
                        ..Default::default()
                    },
                );
                let owner_params: std::sync::Arc<[String]> = i.type_params.clone().into();
                for method in &i.methods {
                    result.insert(
                        method.span,
                        DeclarationDetails {
                            interaction_bound: interaction_bound(
                                checked,
                                &method.effect_contracts,
                                &method.params,
                            ),
                            effect_contracts: method
                                .effect_contracts
                                .iter()
                                .map(|c| canonical_contract_name(c, checked))
                                .collect(),
                            public_api: i.public,
                            is_public: true,
                            is_static: method.is_static,
                            parameter_modes: parameter_modes(&method.params),
                            type_params: method.type_params.clone(),
                            bounds: written_bounds(&method.bounds),
                            owner_type_params: owner_params.clone(),
                            ..Default::default()
                        },
                    );
                }
            }
            Item::Enum(e) => {
                result.insert(
                    e.span,
                    DeclarationDetails {
                        public_api: e.public,
                        is_public: e.public,
                        type_params: e.type_params.clone(),
                        bounds: written_bounds(&e.bounds),
                        ..Default::default()
                    },
                );
                // Checked variants keep declaration order; pair them by index.
                let info = checked.lookup_enum(&e.name);
                for (i, v) in e.variants.iter().enumerate() {
                    let payload = info
                        .and_then(|info| info.variants.get(i))
                        .filter(|c| c.name == v.name && c.payload_types.len() == v.payload.len())
                        .map_or_else(|| v.payload.clone(), |c| c.payload_types.clone());
                    result.insert(
                        v.span,
                        DeclarationDetails {
                            public_api: e.public,
                            is_public: true,
                            payload,
                            ..Default::default()
                        },
                    );
                }
            }
        }
    }
    result
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    #[serde(default)]
    pub identity: Option<SymbolIdentity>,
    pub target: String,
    pub location: Location,
    pub role: String,
    /// A call's signature specialized to its receiver or builtin arguments
    /// (generic owner type arguments substituted). Absent when the target's declared
    /// type already answers, or when instantiations disagree at this token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ty: Option<Type>,
}

/// Source owners, captured before module bodies are offloaded. Inherited/default
/// method copies retain their declaration span and must not acquire a new owner.
pub(super) fn owners(program: &Program) -> Vec<(Span, String)> {
    owners_of(program.items.iter())
}
pub(super) fn owners_of<'a>(items: impl Iterator<Item = &'a Item>) -> Vec<(Span, String)> {
    let mut owners = Vec::new();
    for item in items {
        match item {
            Item::Effect(e) => owners.push((e.span, e.name.clone())),
            Item::Function(f) => owners.push((f.span, f.name.clone())),
            Item::Class(c) => {
                owners.push((c.span, c.name.clone()));
                for m in &c.methods {
                    if c.span.contains(m.span) {
                        owners.push((m.span, QualifiedName::join(&c.name, &m.name)));
                    }
                }
                for (ordinal, init) in c.constructors.iter().enumerate() {
                    if c.span.contains(init.span) {
                        owners.push((
                            init.span,
                            QualifiedName::join(&c.name, format_args!("init#{ordinal}")),
                        ));
                    }
                }
            }
            Item::Enum(e) => owners.push((e.span, e.name.clone())),
            Item::Interface(i) => {
                owners.push((i.span, i.name.clone()));
                for m in &i.methods {
                    owners.push((m.span, QualifiedName::join(&i.name, &m.name)));
                }
            }
        }
    }
    owners
}

pub(super) fn declarations(
    program: &Program,
    facts: &mut Facts,
    checked: &crate::semantic::symbols::SymbolTable,
) {
    if let Some(module) = &program.module {
        facts
            .declarations
            .push(Declaration::new(&module.path, "module", module.span, None));
    }
    declarations_of(&program.imports, program.items.iter(), facts, checked);
}
#[allow(
    clippy::too_many_lines,
    reason = "the declaration-kind table pairs checked signature collection with source-symbol emission, keeping special handling of constants, constructors and type parameters together"
)]
pub(super) fn declarations_of<'a>(
    imports: &[crate::parser::ast::ImportDecl],
    items: impl Iterator<Item = &'a Item> + Clone,
    facts: &mut Facts,
    checked: &crate::semantic::symbols::SymbolTable,
) {
    // Reuse registered signatures, including normalized import identities.
    // AST spellings alone are not the checked type of a declaration.
    let mut types = HashMap::new();
    let mut signature =
        |span: Span, params: &[Param], resolved: &[Type], result: &Type, constant| {
            // A `const` is a zero-parameter function internally; report its value type.
            let ty = if constant {
                result.clone()
            } else {
                Type::Fn(
                    resolved
                        .iter()
                        .zip(params)
                        .map(|(ty, param)| ty.clone().with_parameter_mode(&param.mode))
                        .collect(),
                    Box::new(result.clone()),
                    None,
                )
            };
            types.insert(span, ty);
            for (param, ty) in params.iter().zip(resolved) {
                types.insert(param.span, ty.clone());
            }
        };
    for item in items.clone() {
        match item {
            Item::Function(f) => {
                if let Some(info) = checked.lookup_func(&f.name) {
                    signature(
                        f.span,
                        &f.params,
                        &info.params,
                        &info.return_type,
                        info.constant.is_some(),
                    );
                }
            }
            Item::Class(c) => {
                if let Some(info) = checked.lookup_class(&c.name) {
                    for method in &c.methods {
                        if let Some(m) = info.methods.get(&method.name) {
                            signature(
                                method.span,
                                &method.params,
                                &m.params,
                                &m.return_type,
                                false,
                            );
                        }
                    }
                }
            }
            Item::Interface(i) => {
                if let Some(info) = checked.lookup_interface(&i.name) {
                    for method in &i.methods {
                        if let Some(m) = info.methods.get(&method.name) {
                            signature(
                                method.span,
                                &method.params,
                                &m.params,
                                &m.return_type,
                                false,
                            );
                        }
                    }
                }
            }
            _ => {}
        }
    }
    for item in items.clone() {
        if let Item::Class(c) = item
            && let Some(info) = checked.lookup_class(&c.name)
        {
            for field in &c.fields {
                let ty = if field.is_static() {
                    info.static_props.get(&field.name).map(|f| &f.ty)
                } else {
                    info.fields.get(&field.name).map(|f| &f.ty)
                };
                if let Some(ty) = ty {
                    types.insert(field.span, ty.clone());
                }
            }
        }
    }
    for item in items.clone() {
        if let Item::Enum(e) = item
            && let Some(info) = checked.lookup_enum(&e.name)
        {
            let ty = Type::Named(info.name.clone());
            types.insert(e.span, ty.clone());
            for variant in &e.variants {
                types.insert(variant.span, ty.clone());
            }
        }
    }
    let mut declare = |name: &str, kind: &str, span: Span, ty: Option<Type>| {
        let ty = if SymbolKind::from(kind) == SymbolKind::TypeParameter {
            ty
        } else {
            types.get(&span).cloned().or(ty)
        };
        facts
            .declarations
            .push(Declaration::new(name, kind, span, ty));
    };
    for import in imports {
        declare(
            import
                .alias
                .as_deref()
                .unwrap_or_else(|| QualifiedName::new(&import.path).last_segment()),
            "import",
            import.span,
            None,
        );
    }
    for item in items {
        match item {
            Item::Effect(e) => declare(&e.name, "effect", e.span, None),
            Item::Function(f) => {
                declare(
                    &f.name,
                    "function",
                    f.span,
                    Some(if f.constant.is_some() {
                        f.return_type.clone()
                    } else {
                        Type::Fn(
                            f.params
                                .iter()
                                .map(|p| p.ty.clone().with_parameter_mode(&p.mode))
                                .collect(),
                            Box::new(f.return_type.clone()),
                            None,
                        )
                    }),
                );
                for p in &f.type_params {
                    declare(p, "type-parameter", f.span, None);
                }
                for p in &f.params {
                    declare(&p.name, "parameter", p.span, Some(p.ty.clone()));
                }
            }
            Item::Class(c) => {
                declare(&c.name, "class", c.span, Some(Type::Named(c.name.clone())));
                for p in &c.type_params {
                    declare(p, "type-parameter", c.span, None);
                }
                for f in &c.fields {
                    declare(
                        &f.name,
                        if f.is_static() {
                            "static-field"
                        } else {
                            "field"
                        },
                        f.span,
                        Some(f.ty.clone()),
                    );
                }
                for m in &c.methods {
                    declare(
                        &m.name,
                        "method",
                        m.span,
                        Some(Type::Fn(
                            m.params
                                .iter()
                                .map(|p| p.ty.clone().with_parameter_mode(&p.mode))
                                .collect(),
                            Box::new(m.return_type.clone()),
                            None,
                        )),
                    );
                    for p in &m.params {
                        declare(&p.name, "parameter", p.span, Some(p.ty.clone()));
                    }
                }
                for c in &c.constructors {
                    declare("init", "constructor", c.span, None);
                    for p in &c.params {
                        declare(&p.name, "parameter", p.span, Some(p.ty.clone()));
                    }
                }
            }
            Item::Enum(e) => {
                declare(&e.name, "enum", e.span, Some(Type::Named(e.name.clone())));
                for p in &e.type_params {
                    declare(p, "type-parameter", e.span, None);
                }
                for v in &e.variants {
                    declare(
                        &v.name,
                        "variant",
                        v.span,
                        Some(Type::Named(e.name.clone())),
                    );
                    facts.members.push((
                        e.span,
                        Declaration::new(
                            &v.name,
                            "variant",
                            v.span,
                            Some(Type::Named(e.name.clone())),
                        ),
                    ));
                }
            }
            Item::Interface(i) => {
                declare(
                    &i.name,
                    "interface",
                    i.span,
                    Some(Type::Named(i.name.clone())),
                );
                for p in &i.type_params {
                    declare(p, "type-parameter", i.span, None);
                }
                for m in &i.methods {
                    declare(
                        &m.name,
                        "method",
                        m.span,
                        Some(Type::Fn(
                            m.params
                                .iter()
                                .map(|p| p.ty.clone().with_parameter_mode(&p.mode))
                                .collect(),
                            Box::new(m.return_type.clone()),
                            None,
                        )),
                    );
                    for p in &m.params {
                        declare(&p.name, "parameter", p.span, Some(p.ty.clone()));
                    }
                }
            }
        }
    }
}

pub(super) type Names = HashMap<String, Vec<(usize, usize)>>;
pub(super) fn select(
    span: Span,
    name: &str,
    last: bool,
    names: &HashMap<UnitId, Names>,
    paths: &HashMap<UnitId, String>,
) -> Option<Location> {
    select_nth(span, name, last, 0, names, paths)
}

fn select_nth(
    span: Span,
    name: &str,
    last: bool,
    skip: usize,
    names: &HashMap<UnitId, Names>,
    paths: &HashMap<UnitId, String>,
) -> Option<Location> {
    let unit = crate::module::ModuleId(span.file_id.0);
    let name = QualifiedName::new(name).last_segment();
    let occurrences = names.get(&unit)?.get(name)?;
    let start = occurrences.partition_point(|&(start, _)| start < span.start) + skip;
    let end = occurrences.partition_point(|&(_, end)| end <= span.end);
    if start >= end {
        return None;
    }
    let (start, end) = occurrences[if last { end - 1 } else { start }];
    Some(Location {
        display: None,
        path: paths.get(&unit)?.clone(),
        start,
        end,
    })
}

#[allow(
    clippy::too_many_lines,
    reason = "symbol registration and reference emission share callable, owner and declaration identity indexes; keeping their construction and use together exposes deterministic identity and deduplication rules"
)]
pub(super) fn finish(
    captures: &HashMap<UnitId, CapturedUnit>,
    paths: &HashMap<UnitId, String>,
    names: &HashMap<UnitId, Names>,
    functions: &[Function],
) -> (Vec<Symbol>, Vec<Reference>) {
    let mut callable = HashMap::new();
    for f in functions {
        // Injected methods share the declaring body's span. Match its source
        // owner too, so insertion order cannot select an implementing copy.
        let name = match QualifiedName::new(&f.name).split_last() {
            Some((owner, method))
                if f.synthetic_kind == crate::qualified_name::SyntheticKind::InterfaceDefault =>
            {
                std::borrow::Cow::Owned(QualifiedName::join(owner, &method[9..]))
            }
            _ => std::borrow::Cow::Borrowed(f.name.as_str()),
        };
        for l in &f.locations {
            callable.insert(
                (l.path.as_str(), l.start, l.end, name.clone()),
                f.id.as_str(),
            );
        }
    }
    let ranges: Vec<_> = captures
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
    let declaration_key = |d: &Declaration| {
        (
            d.span.file_id.0,
            d.span.start,
            d.span.end,
            d.kind.clone(),
            QualifiedName::new(&d.name).last_segment().to_owned(),
        )
    };
    let declarations: HashMap<_, _> = captures
        .values()
        .flat_map(|unit| {
            unit.symbols
                .declarations
                .iter()
                .chain(unit.symbols.members.iter().map(|(_, d)| d))
                .chain(unit.symbols.references.iter().map(|r| &r.target))
        })
        .map(|declaration| (declaration_key(declaration), declaration))
        .collect();
    let mut declarations: Vec<_> = declarations.into_values().collect();
    declarations.sort_by_cached_key(|d| declaration_key(d));
    let points: Vec<_> = declarations
        .iter()
        .map(|d| Location {
            display: None,
            path: paths
                .get(&crate::module::ModuleId(d.span.file_id.0))
                .cloned()
                .unwrap_or_default(),
            start: d.span.start,
            end: d.span.end,
        })
        .collect();
    let owners = crate::compiler_db::references::owners(&points, &ranges);
    let mut ordinals = HashMap::<(String, String, String), usize>::new();
    let mut identities = HashMap::new();
    let mut source_names = HashMap::new();
    for (d, owner) in declarations.into_iter().zip(owners) {
        // JSON escapes (notably Windows path separators) cannot deserialize
        // into borrowed str. Skip the unused path and own the decoded name.
        let (_, owner_name): (serde::de::IgnoredAny, String) =
            serde_json::from_str(&owner).expect("compiler owner identity");
        let name = QualifiedName::new(&d.name).last_segment();
        let kind = SymbolKind::from(d.kind.as_str());
        let source_name = if matches!(
            kind,
            SymbolKind::Field
                | SymbolKind::StaticField
                | SymbolKind::Variant
                | SymbolKind::Parameter
                | SymbolKind::Binding
                | SymbolKind::TypeParameter
        ) && owner_name != "module"
        {
            QualifiedName::join(&owner_name, name)
        } else if matches!(kind, SymbolKind::Method | SymbolKind::Constructor)
            && owner_name != "module"
        {
            owner_name
        } else {
            name.to_owned()
        };
        source_names.insert(declaration_key(d), source_name);
        let key = (
            owner,
            d.kind.clone(),
            QualifiedName::new(&d.name).last_segment().to_owned(),
        );
        let ordinal = ordinals.entry(key.clone()).or_default();
        identities.insert(
            declaration_key(d),
            format!(
                "symbol:{}",
                hash_serialized(&(key, *ordinal)).expect("symbol identity serializes")
            ),
        );
        *ordinal += 1;
    }
    let mut symbols = BTreeMap::new();
    let mut register = |d: &Declaration| {
        let kind = SymbolKind::from(d.kind.as_str());
        // An import declares its final alias token, even when it repeats the
        // target spelling (`import m::value as value`).
        let location = select(d.span, &d.name, kind == SymbolKind::Import, names, paths);
        let raw_path = paths.get(&crate::module::ModuleId(d.span.file_id.0));
        // Constructor overloads share a lowered dispatch function but remain distinct
        // source declarations. Keep their compiler owner/ordinal identities.
        let function = if matches!(kind, SymbolKind::Function | SymbolKind::Method) {
            raw_path
                .and_then(|p| {
                    callable.get(&(
                        p.as_str(),
                        d.span.start,
                        d.span.end,
                        std::borrow::Cow::Borrowed(source_names[&declaration_key(d)].as_str()),
                    ))
                })
                .copied()
        } else {
            None
        };
        let origin = if function.is_none() && location.is_none() {
            SymbolOrigin::Builtin
        } else {
            SymbolOrigin::Source
        };
        let id = function
            .map(str::to_owned)
            .unwrap_or_else(|| match &location {
                Some(_) => identities[&declaration_key(d)].clone(),
                None => format!("builtin:{}:{}", d.kind, d.name),
            });
        symbols.entry(id.clone()).or_insert_with(|| Symbol {
            identity: None,
            id: id.clone(),
            name: d.name.clone(),
            source_name: source_names.get(&declaration_key(d)).cloned(),
            origin,
            kind: if kind == SymbolKind::Function
                && captures
                    .get(&crate::module::ModuleId(d.span.file_id.0))
                    .and_then(|unit| unit.symbol_details.get(&d.span))
                    .is_some_and(|details| details.is_const)
            {
                SymbolKind::Const
            } else {
                kind.clone()
            },
            // Type-parameter declarations share their container span. Do not
            // clone the whole generic parameter list onto each parameter.
            details: if kind == SymbolKind::TypeParameter {
                DeclarationDetails {
                    type_parameter_scope: Some(d.span),
                    ..Default::default()
                }
            } else if matches!(
                kind,
                SymbolKind::Function
                    | SymbolKind::Method
                    | SymbolKind::Constructor
                    | SymbolKind::Class
                    | SymbolKind::Interface
                    | SymbolKind::Enum
                    | SymbolKind::Variant
                    | SymbolKind::Field
                    | SymbolKind::StaticField
            ) {
                captures
                    .get(&crate::module::ModuleId(d.span.file_id.0))
                    .and_then(|unit| unit.symbol_details.get(&d.span))
                    .cloned()
                    .unwrap_or_default()
            } else {
                DeclarationDetails::default()
            },
            location,
            ty: d.ty.clone(),
        });
        id
    };
    let mut units: Vec<_> = captures.keys().copied().collect();
    units.sort();
    let mut references = BTreeMap::new();
    let members: HashMap<_, _> = captures
        .values()
        .flat_map(|c| &c.symbols.members)
        .map(|(owner, d)| ((*owner, d.name.as_str(), d.kind.as_str()), d))
        .collect();
    for unit in &units {
        for d in &captures[unit].symbols.declarations {
            register(d);
        }
    }
    for unit in units {
        let facts = &captures[&unit].symbols;
        for r in &facts.member_references {
            if let Some(target) = members.get(&(r.owner, r.name.as_str(), r.kind.as_str())) {
                let target = register(target);
                if let Some(path) = paths.get(&crate::module::ModuleId(r.span.file_id.0)) {
                    // The type checker retains the member's exact parser token;
                    // no name search through the qualifier or payload is needed.
                    let location = Location {
                        display: None,
                        path: path.clone(),
                        start: r.span.start,
                        end: r.span.end,
                    };
                    // `variant` constructs or reads it; `pattern` matches it.
                    let role = if r.pattern { "pattern" } else { "variant" };
                    let key = (
                        location.path.clone(),
                        location.start,
                        location.end,
                        target.clone(),
                        role.into(),
                    );
                    references.insert(
                        key,
                        Reference {
                            identity: None,
                            target,
                            location,
                            role: role.into(),
                            ty: None,
                        },
                    );
                }
            }
        }
        for r in &facts.references {
            let target = register(&r.target);
            // Method `member` evidence denotes calls, including receivers without
            // a separate expression-call record. Keep other kinds unchanged:
            // module constant reads also use `member` with a function target.
            let role = if r.role == "member"
                && SymbolKind::from(r.target.kind.as_str()) == SymbolKind::Method
            {
                "call"
            } else {
                &r.role
            };
            let mut span = r.span;
            if r.role == "import-target"
                && let Some(aliases) = names
                    .get(&crate::module::ModuleId(span.file_id.0))
                    .and_then(|n| n.get("as"))
            {
                let i = aliases.partition_point(|&(start, _)| start < span.start);
                if let Some(&(start, _)) = aliases.get(i).filter(|&&(start, _)| start < span.end) {
                    span.end = start;
                }
            }
            // Type evidence can cover an entire expression. Select the head's
            // final segment, skipping equally spelled module qualifiers, without
            // jumping into a method name, generic argument or nested constructor.
            let skip = if r.role == "type" {
                let written = QualifiedName::new(&r.written);
                let name = written.last_segment();
                written
                    .segments()
                    .filter(|s| *s == name)
                    .count()
                    .saturating_sub(1)
            } else {
                0
            };
            if let Some(location) = select_nth(
                span,
                &r.written,
                r.last || r.role == "import-target",
                skip,
                names,
                paths,
            ) {
                let key = (
                    location.path.clone(),
                    location.start,
                    location.end,
                    target.clone(),
                    role.to_owned(),
                );
                // One source token checked in several generic instances keeps
                // a receiver type only when every instance agrees on it.
                match references.entry(key) {
                    std::collections::btree_map::Entry::Vacant(entry) => {
                        entry.insert(Reference {
                            identity: None,
                            target,
                            location,
                            role: role.to_owned(),
                            ty: r.ty.clone(),
                        });
                    }
                    std::collections::btree_map::Entry::Occupied(mut entry) => {
                        let existing = entry.get_mut();
                        if existing.ty != r.ty {
                            existing.ty = None;
                        }
                    }
                }
            }
        }
    }
    // A receiver type equal to the declaration's (any non-generic owner) adds
    // nothing over the target symbol; keep the snapshot free of the copy.
    for reference in references.values_mut() {
        if reference.ty.is_some()
            && symbols.get(&reference.target).map(|s| &s.ty) == Some(&reference.ty)
        {
            reference.ty = None;
        }
    }
    (
        symbols.into_values().collect(),
        references.into_values().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persisted_binders_keep_type_parameter_bounds() {
        #[derive(serde::Serialize, serde::Deserialize)]
        struct Wire {
            #[serde(with = "super::binders")]
            details: DeclarationDetails,
        }
        let bound = Type::Generic("Comparable".into(), vec![Type::Named("T".into())]);
        let wire = Wire {
            details: DeclarationDetails {
                type_params: vec!["T".into(), "U".into()],
                bounds: vec![("T".into(), vec![bound])],
                ..Default::default()
            },
        };
        let text = serde_json::to_string(&wire).unwrap();
        let restored: Wire = serde_json::from_str(&text).unwrap();
        assert_eq!(restored.details.type_params, wire.details.type_params);
        assert_eq!(restored.details.bounds, wire.details.bounds);
        // Declarations without bounds keep the previous wire form.
        let plain = Wire {
            details: DeclarationDetails {
                type_params: vec!["T".into()],
                ..Default::default()
            },
        };
        assert_eq!(
            serde_json::to_string(&plain).unwrap(),
            r#"{"details":{"own":["T"]}}"#
        );
    }

    #[test]
    fn symbol_origin_restores_legacy_snapshots_without_wire_changes() {
        for (wire, builtin) in [
            (
                r#"{"identity":null,"id":"builtin:builtin-type:i64","name":"i64","kind":"builtin-type","location":null,"ty":null}"#,
                true,
            ),
            (
                r#"{"identity":null,"id":"builtin:builtin-function:print","name":"print","kind":"builtin-function","location":null,"ty":null}"#,
                true,
            ),
            (
                r#"{"identity":null,"id":"symbol:example","name":"Example","binders":{"own":["T"],"owner":["U"]},"kind":"class","location":null,"ty":null}"#,
                false,
            ),
            (
                r#"{"identity":null,"id":"symbol:future","name":"future","kind":"future-kind","location":null,"ty":null}"#,
                false,
            ),
        ] {
            let mut symbol: Symbol = serde_json::from_str(wire).unwrap();
            assert_eq!(symbol.is_builtin(), builtin);
            assert_eq!(serde_json::to_string(&symbol).unwrap(), wire);
            symbol.id = "changed-id".into();
            assert_eq!(symbol.is_builtin(), builtin);
        }
        for extra in ["origin", "unexpected"] {
            let wire = format!(
                r#"{{"id":"symbol:example","name":"example","kind":"function","location":null,"ty":null,"{extra}":null}}"#
            );
            assert!(serde_json::from_str::<Symbol>(&wire).is_err());
        }
    }

    #[test]
    fn symbol_kinds_preserve_wire_spellings_and_unknown_values() {
        for spelling in [
            "module",
            "import",
            "function",
            "const",
            "class",
            "interface",
            "enum",
            "field",
            "static-field",
            "method",
            "constructor",
            "variant",
            "parameter",
            "binding",
            "type-parameter",
            "builtin-method",
            "future-kind",
            "",
            "日本語",
        ] {
            let wire = serde_json::to_string(spelling).unwrap();
            let kind: SymbolKind = serde_json::from_str(&wire).unwrap();
            assert_eq!(serde_json::to_string(&kind).unwrap(), wire);
            assert_eq!(kind.as_str(), spelling);
            assert_eq!(kind, SymbolKind::from(spelling.to_owned()));
        }
        assert_eq!(SymbolKind::from("function"), SymbolKind::Function);
        assert!(matches!(
            SymbolKind::from("future-kind"),
            SymbolKind::Unknown(_)
        ));
        let mut kinds = [
            SymbolKind::StaticField,
            SymbolKind::Function,
            SymbolKind::Class,
        ];
        kinds.sort();
        assert_eq!(
            kinds,
            [
                SymbolKind::Class,
                SymbolKind::Function,
                SymbolKind::StaticField
            ]
        );
        assert_ne!(
            SymbolKind::Function.cmp(&SymbolKind::Unknown("function".into())),
            std::cmp::Ordering::Equal
        );
    }

    #[test]
    fn generic_method_binders_share_owner_storage() {
        for n in [1, 8, 64] {
            let params = (0..n)
                .map(|i| format!("T{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let methods = (0..n)
                .map(|i| format!("pub fn get{i}(self, x: T0) -> T0 {{ return x; }}"))
                .collect::<String>();
            let source = format!("class Box<{params}> {{ {methods} }}");
            let tokens = crate::lexer::Lexer::new(&source).tokenize().unwrap();
            let (program, errors) = crate::parser::Parser::new(tokens).parse();
            assert!(errors.is_empty(), "{errors:?}");
            let captured = details(&program, &Default::default());
            let owners: Vec<_> = captured
                .values()
                .filter(|d| !d.owner_type_params.is_empty())
                .collect();
            assert_eq!(owners.len(), n);
            assert_eq!(owners[0].owner_type_params.len(), n);
            for owner in &owners {
                assert!(std::sync::Arc::ptr_eq(
                    &owners[0].owner_type_params,
                    &owner.owner_type_params
                ));
                assert!(owner.type_params.is_empty());
                assert!(!owner.is_async);
            }
        }
    }

    #[test]
    fn generic_metadata_is_stored_once_per_container_not_per_parameter() {
        for n in [1, 16, 256] {
            let span = Span::new(0, n * 8 + 8, 1, 1);
            let params: Vec<_> = (0..n).map(|i| format!("T{i}")).collect();
            let mut facts = Facts::default();
            facts
                .declarations
                .push(Declaration::new("Source", "interface", span, None));
            for param in &params {
                facts
                    .declarations
                    .push(Declaration::new(param, "type-parameter", span, None));
            }
            let captured = CapturedUnit {
                graph: CallGraph::default(),
                indirect: Default::default(),
                interfaces: Default::default(),
                templates: Default::default(),
                semantic: semantic::Captured::default(),
                symbols: facts,
                symbol_owners: vec![(span, "Source".into())],
                symbol_details: HashMap::from([(
                    span,
                    DeclarationDetails {
                        is_async: false,
                        is_const: false,
                        type_params: params.clone(),
                        extends: params.iter().cloned().map(Type::Named).collect(),
                        ..Default::default()
                    },
                )]),
                declarations: HashMap::new(),
                identities: HashMap::new(),
                lambda_names: HashMap::new(),
                lambda_owners: Default::default(),
                rename_calls: Vec::new(),
                direct: HashMap::new(),
                own_effects: HashMap::new(),
                dispatches: HashMap::new(),
                dispatch_sites: HashMap::new(),
            };
            let names = std::iter::once(("Source".into(), vec![(0, 6)]))
                .chain(
                    params
                        .iter()
                        .enumerate()
                        .map(|(i, p)| (p.clone(), vec![(8 + i * 8, 8 + i * 8 + p.len())])),
                )
                .collect();
            let (symbols, _) = finish(
                &HashMap::from([(UnitId::ENTRY, captured)]),
                &HashMap::from([(UnitId::ENTRY, "/tmp/generic.wi".into())]),
                &HashMap::from([(UnitId::ENTRY, names)]),
                &[],
            );
            assert_eq!(symbols.len(), n + 1);
            assert_eq!(
                symbols
                    .iter()
                    .map(|s| s.details.type_params.len())
                    .sum::<usize>(),
                n
            );
            assert_eq!(
                symbols
                    .iter()
                    .find(|s| s.kind == SymbolKind::Interface)
                    .unwrap()
                    .details
                    .type_params,
                params
            );
            assert_eq!(
                symbols
                    .iter()
                    .map(|s| s.details.extends.len())
                    .sum::<usize>(),
                n
            );
            println!("generic_parameters={n} stored_parameter_names={n} stored_supertypes={n}");
        }
    }

    #[test]
    fn finish_accepts_escaped_owner_paths_and_names() {
        let paths = [
            "/tmp/project/main.wi",
            r"C:\Users\runneradmin\project\main.wi",
            r"\\?\C:\Users\runneradmin\project\main.wi",
            r"\\server\share\project\main.wi",
            "/tmp/quoted\"project/main.wi",
            "/tmp/tab\tnewline\n/main.wi",
            "/tmp/日本語/main.wi",
        ];
        let mut ids = std::collections::HashSet::new();
        for path in paths {
            for owner in [
                None,
                Some("run"),
                Some("Widget::run"),
                Some("escaped\"\\\nowner"),
            ] {
                let span = Span::new(2, 3, 1, 3);
                let mut facts = Facts::default();
                facts
                    .declarations
                    .push(Declaration::new("x", "binding", span, Some(Type::I64)));
                facts.reference(span, "x", facts.declarations[0].clone(), "read", false);
                let captured = CapturedUnit {
                    graph: CallGraph::default(),
                    indirect: Default::default(),
                    interfaces: Default::default(),
                    templates: Default::default(),
                    semantic: semantic::Captured::default(),
                    symbols: facts,
                    symbol_owners: owner
                        .map(|name| vec![(Span::new(0, 8, 1, 1), name.into())])
                        .unwrap_or_default(),
                    symbol_details: HashMap::new(),
                    declarations: HashMap::new(),
                    identities: HashMap::new(),
                    lambda_names: HashMap::new(),
                    lambda_owners: Default::default(),
                    rename_calls: Vec::new(),
                    direct: HashMap::new(),
                    own_effects: HashMap::new(),
                    dispatches: HashMap::new(),
                    dispatch_sites: HashMap::new(),
                };
                let captures = HashMap::from([(UnitId::ENTRY, captured)]);
                let paths = HashMap::from([(UnitId::ENTRY, path.into())]);
                let names =
                    HashMap::from([(UnitId::ENTRY, HashMap::from([("x".into(), vec![(2, 3)])]))]);
                let (symbols, references) = finish(&captures, &paths, &names, &[]);
                assert_eq!(symbols.len(), 1);
                assert_eq!(references.len(), 1);
                let expected = owner.map_or_else(|| "x".to_owned(), |name| format!("{name}::x"));
                assert_eq!(symbols[0].source_name.as_deref(), Some(expected.as_str()));
                assert_eq!(symbols[0].location.as_ref().unwrap().path, path);
                assert_eq!(references[0].target, symbols[0].id);
                assert!(
                    ids.insert(symbols[0].id.clone()),
                    "path/owner identities collided"
                );
                assert_eq!(
                    finish(&captures, &paths, &names, &[]),
                    (symbols, references)
                );
            }
        }
    }
}
