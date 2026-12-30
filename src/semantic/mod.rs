pub(crate) mod array_parameters;
pub mod async_borrows;
pub(crate) mod builtin_constructors;
pub mod builtin_types;
pub mod call_graph;
pub(crate) mod callable_slots;
pub mod concurrency;
pub mod effects;
pub mod field_writes;
pub mod ids;
pub mod intrinsics;
pub mod method_slots;
pub mod symbols;
pub mod type_checker;

pub use concurrency::ConcurrencyAnalyzer;
pub use type_checker::TypeChecker;

pub(crate) mod analysis_symbols;
pub(crate) mod indirect_lock;
pub(crate) mod interface_instances;

pub(crate) mod scopes;

pub(crate) mod generic_inference;

pub mod verification;

pub(crate) mod dispatch_forest;
pub(crate) mod function_flow;
pub(crate) mod param_effects;
pub(crate) mod permanent_wait;
pub(crate) mod wait_summary;

pub(crate) mod array_evidence;
pub(crate) mod array_method_effects;

pub(crate) mod contract_projection;
