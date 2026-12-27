//! Free builtin names are resolved only after lexical and declared functions.
//! HIR/LIR carry the resulting symbol, whose enum is cached by the interner.

use super::*;

macro_rules! free_builtins {
    ($($variant:ident => ($name:literal, $runtime:expr, $result:ident)),* $(,)?) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
        pub enum FreeBuiltin { $($variant),* }
        impl FreeBuiltin {
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];
            pub fn from_name(name: &str) -> Option<Self> {
                match name { $($name => Some(Self::$variant),)* _ => None }
            }
            pub fn name(self) -> &'static str { match self { $(Self::$variant => $name),* } }
            pub(crate) fn runtime(self) -> Option<&'static str> { match self { $(Self::$variant => $runtime),* } }
            pub(crate) fn result(self) -> Type {
                if self == Self::Recover {
                    return B::Option.apply(vec![Type::Named("PanicInfo".into())]);
                }
                match self { $(Self::$variant => Type::$result),* }
            }
        }
    };
}

free_builtins! {
    LocalExecutorEnter => ("$local_executor_enter", Some(rt::willow_local_executor_enter), Bool),
    SharedArrayFinish => ("$shared_array_finish", Some(rt::willow_shared_array_finish), Void),
    LocalExecutorExit => ("$local_executor_exit", Some(rt::willow_local_executor_exit), Void),
    Format => ("format", None, String),
    Panic => ("panic", None, Never),
    Recover => ("recover", None, Void),
    Join => ("join", None, Void),
    Pow => ("pow", None, F64),
    Powf => ("powf", None, F64),
    GcCollect => ("gc_collect", Some(rt::willow_gc_collect), Void),
    GcMinorCollect => ("gc_minor_collect", Some(rt::willow_gc_minor_collect), Void),
    SchedLocalPopHits => ("sched_local_pop_hits", Some(rt::willow_sched_local_pop_hits), I64),
    SchedGlobalPopHits => ("sched_global_pop_hits", Some(rt::willow_sched_global_pop_hits), I64),
    SchedGlobalPopAttempts => ("sched_global_pop_attempts", Some(rt::willow_sched_global_pop_attempts), I64),
    SchedStealAttempts => ("sched_steal_attempts", Some(rt::willow_sched_steal_attempts), I64),
    SchedStealSuccesses => ("sched_steal_successes", Some(rt::willow_sched_steal_successes), I64),
    SchedStealFailures => ("sched_steal_failures", Some(rt::willow_sched_steal_failures), I64),
    SchedVictimLocks => ("sched_victim_locks", Some(rt::willow_sched_victim_locks), I64),
    SchedGlobalPushes => ("sched_global_pushes", Some(rt::willow_sched_global_pushes), I64),
    SchedLocalPushes => ("sched_local_pushes", Some(rt::willow_sched_local_pushes), I64),
    GcTaskFrameDiagnostics => ("gc_task_frame_diagnostics", Some(rt::willow_gc_task_frame_diagnostics), Void),
    GcAllocatedBytes => ("gc_allocated_bytes", Some(rt::willow_gc_allocated_bytes), I64),
    GcTotalAllocatedBytes => ("gc_total_allocated_bytes", Some(rt::willow_gc_total_allocated_bytes), I64),
    GcTlabFastAllocations => ("gc_tlab_fast_allocations", Some(rt::willow_gc_tlab_fast_allocations), I64),
    GcTlabSlowAllocations => ("gc_tlab_slow_allocations", Some(rt::willow_gc_tlab_slow_allocations), I64),
    GcTlabRefills => ("gc_tlab_refills", Some(rt::willow_gc_tlab_refills), I64),
    GcTlabLargeAllocations => ("gc_tlab_large_allocations", Some(rt::willow_gc_tlab_large_allocations), I64),
    GcTlabReservedBytes => ("gc_tlab_reserved_bytes", Some(rt::willow_gc_tlab_reserved_bytes), I64),
    GcMinorCollections => ("gc_minor_collections", Some(rt::willow_gc_minor_collections), I64),
    GcPromotedObjects => ("gc_promoted_objects", Some(rt::willow_gc_promoted_objects), I64),
    GcMovedObjects => ("gc_moved_objects", Some(rt::willow_gc_moved_objects), I64),
    GcPauseCount => ("gc_pause_count", Some(rt::willow_gc_pause_count), I64),
    GcPauseTotalNs => ("gc_pause_total_ns", Some(rt::willow_gc_pause_total_ns), I64),
    GcPauseMaxNs => ("gc_pause_max_ns", Some(rt::willow_gc_pause_max_ns), I64),
    GcSurvivorCopies => ("gc_survivor_copies", Some(rt::willow_gc_survivor_copies), I64),
    GcSurvivorBytes => ("gc_survivor_bytes", Some(rt::willow_gc_survivor_bytes), I64),
    GcTenuredObjects => ("gc_tenured_objects", Some(rt::willow_gc_tenured_objects), I64),
    GcTenuredBytes => ("gc_tenured_bytes", Some(rt::willow_gc_tenured_bytes), I64),
    GcPinnedPromotions => ("gc_pinned_promotions", Some(rt::willow_gc_pinned_promotions), I64),
    GcSurvivorSpaceReserved => ("gc_survivor_space_reserved", Some(rt::willow_gc_survivor_space_reserved), I64),
    GcSurvivorSpaceLive => ("gc_survivor_space_live", Some(rt::willow_gc_survivor_space_live), I64),
    GcRememberedSetSize => ("gc_remembered_set_size", Some(rt::willow_gc_remembered_set_size), I64),
    GcDirtyCardCount => ("gc_dirty_card_count", Some(rt::willow_gc_dirty_card_count), I64),
    GcWriteBarrierHits => ("gc_write_barrier_hits", Some(rt::willow_gc_write_barrier_hits), I64),
    GcOldRegionCount => ("gc_old_region_count", Some(rt::willow_gc_old_region_count), I64),
    GcOldRegionReservedBytes => ("gc_old_region_reserved_bytes", Some(rt::willow_gc_old_region_reserved_bytes), I64),
    GcOldRegionLiveBytes => ("gc_old_region_live_bytes", Some(rt::willow_gc_old_region_live_bytes), I64),
    GcOldRegionFragmentationBytes => ("gc_old_region_fragmentation_bytes", Some(rt::willow_gc_old_region_fragmentation_bytes), I64),
    GcLargeObjectRegionCount => ("gc_large_object_region_count", Some(rt::willow_gc_large_object_region_count), I64),
    GcPinnedRegionCount => ("gc_pinned_region_count", Some(rt::willow_gc_pinned_region_count), I64),
    GcOldRegionAllocations => ("gc_old_region_allocations", Some(rt::willow_gc_old_region_allocations), I64),
    GcOldRegionReuses => ("gc_old_region_reuses", Some(rt::willow_gc_old_region_reuses), I64),
    GcOldRegionsReleased => ("gc_old_regions_released", Some(rt::willow_gc_old_regions_released), I64),
    GcMajorCollections => ("gc_major_collections", Some(rt::willow_gc_major_collections), I64),
    Sleep => ("sleep", Some(rt::willow_task_sleep), Void),
    Yield => ("yield", Some(rt::willow_task_yield), Void),
}

