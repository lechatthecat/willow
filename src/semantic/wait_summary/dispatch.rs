//! Checked declaration inputs for final waiting dispatch.
use super::{FunctionId, HashMap, TypeId};
use crate::semantic::interface_instances::Selection;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Class {
        receiver: TypeId,
        method: String,
        open: bool,
    },
    Interface {
        method: FunctionId,
        key: Option<String>,
    },
    Static,
}

pub(crate) type Controls = HashMap<FunctionId, HashMap<usize, Kind>>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Class {
    pub(crate) name: TypeId,
    pub(crate) base: Option<TypeId>,
    pub(crate) methods: std::collections::BTreeSet<FunctionId>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Inventory {
    pub(crate) classes: HashMap<TypeId, Class>,
    pub(crate) interfaces: HashMap<FunctionId, Vec<(FunctionId, Selection)>>,
    pub(crate) imports: Arc<HashMap<String, String>>,
}
