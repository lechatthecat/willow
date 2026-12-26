//! Query summaries for finite value/storage intrinsics. Synchronization and
//! external state keep their dedicated barriers. Identity comes from the checker,
//! never a method spelling; effects and writes come from the compiler catalog.
use crate::semantic::intrinsics::{Intrinsic, IntrinsicWrite, builtin_target_effects};
use willow_abi::RuntimeEffects;

#[derive(Clone, Copy)]
pub(super) struct Summary {
    pub effects: RuntimeEffects,
    pub writes: IntrinsicWrite,
}
impl Summary {
    pub fn finite(self) -> bool {
        !self
            .effects
            .intersects(RuntimeEffects::MAY_BLOCK.union(RuntimeEffects::MAY_SUSPEND))
    }
    pub fn no_panic(self) -> bool {
        !self
            .effects
            .intersects(RuntimeEffects::MAY_PANIC.union(RuntimeEffects::MAY_CHECKED_PANIC))
    }
}

pub(super) fn summary(intrinsic: Intrinsic) -> Option<Summary> {
    static SUMMARIES: std::sync::OnceLock<std::collections::HashMap<Intrinsic, Summary>> =
        std::sync::OnceLock::new();
    SUMMARIES
        .get_or_init(|| {
            Intrinsic::ALL
                .iter()
                .filter_map(|&id| Some((id, describe(id)?)))
                .collect()
        })
        .get(&intrinsic)
        .copied()
}

fn describe(intrinsic: Intrinsic) -> Option<Summary> {
    use Intrinsic::*;
    match intrinsic {
        I64ToString
        | IntegerConvert
        | IntegerWrappingConvert
        | IntegerCheckedConvert
        | ScalarParse
        | StringParseF64
        | MapInsert
        | MapGet
        | MapContains
        | MapLen
        | MapGetOr
        | MapIncrement
        | MapIsEmpty
        | ScalarToString
        | F64ToString
        | BoolToString
        | I64WrappingAdd
        | I64WrappingSub
        | I64WrappingMul
        | I64WrappingNeg
        | I64CheckedAdd
        | I64CheckedSub
        | I64CheckedMul
        | I64CheckedNeg
        | StringToString
        | StringLen
        | StringIsEmpty
        | StringSubstring
        | StringByteAt
        | StringSplit
        | StringContains
        | StringFind
        | StringEndsWith
        | ScalarCompareTo
        | StringCompareTo
        | StringReplace
        | StringTrimStart
        | StringTrimEnd
        | StringToLower
        | StringToUpper
        | StringTrim
        | StringRepeat
        | StringStartsWith
        | ArrayLen
        | StringConcatArray
        | ArrayResize
        | ArrayInit
        | StringDebug
        | ArrayCopy
        | FrozenArrayIsEmpty
        | FrozenArrayLen => Some(Summary {
            effects: builtin_target_effects(&intrinsic.function_id())?,
            writes: intrinsic.storage_effect().0,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_std_builtin_catalog_preserves_effects() {
        for &intrinsic in Intrinsic::ALL {
            if let Some(summary) = summary(intrinsic) {
                assert_eq!(
                    Some(summary.effects),
                    builtin_target_effects(&intrinsic.function_id())
                );
                assert!(summary.writes == intrinsic.storage_effect().0);
                assert!(summary.writes != IntrinsicWrite::External);
                assert!(summary.finite());
            }
        }
        assert!(summary(Intrinsic::I64WrappingMul).unwrap().no_panic());
        assert!(!summary(Intrinsic::StringByteAt).unwrap().no_panic());
        assert!(summary(Intrinsic::ArrayResize).unwrap().writes == IntrinsicWrite::Receiver);
        for intrinsic in [
            Intrinsic::AtomicLoad,
            Intrinsic::AtomicStore,
            Intrinsic::ChannelSend,
            Intrinsic::TaskJoin,
            Intrinsic::TokenCancel,
            Intrinsic::CellGet,
        ] {
            assert!(summary(intrinsic).is_none());
        }
    }
}
