//! Compiler-owned constructors. Source-backed classes (including Array) use
//! their declarations instead. Spelling, parameter and result shape live here;
//! checking diagnostics and runtime emission remain in their owning layers.
use super::builtin_types::{self, BuiltinTypeId as B, TypeName};
use crate::parser::ast::Type;
use willow_abi::runtime_symbols::names as rt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstructorParam {
    None,
    I64,
    Bool,
    Element,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConstructorResult {
    Named,
    Generic(usize),
}

macro_rules! constructors {
    ($($id:ident: $class:ident, $method:literal, $param:ident, $result:expr, $runtime:ident;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub(crate) enum BuiltinConstructor { $($id,)+ }
        impl BuiltinConstructor {
            #[cfg(test)]
            pub(crate) const ALL: &[Self] = &[$(Self::$id,)+];
            pub(crate) fn lookup(class: Option<B>, method: &str) -> Option<Self> {
                match (class?, method) {
                    $((B::$class, $method) => Some(Self::$id),)+
                    _ => None,
                }
            }
            pub(crate) const fn class(self) -> B {
                match self { $(Self::$id => B::$class,)+ }
            }
            #[cfg(test)]
            pub(crate) const fn method(self) -> &'static str {
                match self { $(Self::$id => $method,)+ }
            }
            pub(crate) const fn param(self) -> ConstructorParam {
                match self { $(Self::$id => ConstructorParam::$param,)+ }
            }
            pub(crate) const fn result(self) -> ConstructorResult {
                match self { $(Self::$id => $result,)+ }
            }
            pub(crate) const fn runtime(self) -> &'static str {
                match self { $(Self::$id => rt::$runtime,)+ }
            }
        }
    };
}
use ConstructorResult::{Generic, Named};
constructors! {
    Map: Map, "new", None, Generic(2), willow_map_new;
    Channel: Channel, "new", None, Generic(1), willow_channel_new;
    BoundedChannel: Channel, "with_capacity", I64, Generic(1), willow_channel_new_bounded;
    Mutex: Mutex, "new", Element, Generic(1), willow_async_mutex_new;
    RwLock: RwLock, "new", Element, Generic(1), willow_async_rwlock_new;
    BlockingCell: BlockingCell, "new", Element, Generic(1), willow_blocking_cell_new;
    BlockingRwCell: BlockingRwCell, "new", Element, Generic(1), willow_blocking_rw_cell_new;
    AtomicI64: AtomicI64, "new", I64, Named, willow_atomic_i64_new;
    AtomicBool: AtomicBool, "new", Bool, Named, willow_atomic_bool_new;
    CancellationToken: CancellationToken, "new", None, Named, willow_cancellation_token_new;
    TaskScope: TaskScope, "new", None, Named, willow_task_scope_new;
}

impl BuiltinConstructor {
    pub(crate) fn resolve<N: TypeName>(class: &N, method: &str) -> Option<Self> {
        Self::lookup(builtin_types::resolve_name(class), method)
    }

    pub(crate) const fn arity(self) -> usize {
        match self.param() {
            ConstructorParam::None => 0,
            _ => 1,
        }
    }

    pub(crate) const fn transfers(self) -> bool {
        matches!(self.param(), ConstructorParam::Element)
    }

    pub(crate) const fn scheduler_lock(self) -> bool {
        matches!(self, Self::Mutex | Self::RwLock)
    }

    pub(crate) const fn contextual_placeholders(self) -> bool {
        matches!(self, Self::Map | Self::Channel | Self::BoundedChannel)
    }

    pub(crate) const fn type_arity(self) -> usize {
        match self.result() {
            Named => 0,
            Generic(n) => n,
        }
    }

