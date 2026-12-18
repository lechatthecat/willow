use super::{ErrorCode, Status};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::fmt::Write;
use std::sync::Arc;

pub(super) type VerificationResult<T> = Result<T, VerificationError>;

#[derive(Debug, Clone)]
pub(super) struct VerificationError {
    pub kind: FailureKind,
    pub message: Cow<'static, str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FailureKind {
    Unsupported,
    Infrastructure,
    Counterexample,
    VacuousPrecondition,
}

impl FailureKind {
    pub(super) fn error(self, message: impl Into<Cow<'static, str>>) -> VerificationError {
        VerificationError {
            kind: self,
            message: message.into(),
        }
    }

    pub fn code(self) -> ErrorCode {
        match self {
            Self::Unsupported => ErrorCode::E2631,
            Self::Infrastructure => ErrorCode::E2632,
            Self::Counterexample | Self::VacuousPrecondition => ErrorCode::E2630,
        }
    }

    pub fn status(self) -> Status {
        match self {
            Self::Unsupported | Self::Infrastructure => Status::Unknown,
            Self::Counterexample => Status::Counterexample,
            Self::VacuousPrecondition => Status::VacuousPrecondition,
        }
    }
}

/// Failures cross unit and revision boundaries. Keep one immutable link per
/// failed producer, shared by the local schedule and retained readers. Hash
/// only the new link and the immediate cause's version.
#[derive(Debug)]
pub(super) struct FunctionFailure {
    kind: FailureKind,
    text: Cow<'static, str>,
    cause: Option<Arc<Self>>,
    pub version: [u8; 32],
}

impl From<VerificationError> for FunctionFailure {
    fn from(error: VerificationError) -> Self {
        Self::new(error.kind, error.message, None)
    }
}

impl FunctionFailure {
    fn new(kind: FailureKind, text: Cow<'static, str>, cause: Option<Arc<Self>>) -> Self {
        let mut hash = Sha256::new();
        hash.update([kind as u8, u8::from(cause.is_some())]);
        if let Some(child) = &cause {
            hash.update(child.version);
        }
        hash.update(text.as_bytes());
        Self {
            kind,
            text,
            cause,
            version: hash.finalize().into(),
        }
    }

    pub fn dependency(name: &str, cause: &Arc<Self>) -> Self {
        Self::new(
            FailureKind::Unsupported,
            Cow::Owned(name.to_owned()),
            Some(Arc::clone(cause)),
        )
    }

    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    // Count each newly allocated cause exactly once, excluding allocator
    // overhead and the separate producer records that point at it.
    pub fn retained_bytes(&self) -> usize {
        size_of::<Self>()
            + 2 * size_of::<usize>()
            + match &self.text {
                Cow::Borrowed(_) => 0,
                Cow::Owned(text) => text.capacity(),
            }
    }

    #[cfg(test)]
    pub fn cause(&self) -> Option<&Arc<Self>> {
        self.cause.as_ref()
    }

    pub fn message(&self) -> String {
        let mut text = String::new();
        let mut current = self;
        while let Some(cause) = &current.cause {
            write!(text, "dependency `{}` is unverified: ", current.text)
                .expect("formatting into a String cannot fail");
            current = cause;
        }
        text.push_str(&current.text);
        text
    }
}

// The last surviving export may own an arbitrarily deep suffix.
impl Drop for FunctionFailure {
    fn drop(&mut self) {
        let mut tail = self.cause.take();
        while let Some(mut node) = tail.and_then(Arc::into_inner) {
            tail = node.cause.take();
        }
    }
}
