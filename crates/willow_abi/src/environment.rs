//! Catalogue and sole process-environment entry point for Willow configuration.
//!
//! Value interpretation lives in `settings` and the diagnostic owners. Reads are
//! on demand: no eager snapshot, map, allocation beyond std's returned value, or
//! change to the caller's caching lifetime. See `../TUNING.md` for the contract.

use std::ffi::OsString;

macro_rules! settings {
    ($($variant:ident => $name:literal),* $(,)?) => {
        /// A supported Willow configuration input (including explicit test hooks).
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Setting { $($variant),* }

        impl Setting {
            /// Complete catalogue; never iterated on a production read.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            pub const fn name(self) -> &'static str {
                match self { $(Self::$variant => $name),* }
            }
        }
    };
}

settings! {
    BlockingQueue => "WILLOW_BLOCKING_QUEUE",
    BlockingThreads => "WILLOW_BLOCKING_THREADS",
    BuildCommit => "WILLOW_BUILD_COMMIT",
    CargoHome => "WILLOW_CARGO_HOME",
    DebugErrors => "WILLOW_DEBUG_ERRORS",
    GcAssist => "WILLOW_GC_ASSIST",
    GcConcurrentMark => "WILLOW_GC_CONCURRENT_MARK",
    GcHandshakeTimeoutSecs => "WILLOW_GC_HANDSHAKE_TIMEOUT_SECS",
    GcLog => "WILLOW_GC_LOG",
    GcMarkThreads => "WILLOW_GC_MARK_THREADS",
    GcMeasure => "WILLOW_GC_MEASURE",
    GcMemoryLimit => "WILLOW_GC_MEMORY_LIMIT",
    GcMemoryLimitBytes => "WILLOW_GC_MEMORY_LIMIT_BYTES",
    GcNotify => "WILLOW_GC_NOTIFY",
    GcNurseryBytes => "WILLOW_GC_NURSERY_BYTES",
    GcPacer => "WILLOW_GC_PACER",
    GcProfile => "WILLOW_GC_PROFILE",
    GcPublicationStats => "WILLOW_GC_PUBLICATION_STATS",
    GcRemarkMaxBytes => "WILLOW_GC_REMARK_MAX_BYTES",
    GcRemarkMaxSlots => "WILLOW_GC_REMARK_MAX_SLOTS",
    GcRemarkMaxWorkNs => "WILLOW_GC_REMARK_MAX_WORK_NS",
    GcSatbBufferEntries => "WILLOW_GC_SATB_BUFFER_ENTRIES",
    GcStopTraceCapacity => "WILLOW_GC_STOP_TRACE_CAPACITY",
    GcStress => "WILLOW_GC_STRESS",
    GcTrace => "WILLOW_GC_TRACE",
    GcTraceCapacity => "WILLOW_GC_TRACE_CAPACITY",
    GcTraceVersion => "WILLOW_GC_TRACE_VERSION",
    GcVerifyBarrier => "WILLOW_GC_VERIFY_BARRIER",
    GcVerifyNoPin => "WILLOW_GC_VERIFY_NO_PIN",
    GcVerifyPublication => "WILLOW_GC_VERIFY_PUBLICATION",
    GcVerifyRegions => "WILLOW_GC_VERIFY_REGIONS",
    Home => "WILLOW_HOME",
    IncrementalVerify => "WILLOW_INCREMENTAL_VERIFY",
    KeepObject => "WILLOW_KEEP_OBJECT",
    LirLog => "WILLOW_LIR_LOG",
    PanicDepthLoadLog => "WILLOW_PANIC_DEPTH_LOAD_LOG",
    PanicEffects => "WILLOW_PANIC_EFFECTS",
    PanicEffectsLog => "WILLOW_PANIC_EFFECTS_LOG",
    PanicSnapshotReuse => "WILLOW_PANIC_SNAPSHOT_REUSE",
    CodegenCache => "WILLOW_CODEGEN_CACHE",
    CodegenCacheDir => "WILLOW_CODEGEN_CACHE_DIR",
    DaemonIdleSeconds => "WILLOW_DAEMON_IDLE_SECONDS",
    DaemonMemoryMb => "WILLOW_DAEMON_MEMORY_MB",
    CompilerOwner => "WILLOW_COMPILER_OWNER",
    QueryCache => "WILLOW_QUERY_CACHE",
    QueryCacheDir => "WILLOW_QUERY_CACHE_DIR",
    QueryCacheStats => "WILLOW_QUERY_CACHE_STATS",
    QueryLog => "WILLOW_QUERY_LOG",
    QueryStats => "WILLOW_QUERY_STATS",
    RetainProfile => "WILLOW_RETAIN_PROFILE",
    RebuildRuntime => "WILLOW_REBUILD_RUNTIME",
    RuntimeLib => "WILLOW_RUNTIME_LIB",
    SchedTrace => "WILLOW_SCHED_TRACE",
    TaskBudget => "WILLOW_TASK_BUDGET",
    TaskStackBytes => "WILLOW_TASK_STACK_BYTES",
    TaskTrace => "WILLOW_TASK_TRACE",
    TestLirBlockOrder => "WILLOW_TEST_LIR_BLOCK_ORDER",
    TimeQuantumMs => "WILLOW_TIME_QUANTUM_MS",
    UnitMemoryLog => "WILLOW_UNIT_MEMORY_LOG",
    VerificationDir => "WILLOW_VERIFICATION_DIR",
    VerificationRlimit => "WILLOW_VERIFICATION_RLIMIT",
    VerificationTimeoutMs => "WILLOW_VERIFICATION_TIMEOUT_MS",
    VerifyDebug => "WILLOW_VERIFY_DEBUG",
    Workers => "WILLOW_WORKERS",
    Z3 => "WILLOW_Z3",
}

impl Setting {
    #[inline]
    pub fn os(self) -> Option<OsString> {
        std::env::var_os(self.name())
    }

    #[inline]
    pub fn unicode(self) -> Result<String, std::env::VarError> {
        std::env::var(self.name())
    }
}