    pub(crate) fn result_type<N: From<&'static str>>(self, args: Vec<Type<N>>) -> Type<N> {
        debug_assert_eq!(args.len(), self.type_arity());
        match self.result() {
            Named => Type::Named(self.class().source_name().into()),
            Generic(_) => Type::Generic(self.class().source_name().into(), args),
        }
    }

    pub(crate) fn placeholder_result(self) -> Type {
        self.result_type(vec![Type::Void; self.type_arity()])
    }

    /// Validate the catalog shape with the layer's own argument compatibility
    /// rule. No allocations or payload walks; only the single parameter is read.
    pub(crate) fn accepts<N: TypeName, A>(
        self,
        result: &Type<N>,
        args: &[A],
        compatible: impl FnOnce(&Type<N>, &A) -> bool,
    ) -> bool {
        let Some(result) = builtin_types::resolve(result) else {
            return false;
        };
        let type_arity = self.type_arity();
        if result.id != self.class()
            || result.args.len() != type_arity
            || args.len() != self.arity()
        {
            return false;
        }
        match self.param() {
            ConstructorParam::None => true,
            ConstructorParam::I64 => compatible(&Type::I64, &args[0]),
            ConstructorParam::Bool => compatible(&Type::Bool, &args[0]),
            ConstructorParam::Element => compatible(&result.args[0], &args[0]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::semantic::ids::TypeId;

    #[test]
    fn constructor_catalog_shapes_and_identity() {
        // Independent expectations for every public compiler-owned constructor.
        let cases = [
            ("Map", "new", vec![Type::String, Type::I64], vec![]),
            ("Channel", "new", vec![Type::String], vec![]),
            (
                "Channel",
                "with_capacity",
                vec![Type::String],
                vec![Type::I64],
            ),
            ("Mutex", "new", vec![Type::String], vec![Type::String]),
            ("RwLock", "new", vec![Type::String], vec![Type::String]),
            (
                "BlockingCell",
                "new",
                vec![Type::String],
                vec![Type::String],
            ),
            (
                "BlockingRwCell",
                "new",
                vec![Type::String],
                vec![Type::String],
            ),
            ("AtomicI64", "new", vec![], vec![Type::I64]),
            ("AtomicBool", "new", vec![], vec![Type::Bool]),
            ("CancellationToken", "new", vec![], vec![]),
            ("TaskScope", "new", vec![], vec![]),
        ];
        assert_eq!(cases.len(), BuiltinConstructor::ALL.len());
        for (name, method, type_args, args) in cases {
            let class = B::from_name(name).unwrap();
            let constructor = BuiltinConstructor::lookup(Some(class), method).unwrap();
            assert_eq!(constructor.class(), class);
            assert_eq!(constructor.method(), method);
            assert_eq!(constructor.arity(), args.len());
            let result: Type = class.apply(type_args);
            assert!(constructor.accepts(&result, &args, |a, b| a == b), "{name}");
            assert!(!constructor.accepts(&Type::I64, &args, |a, b| a == b));
            assert!(!constructor.accepts(&result, &vec![Type::I64; args.len() + 1], |a, b| a == b));
            if !args.is_empty() {
                assert!(!constructor.accepts(&result, &[] as &[Type], |a, b| a == b));
                assert!(!constructor.accepts(&result, &[Type::F64], |a, b| a == b));
            }
            assert_eq!(
                BuiltinConstructor::resolve(&TypeId::local(name), method),
                Some(constructor)
            );
            assert_eq!(
                BuiltinConstructor::resolve(
                    &TypeId::from_source_name(&format!("user::{name}")),
                    method
                ),
                None
            );
            assert_eq!(BuiltinConstructor::lookup(Some(class), "unknown"), None);
        }
        assert_eq!(BuiltinConstructor::lookup(Some(B::Array), "new"), None);
    }

    #[test]
    fn constructor_catalog_rejects_wrong_result_arity_and_owner() {
        for constructor in BuiltinConstructor::ALL {
            let result: Type =
                Type::Generic(constructor.class().source_name().into(), vec![Type::I64; 3]);
            let args: Vec<Type> = vec![Type::I64; constructor.arity()];
            assert!(!constructor.accepts(&result, &args, |_, _| true));
            let result: Type = B::Result.apply(vec![Type::I64, Type::String]);
            assert!(!constructor.accepts(&result, &args, |_, _| true));
        }
    }

    #[test]
    fn constructor_catalog_work_is_bounded_per_call() {
        use std::cell::Cell;
        for calls in [1, 16, 256] {
            for depth in [1, 16, 256] {
                let mut payload: Type = Type::I64;
                for _ in 0..depth {
                    payload = Type::Array(Box::new(payload));
                }
                let result = B::Mutex.apply(vec![payload]);
                let visits = Cell::new(0);
                for _ in 0..calls {
                    assert!(BuiltinConstructor::Mutex.accepts(&result, &[()], |_, _| {
                        visits.set(visits.get() + 1);
                        true
                    }));
                }
                assert_eq!(visits.get(), calls);
                println!(
                    "calls={calls} payload_depth={depth} parameter_visits={}",
                    visits.get()
                );
            }
        }
    }
}
