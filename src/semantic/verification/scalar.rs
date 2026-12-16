//! Constant-size proof summaries for scalar conversions and scalar Options.
use super::*;
use crate::semantic::intrinsics::{AdtMethod, Intrinsic, MethodName};

impl Encoder<'_> {
    pub(super) fn scalar_method(
        &mut self,
        name: MethodName,
        resolved: Option<Option<Intrinsic>>,
        object: &Value,
        gate: &Value,
    ) -> VerificationResult<Option<Value>> {
        match name {
            MethodName::Convert(target) | MethodName::CheckedConvert(target) => {
                let checked = matches!(name, MethodName::CheckedConvert(_));
                let canonical = if checked {
                    Intrinsic::IntegerCheckedConvert
                } else {
                    Intrinsic::IntegerConvert
                };
                let target = target.ty();
                let result = if checked {
                    Type::Generic("Option".into(), vec![target.clone()])
                } else {
                    target.clone()
                };
                if !resolved.is_none_or(|id| id == Some(canonical))
                    || !crate::semantic::intrinsics::matches_signature(
                        &object.ty,
                        name,
                        canonical,
                        &[],
                        &result,
                    )
                {
                    return Err(Unsupported.error("unsupported scalar conversion"));
                }
                let text = if checked {
                    format!(
                        "(ite {} ({} {}) {})",
                        data::domain(&target, &object.text),
                        constructor(&result, 0),
                        object.text,
                        constructor(&result, 1)
                    )
                } else {
                    object.text.clone()
                };
                self.typed_node(text, &result).map(Some)
            }
            MethodName::Adt(method) if data::scalar_option(&object.ty).is_some() => {
                let present = format!("((_ is {}) {})", constructor(&object.ty, 0), object.text);
                match method {
                    AdtMethod::IsSome => self.node(present, true).map(Some),
                    AdtMethod::IsNone => self.node(format!("(not {present})"), true).map(Some),
                    AdtMethod::Unwrap => {
                        self.guard(gate, present)?;
                        self.typed_node(
                            format!("({} {})", selector(&object.ty, 0, 0), object.text),
                            data::scalar_option(&object.ty).expect("scalar option receiver"),
                        )
                        .map(Some)
                    }
                    _ => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }
}
