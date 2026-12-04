//! Process diagnostic options, sampled once on first use of each setting.
//! Keep the historical predicates: presence, Unicode presence, `1`, and nonzero
//! are deliberately different. Operational/build options remain with their owners.

use std::sync::LazyLock;
use willow_abi::environment::Setting;

pub(crate) static LIR_LOG: LazyLock<bool> = LazyLock::new(|| Setting::LirLog.unicode().is_ok());
pub(crate) static VERIFY_DEBUG: LazyLock<bool> =
    LazyLock::new(|| Setting::VerifyDebug.unicode().is_ok());
pub(crate) static PANIC_DEPTH_LOAD_LOG: LazyLock<bool> =
    LazyLock::new(|| Setting::PanicDepthLoadLog.os().is_some());
pub(crate) static PANIC_EFFECTS_LOG: LazyLock<bool> =
    LazyLock::new(|| Setting::PanicEffectsLog.os().is_some());
pub(crate) static QUERY_STATS: LazyLock<bool> =
    LazyLock::new(|| Setting::QueryStats.os().is_some_and(|v| v == "1"));
pub(crate) static QUERY_LOG: LazyLock<QueryLog> =
    LazyLock::new(|| QueryLog::parse(Setting::QueryLog.os().as_deref()));
pub(crate) static QUERY_CACHE_STATS: LazyLock<bool> =
    LazyLock::new(|| Setting::QueryCacheStats.os().is_some_and(|v| v == "1"));
#[cfg(test)]
pub(crate) static RETAIN_PROFILE: LazyLock<bool> =
    LazyLock::new(|| Setting::RetainProfile.os().is_some_and(|v| v == "1"));
pub(crate) static INCREMENTAL_VERIFY: LazyLock<bool> =
    LazyLock::new(|| Setting::IncrementalVerify.os().is_some_and(|v| v == "1"));
pub(crate) static KEEP_OBJECT: LazyLock<bool> =
    LazyLock::new(|| Setting::KeepObject.os().is_some_and(|value| value != "0"));
pub(crate) static UNIT_MEMORY_LOG: LazyLock<bool> = LazyLock::new(|| {
    Setting::UnitMemoryLog
        .os()
        .is_some_and(|value| value != "0")
});

#[cfg(test)]
mod tests;

/// One selector for the two representations of query events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QueryLog {
    Off,
    Text,
    Json,
    Both,
}
impl QueryLog {
    fn parse(value: Option<&std::ffi::OsStr>) -> Self {
        match value.and_then(std::ffi::OsStr::to_str) {
            Some("1" | "text") => Self::Text,
            Some("json") => Self::Json,
            Some("both") => Self::Both,
            _ => Self::Off,
        }
    }
    pub(crate) fn text(self) -> bool {
        matches!(self, Self::Text | Self::Both)
    }
    pub(crate) fn json(self) -> bool {
        matches!(self, Self::Json | Self::Both)
    }
}