impl FreeBuiltin {
    /// A single panic argument is a plain message, even with braces.
    pub(crate) fn interpolates(self, arity: usize) -> bool {
        self == Self::Format || (self == Self::Panic && arity != 1)
    }

    /// Consume placeholders in source order without decoding literal text.
    /// Display accepts several types and supplies no concrete witness.
    pub(crate) fn interpolation_parameters(
        spec: &str,
    ) -> Result<Vec<Option<&'static Type>>, String> {
        use crate::interpolate::{SourceSegment, visit_ranges};
        static PRECISION: Type = Type::F64;
        let mut params = Vec::new();
        visit_ranges(spec, |segment| match segment {
            SourceSegment::Literal(_) => {}
            SourceSegment::Display => params.push(None),
            SourceSegment::F64(_) => params.push(Some(&PRECISION)),
        })
        .map_err(|error| error.message())?;
        Ok(params)
    }

    /// Shared by symbol registration and omitted signature inference.
    /// Variadic operations supply their own argument checks.
    pub(crate) fn fixed_parameters(self) -> Option<&'static [Type]> {
        static POW: [Type; 2] = [Type::F64, Type::F64];
        static MESSAGE: [Type; 1] = [Type::String];
        static DELAY: [Type; 1] = [Type::I64];
        match self {
            Self::Format | Self::Join => None,
            Self::Pow | Self::Powf => Some(&POW),
            Self::Panic => Some(&MESSAGE),
            Self::Sleep => Some(&DELAY),
            _ => Some(&[]),
        }
    }

    /// These operations neither expose nor rebind caller storage. This is not
    /// an effect/purity classification: suspension, GC and argument effects remain.
    pub(crate) fn storage_independent(self) -> bool {
        matches!(
            self,
            Self::Pow
                | Self::Powf
                | Self::Sleep
                | Self::Yield
                | Self::GcCollect
                | Self::GcMinorCollect
                | Self::GcTaskFrameDiagnostics
        ) || (self.is_stat() && self.fixed_parameters() == Some(&[]))
    }

    pub(crate) fn function_id(self) -> FunctionId {
        FunctionId::method(TypeId::local("$builtin"), self.name())
    }
    pub(crate) fn addressable(self) -> bool {
        matches!(self, Self::Pow | Self::Powf)
    }
    pub(crate) fn suspends(self) -> bool {
        matches!(self, Self::Sleep | Self::Yield)
    }
    pub(crate) fn is_stat(self) -> bool {
        self.runtime().is_some() && self.result() == Type::I64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::Lexer;
    use crate::parser::ast::ExprKind;
    use crate::parser::iter::{AstEvent, AstWalk};
    use crate::parser::{Parser, ast::Expr};
    use crate::semantic::type_checker::TypeChecker;

    fn checked(source: &str) -> (crate::parser::ast::Program, TypeChecker) {
        let (program, errors) = Parser::new(Lexer::new(source).tokenize().unwrap()).parse();
        assert!(errors.is_empty(), "{errors:?}");
        let mut checker = TypeChecker::new();
        checker.check_program(&program);
        assert!(
            !checker
                .errors
                .iter()
                .any(|d| d.severity == crate::diagnostics::Severity::Error),
            "{:?}",
            checker.errors
        );
        (program, checker)
    }

    #[test]
    fn storage_independent_builtin_catalog_excludes_storage_consumers() {
        for &builtin in FreeBuiltin::ALL {
            if builtin.is_stat() {
                assert_eq!(builtin.fixed_parameters(), Some(&[][..]), "{builtin:?}");
            }
            if builtin.storage_independent() {
                assert!(
                    builtin
                        .fixed_parameters()
                        .unwrap()
                        .iter()
                        .all(|t| matches!(t, Type::I64 | Type::F64))
                );
                assert!(matches!(
                    builtin.result(),
                    Type::Void | Type::I64 | Type::F64
                ));
            }
        }
        for builtin in [
            FreeBuiltin::Join,
            FreeBuiltin::LocalExecutorEnter,
            FreeBuiltin::LocalExecutorExit,
            FreeBuiltin::SharedArrayFinish,
        ] {
            assert!(!builtin.storage_independent());
        }
    }

    #[test]
    fn builtin_name_resolution_catalog_identity_roundtrip() {
        for &builtin in FreeBuiltin::ALL {
            assert_eq!(FreeBuiltin::from_name(builtin.name()), Some(builtin));
            let id = builtin.function_id();
            assert_eq!(id.builtin(), Some(builtin));
            assert_ne!(id, FunctionId::free(builtin.name()));
            assert_eq!(FunctionId::free(builtin.name()).builtin(), None);
            assert_eq!(
                FunctionId::method(TypeId::local("User"), builtin.name()).builtin(),
                None
            );
            let encoded = serde_json::to_string(&id).unwrap();
            let restored: FunctionId = serde_json::from_str(&encoded).unwrap();
            assert_eq!(restored.builtin(), Some(builtin));
        }
    }

    #[test]
    fn builtin_name_resolution_each_builtin_and_arity() {
        for &builtin in FreeBuiltin::ALL {
            let name = builtin.name();
            // Compiler-inserted local scope entries are covered through the
            // source `local {}` parser and execution tests, never raw `$` calls.
            if name.starts_with('$') {
                continue;
            }
            let args = match builtin {
                FreeBuiltin::Format => "\"{}\", 42",
                FreeBuiltin::Panic => "\"stop\"",
                FreeBuiltin::Sleep => "0",
                FreeBuiltin::Pow | FreeBuiltin::Powf => "2.0, 3.0",
                FreeBuiltin::Join => "spawn value()",
                _ => "",
            };
            let (program, checker) = checked(&format!(
                "fn value() -> i64 {{ return 42; }} fn main() {{ {name}({args}); }}"
            ));
            let found = program
                .items
                .iter()
                .filter_map(|item| match item {
                    crate::parser::ast::Item::Function(f) => Some(&f.body),
                    _ => None,
                })
                .flat_map(|body| AstWalk::new(AstEvent::Block(body)))
                .filter_map(|event| match event {
                    AstEvent::Expr(Expr {
                        kind: ExprKind::Call { data: c },

                        id: _c_id,
                        ..
                    }) if c.callee == name => Some(_c_id.to_owned()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            assert_eq!(found.len(), 1, "{name}");
            assert_eq!(
                checker.builtin_calls.free(&found[0]),
                Some(builtin),
                "{name}"
            );
            for arity in [0, 1, 2] {
                let params = (0..arity)
                    .map(|i| format!("x{i}: i64"))
                    .collect::<Vec<_>>()
                    .join(",");
                let args = vec!["42"; arity].join(",");
                let (program, checker) = checked(&format!(
                    "fn {name}({params}) -> i64 {{ return 42; }} fn main() {{ let v: i64 = {name}({args}); }}"
                ));
                for event in program
                    .items
                    .iter()
                    .filter_map(|item| match item {
                        crate::parser::ast::Item::Function(f) => Some(&f.body),
                        _ => None,
                    })
                    .flat_map(|body| AstWalk::new(AstEvent::Block(body)))
                {
                    if let AstEvent::Expr(Expr {
                        kind: ExprKind::Call { data: _c },

                        id: _c_id,
                        ..
                    }) = event
                    {
                        assert_eq!(
                            checker.builtin_calls.free(&_c_id.to_owned()),
                            None,
                            "{name}/{arity}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn builtin_name_resolution_linear_checked_and_hir_calls() {
        let mut measurements = Vec::new();
        for count in [1, 8, 64, 256] {
            let source = format!("fn main() {{ {} }}", "format(\"{}\", 42);".repeat(count));
            let (program, checker) = checked(&source);
            let (hir, errors) = crate::ir::lower::lower_program_with(
                &program,
                &crate::ir::lower::SemanticFacts::from_checker(&checker),
            );
            assert!(errors.is_empty(), "{errors:?}");
            let resolved = hir.functions.iter().flat_map(|f| f.body.iter().flat_map(|stmt| stmt.child_exprs()).flat_map(|expr| expr.walk_postorder(true))).filter(|e| matches!(&e.kind, crate::ir::typed_ast::HirExprKind::Call { callee, .. } if callee.builtin() == Some(FreeBuiltin::Format))).count();
            assert_eq!(resolved, count);
            let lir = crate::ir::lowered::lower_program(&hir);
            let instructions: usize = lir
                .functions
                .iter()
                .flat_map(|f| &f.blocks)
                .map(|b| b.instrs.len())
                .sum();
            measurements.push((count, instructions));
            println!("calls={count} resolved={resolved} lir_instructions={instructions}");
        }
        let (n0, size0) = measurements[0];
        let (n1, size1) = measurements[1];
        assert!(size1 > size0);
        for (n, size) in measurements {
            assert_eq!((size - size0) * (n1 - n0), (size1 - size0) * (n - n0));
        }
    }
}
