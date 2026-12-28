//! Target-independent contracts shared by the Willow compiler and runtime.
//!
//! Layouts are expressed in mixed storage words, pointer slots, fixed-width discriminants,
//! and semantic slot kinds. A consumer supplies its target pointer width only
//! when converting a descriptor to byte offsets or allocation sizes. This
//! keeps cross-compilation independent of the host Rust process layout.

/// Bits returned by `willow_unwind_reason`. Both may be set: cancellation is
/// sticky, while a panic raised by cleanup can be recovered independently.
pub mod unwind_reason {
    pub const NONE: i32 = 0;
    pub const PANIC: i32 = 1;
    pub const CANCEL: i32 = 2;
}

/// Operation and integer width for recoverable overflow diagnostics. The legacy
/// signed-64 operation numbers remain unchanged.
pub mod integer_overflow {
    pub const fn encode(operation: i64, bits: u32, signed: bool) -> i64 {
        if bits == 64 && signed {
            operation
        } else {
            operation | ((bits as i64) << 8) | ((signed as i64) << 16)
        }
    }
    pub const fn decode(kind: i64) -> (i64, u32, bool) {
        if kind < 256 {
            (kind, 64, true)
        } else {
            (
                kind & 255,
                ((kind >> 8) & 255) as u32,
                kind & (1 << 16) != 0,
            )
        }
    }
}

pub mod c;
pub mod callback;
#[doc = include_str!("../ENVIRONMENT.md")]
pub mod environment;
#[cfg(test)]
#[path = "environment/tests.rs"]
mod environment_tests;
pub mod ffi;
pub mod fingerprint;
pub mod future_task;
pub mod native;
pub mod plugin;
pub mod runtime_type_ids;
pub mod schema;
#[doc = include_str!("../TUNING.md")]
pub mod settings;
pub mod sync;
pub use schema::RUNTIME_ABI;
// Keep the existing descriptor-type import path available to ABI consumers.
pub use runtime_type_ids::{GC_BITMAP_FRAME_TYPE_ID, GC_BITMAP_TYPE_ID, is_bitmap_type};

/// Reserved non-null value while a compiler-owned string literal slot is being
/// initialized. GC payloads are aligned and cannot have this address. Readers
/// must acquire-load the slot and call the runtime for zero or this value.
pub const STRING_LITERAL_INITIALIZING: usize = 1;

/// Tag bit in word 0 of a function value (its code word): the body may raise,
/// so a call through it runs the panic-depth protocol. Generated function code
/// is 64-byte aligned, so callers mask off `FUNCTION_CODE_FLAGS` for its address.
pub const FUNCTION_CODE_MAY_PANIC: usize = 1;

/// The compiler proved this body is a bounded, safepoint-free leaf. It cannot
/// observe cancellation or replace the executing helper marker. This flag is
/// independent of the panic tag and is never set together with it. Unknown
/// targets omit it and retain the full return protocol. Code is 64-byte aligned.
pub const FUNCTION_CODE_LEAF: usize = 2;
/// All code-word metadata; every callback consumer must remove these bits.
pub const FUNCTION_CODE_FLAGS: usize = FUNCTION_CODE_MAY_PANIC | FUNCTION_CODE_LEAF;

/// Maximum number of payload words represented by the inline GC reference mask.
pub const GC_REF_MASK_BITS: usize = u64::BITS as usize;

/// Revision of the object layout rules below (storage word stride, header
/// word, field placement). Backend layout caches key on it together with the
/// target pointer width, so a rule change here can never reuse a byte layout
/// computed under the previous rules.
pub const OBJECT_LAYOUT_REVISION: u32 = 1;

/// Stride of a mixed i64/f64/reference storage slot. Narrow pointers do not
/// shrink scalar payloads or header fields. Pointer-only dispatch structures
/// use their own packed pointer layout instead. This policy alone does not
/// establish native 32-bit runtime support.
pub const fn storage_word_bytes(pointer_bytes: u32) -> u32 {
    if pointer_bytes < 8 { 8 } else { pointer_bytes }
}

/// String references point to the payload, after the shared GC header.
/// The payload contains an aligned i64 UTF-8 byte length followed by bytes and
/// one trailing NUL. Null String references have length zero. No codepoint
/// count or byte-index API is encoded by this layout.
pub mod string_layout {
    pub const LEN_OFFSET: i32 = 0;
    pub const DATA_OFFSET: usize = 8;
    pub const HEADER_BYTES: usize = DATA_OFFSET;
    pub const TERMINATOR_BYTES: usize = 1;
}

/// Array handles and buffer headers use fixed 64-bit words. Scalar elements
/// may occupy 1, 2, 4 or 8 bytes; pointer and pair slots always occupy 8 bytes.
/// Buffer word zero publishes the traced prefix: logical length for ordinary
/// arrays, initialized high-water mark for stable scalar-pair slot storage.
pub mod array_layout {
    pub const WORD_BYTES: i32 = 8;
    pub const H_LEN: usize = 0;
    pub const H_CAP: usize = 1;
    pub const H_IS_REF: usize = 2;
    /// Bit zero marks reference buffers; bit one records exposed pair storage.
    /// Upper bits encode narrow scalar widths. Legacy word storage stays 0/1/3.
    pub const PAIR_STORAGE_EXPOSED: i64 = 2;
    pub const H_BUF: usize = 3;
    pub const HANDLE_WORDS: i64 = 4;
    pub const HANDLE_MASK: u64 = 1 << H_BUF;
    pub const BUFFER_HEADER_WORDS: usize = 1;

    pub const fn storage_flags(width: u32, is_ref: bool) -> i64 {
        assert!(matches!(width, 1 | 2 | 4 | 8));
        assert!(!is_ref || width == 8);
        (if width == 8 { 0 } else { (width as i64) << 8 }) | is_ref as i64
    }

    pub const fn is_reference(flags: i64) -> bool {
        flags & 1 != 0
    }

    pub const fn element_width(flags: i64) -> usize {
        match flags >> 8 {
            1 => 1,
            2 => 2,
            4 => 4,
            _ => 8,
        }
    }

    /// Logical payload bytes; allocators separately round to GC alignment.
    pub const fn buffer_bytes(cap: i64, flags: i64) -> Option<i64> {
        if cap < 0 {
            return None;
        }
        match cap.checked_mul(element_width(flags) as i64) {
            Some(bytes) => bytes.checked_add(BUFFER_HEADER_WORDS as i64 * WORD_BYTES as i64),
            None => None,
        }
    }

    pub const fn handle_offset(word: usize) -> i32 {
        word as i32 * WORD_BYTES
    }
}

/// Shared collection formatting tags and array snapshot storage.
pub mod collection_element {
    pub const I64: i64 = 0;
    pub const F64: i64 = 1;
    pub const BOOL: i64 = 2;
    pub const STRING: i64 = 3;
    pub const OBJECT: i64 = 4;
    pub const I8: i64 = 5;
    pub const I16: i64 = 6;
    pub const I32: i64 = 7;
    pub const U8: i64 = 8;
    pub const U16: i64 = 9;
    pub const U32: i64 = 10;
    pub const U64: i64 = 11;
    pub const CHAR: i64 = 12;

    pub const fn storage_flags(kind: i64, is_ref: bool) -> i64 {
        let width = if is_ref {
            8
        } else {
            match kind {
                I8 | U8 => 1,
                I16 | U16 => 2,
                I32 | U32 | CHAR => 4,
                _ => 8,
            }
        };
        super::array_layout::storage_flags(width, is_ref)
    }
}

/// Atomic handles point directly to the GC payload (not its preceding header).
/// Both cells reserve one aligned word; bool accesses only its first byte.
/// All operations use sequentially consistent ordering.
pub mod atomic_layout {
    pub const VALUE_OFFSET: i32 = 0;
    pub const PAYLOAD_BYTES: i64 = 8;
    pub const ALIGNMENT: usize = 8;
    pub const I64_BYTES: usize = 8;
    pub const BOOL_BYTES: usize = 1;
}

pub mod workers;

pub mod runtime_symbols;
pub use runtime_symbols::{RUNTIME_SYMBOLS, RuntimeSymbol, runtime_symbol};

/// Target-independent representation class for one C-ABI parameter/return.
///
/// `Word` is a generic 64-bit Willow payload that may contain scalar bits or
/// an encoded reference (for example an array element or map key). `Ptr`
/// represents reference-only handles, object and frame addresses, function
/// pointers, and out-parameters, and follows the target's native pointer width.
/// Fixed-width counters, sizes, and task identifiers use `I64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AbiTy {
    Word,
    I64,
    I32,
    I16,
    I8,
    F64,
    Ptr,
}

/// Scheduler, GC, recoverable-panic and external-access effects of a runtime ABI row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RuntimeEffects(u16);

impl RuntimeEffects {
    pub const NONE: Self = Self(0);
    /// The call can reach the Willow GC allocator, so a collection can happen
    /// inside it and an unrooted GC value the caller holds across it does not
    /// survive. Obtaining native memory (`Box::into_raw`, `malloc`) is not
    /// this effect: there is no safepoint and nothing to root against.
    pub const MAY_ALLOCATE: Self = Self(1 << 0);
    pub const MAY_BLOCK: Self = Self(1 << 1);
    pub const MAY_SUSPEND: Self = Self(1 << 2);
    pub const MAY_PREEMPT: Self = Self(1 << 3);
    pub const NO_PREEMPT_REGION: Self = Self(1 << 4);
    pub const MAY_PANIC: Self = Self(1 << 5);
    /// Compiler-internal: the call panics only through checked integer
    /// arithmetic that this build mode wraps instead. Runtime ABI rows never
    /// carry it; it keeps checker verdicts independent of the build profile
    /// while [`RuntimeEffects::MAY_PANIC`] stays exact for code generation.
    /// It lies outside [`RuntimeEffects::ALL`] and runtime bit enumeration:
    /// `MAY_PANIC` already implies it, so fail-closed defaults stay sound.
    pub const MAY_CHECKED_PANIC: Self = Self(1 << 7);

    /// Access to external resources (console, files, network, or foreign I/O).
    pub const MAY_IO: Self = Self(1 << 6);

    /// Compiler-only refinements of aggregate I/O; runtime rows keep MAY_IO.
    pub const IO_CONSOLE: Self = Self(1 << 8);
    pub const IO_FS_READ: Self = Self(1 << 9);
    pub const IO_FS_WRITE: Self = Self(1 << 10);
    pub const IO_NET: Self = Self(1 << 11);
    pub const IO_PROCESS: Self = Self(1 << 12);
    pub const IO_OTHER: Self = Self(1 << 13);
    pub const IO_CATEGORIES: Self = Self(((1 << 6) - 1) << 8);

    /// Every effect at once. The fail-closed default for a fact the compiler
    /// cannot see: an unanalyzed callee is assumed to do everything.
    pub const ALL: Self = Self(((1 << 14) - 1) & !(1 << 7));

    /// Number of distinct effect bits, i.e. the exclusive upper bound of the
    /// bit indices [`RuntimeEffects::bits`] can set.
    pub const BIT_COUNT: u32 = 14;

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Effects present in both sets. Used to mask what a call edge transmits:
    /// an eager `async` call, for instance, passes allocation to its caller but
    /// not suspension.
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Effects in `self` that are not in `other`.
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn contains(self, effect: Self) -> bool {
        self.0 & effect.0 == effect.0
    }

    /// True when any effect in `effect` is present. Distinct from
    /// [`RuntimeEffects::contains`], which requires all of them.
    pub const fn intersects(self, effect: Self) -> bool {
        self.0 & effect.0 != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The raw bit set, so an effect-indexed side table can be keyed by bit.
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// The single effect at bit index `index`, or [`RuntimeEffects::NONE`] when
    /// the index is outside [`RuntimeEffects::BIT_COUNT`] or names checked panic.
    pub const fn from_bit(index: u32) -> Self {
        if index >= Self::BIT_COUNT || index == 7 {
            return Self::NONE;
        }
        Self(1 << index)
    }
}

/// Result returned by every scheduler poll entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum RuntimePollResult {
    Pending = 0,
    Ready = 1,
    Yield = 2,
    /// Quantum expiration preserves worker ownership of source locals. The
    /// runtime must resume on the same worker until a source-level Pending or
    /// Yield boundary (or terminal completion). Unlike an await, generated
    /// preemption does not imply that live locals satisfy Send.
    Preempted = 3,
    Panicked = 4,
    BlockedSyscall = 5,
    /// Internal continuation driver transition, never a scheduler park.
    Call = 6,
}

impl RuntimePollResult {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

/// Terminal code stored in the low bits of an async frame status word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i64)]
pub enum FrameTerminalStatus {
    Pending = 0,
    Completed = 1,
    Cancelled = 2,
    Panicked = 3,
}

pub mod frame_status {
    /// Compiler task whose language panic is observed by join.
    pub const JOIN_PANIC: i64 = 1 << 12;
    /// Frame belongs to an ordinary same-task call.
    pub const NESTED: i64 = 1 << 11;
    pub const TERMINAL_MASK: i64 = 0b111;
    pub const CANCEL_REQUESTED: i64 = 1 << 8;
    /// Runtime-only: a publication reached this task's handle, so its result
    /// may be read by other tasks.
    pub const RESULT_ESCAPED: i64 = 1 << 9;
    /// Runtime-only: the task finished before its handle escaped and handed
    /// its result over to the handle's holder unpublished.
    pub const RESULT_HANDED_OVER: i64 = 1 << 10;
}

/// Status returned by scheduler-aware lock acquisition and polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum LockAcquireStatus {
    Cancelled = -3,
    Lost = -2,
    Recursive = -1,
    Pending = 0,
    Acquired = 1,
}

impl LockAcquireStatus {
    pub const fn as_i32(self) -> i32 {
        self as i32
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum LockStatusPhase {
    Acquire = 0,
    Poll = 1,
}

/// Cross-ABI object-shape categories used to derive opaque layout ids.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u64)]
pub enum GcObjectKind {
    Class = 1,
    Enum = 2,
    InterfaceBox = 3,
    Range = 4,
    AsyncFrame = 5,
    ArrayHandle = 6,
    ArrayBuffer = 7,
    Map = 8,
    String = 9,
    Channel = 10,
    AtomicCell = 11,
    LockHandle = 12,
    /// A closure value: payload word 0 is the lifted function's code address
    /// and words 1..N are the captured environment.
    Closure = 13,
}

/// Destination category supplied to the structural write-barrier hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i64)]
pub enum GcStoreDestination {
    ObjectField = 1,
    ArrayElement = 2,
    MapValue = 3,
    EnumPayload = 4,
    InterfaceObject = 5,
    AsyncFrameSlot = 6,
    IndirectReference = 7,
    GlobalStatic = 8,
    ContainerInternal = 9,
    AsyncMutexCell = 10,
    AsyncRwLockCell = 11,
    /// The protected word of a `BlockingCell<T>`.
    BlockingCell = 12,
    /// The protected word of a `BlockingRwCell<T>`.
    BlockingRwCell = 13,
}

/// Flag OR-ed into a `GcStoreDestination` barrier argument when the stored
/// non-null value is known to be a GC payload start whose header may be read
/// (class instances, strings, GC-owner words). Lets the runtime barrier skip
/// the generational heap-locked path for old values while marking.
pub const GC_STORE_VALUE_HAS_HEADER: i64 = 1 << 32;

/// The non-null owner is a GC payload start, so its generation/remembered
/// header bytes can be checked without a heap-index lookup. Never set this
/// for an interior reference slot or a global/static address.
pub const GC_STORE_OWNER_HAS_HEADER: i64 = 1 << 33;

/// Derive the opaque layout fingerprint used by generated and native objects.
pub const fn gc_layout_id(
    kind: GcObjectKind,
    payload_size: i64,
    runtime_type_id: i64,
    gc_ref_mask: u64,
) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let words = [
        kind as u64,
        payload_size as u64,
        runtime_type_id as u64,
        gc_ref_mask,
    ];
    let mut index = 0;
    while index < words.len() {
        hash ^= words[index];
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += 1;
    }
    if hash == 0 { 1 } else { hash }
}

/// Address-independent digest of every trace bitmap word. Cache alongside the
/// interned descriptor so equivalent allocation sites do not recompute it.
pub fn gc_bitmap_fingerprint(bitmap: &[u64]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for &word in bitmap {
        hash ^= word;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    if hash == 0 { 1 } else { hash }
}

/// Combine shape metadata with a cached bitmap digest in constant time.
pub fn gc_bitmap_layout_id(payload_size: i64, runtime_type_id: i64, bitmap_digest: u64) -> u64 {
    gc_layout_id(
        GcObjectKind::Class,
        payload_size,
        runtime_type_id,
        bitmap_digest,
    )
}

/// Immutable allocation shape shared by objects. All words have a fixed ABI.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GcLayoutDescriptor {
    pub type_id: u64,
    pub layout_id: u64,
    pub gc_ref_mask: u64,
    pub size: u64,
}

/// Part encoding of `willow_string_concat_n`: each part is a `[kind, value]`
/// pair of 64-bit words.
pub mod string_concat {
    /// `value` is a WillowString payload pointer; null is the empty string.
    pub const PART_STRING: u64 = 0;
    /// `value` is an `i64` written in decimal, as by `i64.to_string()`.
    pub const PART_I64: u64 = 1;
}

/// GC header ABI. Offsets are fixed-width and independent of Rust field lookup.
pub mod gc_header {
    pub const MARKED_OFFSET: u32 = 0;
    pub const ALLOCATED_OFFSET: u32 = 1;
    pub const GENERATION_OFFSET: u32 = 2;
    pub const AGE_OFFSET: u32 = 3;
    pub const OWNED_OFFSET: u32 = 4;
    /// Nonzero while the object is in the runtime remembered set.
    pub const REMEMBERED_OFFSET: u32 = 5;
    /// Nonzero once the object is reachable from shared state (another task,
    /// a channel, a lock, a global, a runtime root or a native boundary).
    /// Set by the runtime publication routine with an atomic byte store and
    /// never cleared (a minor collection copies it with the object).
    /// Generated stores read it
    /// to publish a private value stored into a shared owner through
    /// `willow_gc_publish_stored_value`. Generated code tests only nonzero; the
    /// runtime distinguishes values that were young when published.
    pub const SHARED_OFFSET: u32 = 6;
    /// Read-only compiler data. Every descendant is also static, so collectors
    /// must neither trace nor write this object. Its generation is OLD.
    pub const SHARED_STATIC: u8 = 3;
    pub const DESCRIPTOR_OFFSET: u32 = 8;

    /// Values of the byte at [`GENERATION_OFFSET`].
    pub const GENERATION_YOUNG: u8 = 0;
    pub const GENERATION_OLD: u8 = 1;

    pub const fn size(pointer_bytes: u32) -> u32 {
        DESCRIPTOR_OFFSET + pointer_bytes
    }
}

/// Runtime data symbol read by inline write-barrier fast paths: one byte,
/// 0 while no SATB marking epoch is active (otherwise 1 = concurrent mark,
/// 2 = stopped remark). Generated code reads it with acquire ordering.
pub const GC_MARK_PHASE_SYMBOL: &str = "willow_gc_mark_phase";

/// Acquire-loaded epoch invalidating remembered-card proofs on collection,
/// whole-owner conversion and reclamation. Zero is never an admitted proof.
pub const GC_CARD_EPOCH_SYMBOL: &str = "willow_gc_card_epoch";
pub const GC_ARRAY_CARD_BYTES: usize = 512;

/// Pointer-only interface boxes and dispatch tables. Scalar class identifiers
/// keep their fixed i64 representation even when table entries are narrower.
/// Interface tables contain native, same-task init and spawn entries for each
/// composed method (at least one four-word callable), followed by direct-super
/// table pointers in declaration order. Supertables
/// are shared static symbols; widening follows these pointers. The interface
/// box and its GC mask remain two words with only the object traced.
pub mod dispatch_layout {
    pub const OBJECT_OFFSET: u32 = 0;
    pub const CLASS_ID_BYTES: u32 = 8;
    pub const INTERFACE_GC_REF_MASK: u64 = 0b01;

    pub const fn vtable_offset(pointer_bytes: u32) -> u32 {
        pointer_bytes
    }

    pub const fn interface_bytes(pointer_bytes: u32) -> u32 {
        2 * pointer_bytes
    }

    pub const fn table_slot_offset(slot: u32, pointer_bytes: u32) -> u32 {
        slot * pointer_bytes
    }

    /// Every callable exposes native, same-task initialization and task publication entries.
    pub const NATIVE_ENTRY: u32 = 0;
    pub const INIT_ENTRY: u32 = 1;
    pub const SPAWN_ENTRY: u32 = 2;
    /// 0: resumable, 1: native, >=2: consult this virtual class slot (value - 2).
    pub const CAPABILITY_WORD: u32 = 3;
    pub const RESUMABLE: u64 = 0;
    pub const NATIVE: u64 = 1;
    pub const VIRTUAL_SLOT_BASE: u64 = 2;
    pub const CALLABLE_WORDS: u32 = 4;
    pub const CLASS_SLOT_WORDS: u32 = CALLABLE_WORDS;

    pub const fn method_entry_offset(slot: u32, entry: u32, pointer_bytes: u32) -> u32 {
        table_slot_offset(CALLABLE_WORDS * slot + entry, pointer_bytes)
    }

    pub const fn class_slot_offset(slot: u32, pointer_bytes: u32) -> u32 {
        CLASS_ID_BYTES + method_entry_offset(slot, NATIVE_ENTRY, pointer_bytes)
    }

    pub const fn class_direct_slot_offset(slot: u32, pointer_bytes: u32) -> u32 {
        class_slot_offset(slot, pointer_bytes) + pointer_bytes
    }
}

/// Generated-code-facing thread-local allocation-buffer state ABI.
pub mod tlab {
    pub const fn limit_offset(pointer_bytes: u32) -> u32 {
        pointer_bytes
    }
    /// ABI-compatible start-map slot; allocation no longer writes start bits.
    /// The owner release-publishes its cursor after initializing headers. The
    /// runtime acquire-reads it to derive starts and counts in batches, scanning
    /// each immutable header at most once. x86 uses a plain release store;
    /// AArch64 uses STLR, without a fence or locked read-modify-write.
    pub const fn start_bits_offset(pointer_bytes: u32) -> u32 {
        2 * pointer_bytes
    }
    pub const fn state_size(pointer_bytes: u32) -> u32 {
        (start_bits_offset(pointer_bytes) + pointer_bytes + 7) & !7
    }
    pub const CURSOR_OFFSET: u32 = 0;
    pub const LIMIT_OFFSET: u32 = limit_offset(8);
    pub const STATE_SIZE: u32 = state_size(8);
    pub const MAX_OBJECT_SIZE: u32 = 4 * 1024;
    pub const CHUNK_SIZE: u32 = 256 * 1024;
    pub const MARK_GRANULE_BYTES: u32 = 8;
}

/// Fixed async-frame header ABI.
pub mod async_frame {
    pub const HEADER_WORDS: u32 = 3;
    pub const STATE_WORD: u32 = 0;
    pub const SLOT_COUNT_WORD: u32 = 1;
    pub const STATUS_WORD: u32 = 2;

    pub const fn header_bytes(pointer_bytes: u32) -> u32 {
        header_word_offset(HEADER_WORDS, pointer_bytes)
    }

    pub const fn header_word_offset(word: u32, pointer_bytes: u32) -> u32 {
        word * super::storage_word_bytes(pointer_bytes)
    }

    pub const fn data_slot_offset(slot: u32, pointer_bytes: u32) -> u32 {
        header_bytes(pointer_bytes) + slot * super::storage_word_bytes(pointer_bytes)
    }
}

/// Representation of one logical slot in a runtime-owned aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SlotKind {
    /// Scalar, tag, task id, or other non-reference Willow word.
    Word,
    /// Inline tag and scalar payload, occupying two non-reference words.
    ScalarPair,
    /// Inline object reference and native vtable address; only the object is traced.
    InterfacePair,
    /// GC-managed Willow reference. It contributes a bit to the GC mask.
    GcRef,
    /// Native address or function pointer. It is never traced as a Willow ref.
    NativePtr,
}

impl SlotKind {
    #[inline]
    pub const fn word_count(self) -> u32 {
        match self {
            Self::ScalarPair | Self::InterfacePair => 2,
            Self::Word | Self::GcRef | Self::NativePtr => 1,
        }
    }

    pub const fn traces_first_word(self) -> bool {
        matches!(self, Self::GcRef | Self::InterfacePair)
    }
}

/// A target-independent payload descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WordLayout<'a> {
    pub slots: &'a [SlotKind],
}

impl<'a> WordLayout<'a> {
    pub const fn new(slots: &'a [SlotKind]) -> Self {
        Self { slots }
    }

    #[inline]
    pub const fn word_count(self) -> u32 {
        self.word_offset(self.slots.len())
    }

    /// Physical word offset of a logical slot; the end index yields total size.
    /// This prefix scan is linear in `logical_index`.
    #[inline]
    pub const fn word_offset(self, logical_index: usize) -> u32 {
        assert!(logical_index <= self.slots.len(), "invalid logical slot");
        let mut index = 0;
        let mut words = 0;
        while index < logical_index {
            words += self.slots[index].word_count();
            index += 1;
        }
        words
    }

    pub const fn byte_size(self, pointer_bytes: u32) -> u32 {
        self.word_count() * storage_word_bytes(pointer_bytes)
    }

    pub const fn gc_ref_mask(self, first_payload_word: u32) -> u64 {
        let mut mask = 0u64;
        let mut index = 0usize;
        let mut word = first_payload_word as usize;
        while index < self.slots.len() {
            if self.slots[index].traces_first_word() {
                assert!(word < GC_REF_MASK_BITS, "layout exceeds inline GC mask");
                mask |= 1u64 << word;
            }
            word += self.slots[index].word_count() as usize;
            index += 1;
        }
        mask
    }
}

/// Physical layout of one instantiated enum variant.
///
/// Boxed Willow enums store a tag word followed by the variant payload. The
/// descriptor is instantiated from the semantic payload types, so
/// `Result<i64, E>` and `Result<String, E>` do not share an incorrect mask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumVariantLayout<'a> {
    pub tag: u32,
    pub payload: WordLayout<'a>,
}

impl<'a> EnumVariantLayout<'a> {
    pub const TAG_WORDS: u32 = 1;

    pub const fn new(tag: u32, payload: &'a [SlotKind]) -> Self {
        Self {
            tag,
            payload: WordLayout::new(payload),
        }
    }

    pub const fn payload_word_offset(self) -> u32 {
        Self::TAG_WORDS
    }

    pub const fn payload_byte_offset(self, pointer_bytes: u32) -> u32 {
        self.payload_word_offset() * storage_word_bytes(pointer_bytes)
    }

    pub const fn payload_bytes(self, pointer_bytes: u32) -> u32 {
        self.payload_byte_offset(pointer_bytes) + self.payload.byte_size(pointer_bytes)
    }

    pub const fn gc_ref_mask(self) -> u64 {
        self.payload.gc_ref_mask(Self::TAG_WORDS)
    }
}

/// Layout of a runtime-created async frame's data slots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeFrameLayout<'a> {
    pub slots: WordLayout<'a>,
}

impl<'a> NativeFrameLayout<'a> {
    pub const fn new(slots: &'a [SlotKind]) -> Self {
        Self {
            slots: WordLayout::new(slots),
        }
    }

    #[inline]
    pub const fn slot_count(self) -> u32 {
        self.slots.word_count()
    }

    pub const fn payload_bytes(self, pointer_bytes: u32) -> u32 {
        async_frame::header_bytes(pointer_bytes) + self.slots.byte_size(pointer_bytes)
    }

    pub const fn gc_ref_mask(self) -> u64 {
        self.slots.gc_ref_mask(async_frame::HEADER_WORDS)
    }

    /// GC mask in the data-slot numbering accepted by
    /// `willow_async_frame_alloc` (slot 0 is bit 0).
    pub const fn data_gc_ref_mask(self) -> u64 {
        self.slots.gc_ref_mask(0)
    }

    #[inline]
    pub const fn slot_offset(self, slot: u32, pointer_bytes: u32) -> u32 {
        assert!(slot < self.slot_count(), "native frame slot out of bounds");
        async_frame::data_slot_offset(slot, pointer_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_layout_preserves_scalar_ids_and_scales_pointer_slots() {
        // Box size, vtable offset and nine callable slots (native, same-task
        // init and spawn entries) on the 32- and 64-bit models.
        for pointer_bytes in [4, 8] {
            assert_eq!(
                dispatch_layout::interface_bytes(pointer_bytes),
                2 * pointer_bytes
            );
            assert_eq!(dispatch_layout::vtable_offset(pointer_bytes), pointer_bytes);
            for slot in 0..9 {
                assert_eq!(
                    dispatch_layout::table_slot_offset(slot, pointer_bytes),
                    slot * pointer_bytes
                );
                assert_eq!(
                    dispatch_layout::class_slot_offset(slot, pointer_bytes),
                    8 + 4 * slot * pointer_bytes
                );
                assert_eq!(
                    dispatch_layout::class_direct_slot_offset(slot, pointer_bytes),
                    8 + (4 * slot + 1) * pointer_bytes
                );
                for (entry, word) in [
                    (dispatch_layout::NATIVE_ENTRY, 0),
                    (dispatch_layout::INIT_ENTRY, 1),
                    (dispatch_layout::SPAWN_ENTRY, 2),
                    (dispatch_layout::CAPABILITY_WORD, 3),
                ] {
                    assert_eq!(
                        dispatch_layout::method_entry_offset(slot, entry, pointer_bytes),
                        (4 * slot + word) * pointer_bytes
                    );
                    assert_eq!(
                        dispatch_layout::CLASS_ID_BYTES
                            + dispatch_layout::method_entry_offset(slot, entry, pointer_bytes),
                        dispatch_layout::class_slot_offset(slot, pointer_bytes)
                            + word * pointer_bytes
                    );
                }
                assert_eq!(
                    dispatch_layout::method_entry_offset(
                        slot,
                        dispatch_layout::CAPABILITY_WORD,
                        pointer_bytes
                    ) + pointer_bytes,
                    dispatch_layout::method_entry_offset(
                        slot + 1,
                        dispatch_layout::NATIVE_ENTRY,
                        pointer_bytes
                    )
                );
            }
        }
        assert_eq!(dispatch_layout::CLASS_ID_BYTES, 8);
        assert_eq!(dispatch_layout::CALLABLE_WORDS, 4);
        assert_eq!(dispatch_layout::CLASS_SLOT_WORDS, 4);
        assert_eq!(dispatch_layout::OBJECT_OFFSET, 0);
        assert_eq!(dispatch_layout::INTERFACE_GC_REF_MASK, 1);
    }

    #[test]
    fn scalar_pair_slots_shift_later_references_and_sizes() {
        const LAYOUT: WordLayout<'_> = WordLayout::new(&[
            SlotKind::GcRef,
            SlotKind::ScalarPair,
            SlotKind::GcRef,
            SlotKind::ScalarPair,
        ]);
        assert_eq!(SlotKind::ScalarPair.word_count(), 2);
        assert_eq!(LAYOUT.word_count(), 6);
        for (index, offset) in [0, 1, 3, 4, 6].into_iter().enumerate() {
            assert_eq!(LAYOUT.word_offset(index), offset);
        }
        assert_eq!(LAYOUT.gc_ref_mask(0), 0b1001);
        assert_eq!(LAYOUT.gc_ref_mask(1), 0b10010);
        for pointer_bytes in [4, 8] {
            assert_eq!(LAYOUT.byte_size(pointer_bytes), 48);
            assert_eq!(
                EnumVariantLayout::new(0, LAYOUT.slots).payload_bytes(pointer_bytes),
                56
            );
        }
    }

    #[test]
    fn scalar_pair_masks_use_physical_boundary_bits() {
        let before = WordLayout::new(&[SlotKind::ScalarPair, SlotKind::GcRef]);
        assert_eq!(before.gc_ref_mask(60), 1u64 << 62);
        assert_eq!(before.gc_ref_mask(61), 1u64 << 63);
        let after = WordLayout::new(&[SlotKind::GcRef, SlotKind::ScalarPair]);
        assert_eq!(after.gc_ref_mask(63), 1u64 << 63);
    }

    #[test]
    #[should_panic(expected = "layout exceeds inline GC mask")]
    fn scalar_pair_masks_reject_reference_past_bit_63() {
        WordLayout::new(&[SlotKind::ScalarPair, SlotKind::GcRef]).gc_ref_mask(62);
    }

    #[test]
    fn interface_pair_slots_trace_only_objects_and_preserve_mixed_offsets() {
        const SLOTS: &[SlotKind] = &[
            SlotKind::Word,
            SlotKind::InterfacePair,
            SlotKind::ScalarPair,
            SlotKind::GcRef,
            SlotKind::InterfacePair,
            SlotKind::NativePtr,
        ];
        let layout = WordLayout::new(SLOTS);
        for (index, offset) in [0, 1, 3, 5, 6, 8, 9].into_iter().enumerate() {
            assert_eq!(layout.word_offset(index), offset);
        }
        assert_eq!(layout.word_count(), 9);
        assert_eq!(layout.gc_ref_mask(0), (1 << 1) | (1 << 5) | (1 << 6));
        assert_eq!(SlotKind::InterfacePair.word_count(), 2);
        assert!(SlotKind::InterfacePair.traces_first_word());
        assert!(SlotKind::GcRef.traces_first_word());
        for scalar in [SlotKind::Word, SlotKind::ScalarPair, SlotKind::NativePtr] {
            assert!(!scalar.traces_first_word());
        }
        for pointer_bytes in [4, 8] {
            assert_eq!(layout.byte_size(pointer_bytes), 72);
            let variant = EnumVariantLayout::new(7, SLOTS);
            assert_eq!(variant.payload_bytes(pointer_bytes), 80);
            assert_eq!(variant.gc_ref_mask(), layout.gc_ref_mask(0) << 1);
            let frame = NativeFrameLayout::new(SLOTS);
            assert_eq!(frame.slot_count(), 9);
            assert_eq!(frame.data_gc_ref_mask(), layout.gc_ref_mask(0));
            assert_eq!(
                frame.gc_ref_mask(),
                layout.gc_ref_mask(async_frame::HEADER_WORDS)
            );
            assert_eq!(
                frame.payload_bytes(pointer_bytes),
                async_frame::header_bytes(pointer_bytes) + 72
            );
        }
    }

    #[test]
    fn interface_pair_masks_allow_untraced_vtable_beyond_bit_63() {
        let pair = WordLayout::new(&[SlotKind::InterfacePair]);
        assert_eq!(pair.gc_ref_mask(62), 1u64 << 62);
        assert_eq!(pair.gc_ref_mask(63), 1u64 << 63);
        let mixed = WordLayout::new(&[SlotKind::ScalarPair, SlotKind::InterfacePair]);
        assert_eq!(mixed.gc_ref_mask(61), 1u64 << 63);
    }

    #[test]
    #[should_panic(expected = "layout exceeds inline GC mask")]
    fn interface_pair_masks_reject_object_past_bit_63() {
        WordLayout::new(&[SlotKind::InterfacePair]).gc_ref_mask(64);
    }

    #[test]
    #[should_panic(expected = "layout exceeds inline GC mask")]
    fn interface_pair_masks_reject_later_reference_past_bit_63() {
        WordLayout::new(&[SlotKind::InterfacePair, SlotKind::GcRef]).gc_ref_mask(62);
    }

    #[test]
    fn enum_layout_is_instantiated_from_payload_reference_shape() {
        const SCALAR: EnumVariantLayout<'_> = EnumVariantLayout::new(0, &[SlotKind::Word]);
        const STRING: EnumVariantLayout<'_> = EnumVariantLayout::new(0, &[SlotKind::GcRef]);
        assert_eq!(SCALAR.payload_bytes(8), 16);
        assert_eq!(STRING.payload_bytes(8), 16);
        assert_eq!(SCALAR.gc_ref_mask(), 0);
        assert_eq!(STRING.gc_ref_mask(), 0b10);
    }

    #[test]
    fn native_frame_layout_includes_header_and_shifts_reference_mask() {
        const LAYOUT: NativeFrameLayout<'_> =
            NativeFrameLayout::new(&[SlotKind::Word, SlotKind::NativePtr, SlotKind::GcRef]);
        assert_eq!(LAYOUT.slot_count(), 3);
        assert_eq!(LAYOUT.payload_bytes(8), 48);
        assert_eq!(LAYOUT.slot_offset(2, 8), 40);
        assert_eq!(LAYOUT.gc_ref_mask(), 1 << 5);
    }

    #[test]
    fn narrow_pointers_do_not_shrink_mixed_frame_slots() {
        const LAYOUT: NativeFrameLayout<'_> =
            NativeFrameLayout::new(&[SlotKind::Word, SlotKind::GcRef]);
        assert_eq!(LAYOUT.payload_bytes(4), 40);
        assert_eq!(LAYOUT.payload_bytes(8), 40);
        assert_eq!(LAYOUT.gc_ref_mask(), 1 << 4);
    }

    #[test]
    fn mixed_scalar_and_pointer_fields_never_overlap_at_either_width() {
        const SLOTS: &[SlotKind] = &[SlotKind::Word, SlotKind::GcRef, SlotKind::NativePtr];
        let frame = NativeFrameLayout::new(SLOTS);
        let variant = EnumVariantLayout::new(1, SLOTS);
        for pointer_bytes in [4, 8] {
            let mut bytes = vec![0u8; frame.payload_bytes(pointer_bytes) as usize];
            let offsets = [
                async_frame::header_word_offset(async_frame::STATE_WORD, pointer_bytes),
                async_frame::header_word_offset(async_frame::SLOT_COUNT_WORD, pointer_bytes),
                async_frame::header_word_offset(async_frame::STATUS_WORD, pointer_bytes),
                frame.slot_offset(0, pointer_bytes),
                frame.slot_offset(1, pointer_bytes),
                frame.slot_offset(2, pointer_bytes),
            ];
            // Model full-width state/count/status and f64 bits, followed by
            // native-width references. Distinct byte markers reveal overlap.
            let widths = [8, 8, 8, 8, pointer_bytes, pointer_bytes];
            for (index, (&offset, &width)) in offsets.iter().zip(&widths).enumerate() {
                bytes[offset as usize..(offset + width) as usize].fill(index as u8 + 1);
            }
            for (index, (&offset, &width)) in offsets.iter().zip(&widths).enumerate() {
                assert!(
                    bytes[offset as usize..(offset + width) as usize]
                        .iter()
                        .all(|&byte| byte == index as u8 + 1)
                );
            }
            assert_eq!(variant.payload_byte_offset(pointer_bytes), 8);
            assert_eq!(variant.payload_bytes(pointer_bytes), 32);
            assert_eq!(WordLayout::new(SLOTS).byte_size(pointer_bytes), 24);
            assert_eq!(variant.gc_ref_mask(), 0b0100);
            assert_eq!(frame.gc_ref_mask(), 0b010000);
        }
    }

    #[test]
    fn shared_discriminants_are_stable() {
        assert_eq!(GcObjectKind::Class as u64, 1);
        assert_eq!(GcObjectKind::LockHandle as u64, 12);
        assert_eq!(GcObjectKind::Closure as u64, 13);
        assert_eq!(GcStoreDestination::ObjectField as i64, 1);
        assert_eq!(GcStoreDestination::AsyncRwLockCell as i64, 11);
        assert_eq!(GcStoreDestination::BlockingCell as i64, 12);
        assert_eq!(GcStoreDestination::BlockingRwCell as i64, 13);
        assert_eq!(RuntimePollResult::Pending as i32, 0);
        assert_eq!(RuntimePollResult::BlockedSyscall as i32, 5);
        assert_eq!(FrameTerminalStatus::Cancelled as i64, 2);
        assert_eq!(frame_status::CANCEL_REQUESTED, 1 << 8);
        assert_eq!(LockAcquireStatus::Cancelled as i32, -3);
        assert_eq!(LockAcquireStatus::Acquired as i32, 1);
        assert_eq!(LockStatusPhase::Poll as i32, 1);
    }
}

#[cfg(test)]
mod bitmap_fingerprint_tests {
    use super::{gc_bitmap_fingerprint, gc_bitmap_layout_id};

    #[test]
    fn fingerprint_covers_size_type_and_every_bitmap_word() {
        for words in [1, 2, 8, 32, 128] {
            let bitmap = vec![0; words];
            let size = words as i64 * 64 * 8;
            let id = gc_bitmap_layout_id(size, 17, gc_bitmap_fingerprint(&bitmap));
            assert_ne!(id, 0);
            assert_ne!(
                id,
                gc_bitmap_layout_id(size + 8, 17, gc_bitmap_fingerprint(&bitmap))
            );
            assert_ne!(
                id,
                gc_bitmap_layout_id(size, 18, gc_bitmap_fingerprint(&bitmap))
            );
            for index in 0..words {
                let mut changed = bitmap.clone();
                changed[index] = 1;
                assert_ne!(
                    id,
                    gc_bitmap_layout_id(size, 17, gc_bitmap_fingerprint(&changed))
                );
            }
        }
    }
}

/// Generated execution context, addressed by Cranelift's pinned register
/// (r15 on x86-64, x21 on AArch64). Runtime entry bridges preserve the C ABI.
pub mod generated_context {
    pub const HELPER_OFFSET: i32 = 0;
    pub const TLAB_OFFSET: i32 = 8;
    /// Pointer to an AtomicUsize, valid for the current execution context.
    pub const PANIC_DEPTH_OFFSET: i32 = 16;
    /// Task-owned countdown pointer, null outside native task execution.
    pub const SYNC_COUNTER_OFFSET: i32 = 24;
    /// Process-lifetime atomic GC stop gate pointer.
    pub const GC_STOP_OFFSET: i32 = 32;
    /// Current registered mutator SATB buffer; null requires runtime admission.
    pub const BARRIER_BUFFER_OFFSET: i32 = 40;
    /// Last remembered array card, owned by this execution context. Only the
    /// runtime fills the proof; generated stores compare all three words.
    pub const CARD_OWNER_OFFSET: i32 = 48;
    pub const CARD_INDEX_OFFSET: i32 = 56;
    pub const CARD_EPOCH_OFFSET: i32 = 64;
    /// Set in the cached epoch when the cached buffer is shared: the entry
    /// then proves only that the card is recorded, not that the buffer is
    /// private. The private fast-path compare misses it, so a store still
    /// passes its publication filter; only after that filter may a store
    /// into the shared buffer compare `epoch | CARD_EPOCH_SHARED_TAG` and
    /// skip the barrier call. Card epochs stay far below this bit.
    pub const CARD_EPOCH_SHARED_TAG: u64 = 1 << 63;
    /// Pointer to the context-owned root-slot pointer array.
    pub const ROOT_BASE_OFFSET: i32 = 72;
    /// Initialized slot count, updated only by the running context owner.
    pub const ROOT_TOP_OFFSET: i32 = 80;
    /// Admitted capacity; zero forces cold ownership/capacity admission.
    pub const ROOT_LIMIT_OFFSET: i32 = 88;
    /// Pointer to the serving runtime's atomic SATB mark-phase byte. The
    /// process-default runtime points it at `GC_MARK_PHASE_SYMBOL`.
    pub const MARK_PHASE_OFFSET: i32 = 96;
    /// Pointer to the serving runtime's atomic remembered-card epoch, which
    /// validates the card proof at `CARD_EPOCH_OFFSET`. The process-default
    /// runtime points it at `GC_CARD_EPOCH_SYMBOL`.
    pub const CARD_EPOCH_CELL_OFFSET: i32 = 104;
    /// Size of the generated-code-visible prefix; runtime storage follows it.
    pub const SIZE: usize = 176;
    /// Allocation adapter arguments, overwritten with its result before return.
    pub const ALLOC_SCRATCH_OFFSET: i32 = 136;
    /// Scratch result written by the register-preserving poll adapter after
    /// returning from the runtime; read immediately by its generated caller.
    pub const SYNC_RESULT_OFFSET: i32 = 128;
    /// Pointer to the owning runtime's acquire-loaded cancellation epoch.
    /// Outside native tasks it points to a permanent epoch matching the cache.
    pub const CANCEL_EPOCH_SOURCE_OFFSET: i32 = 112;
    /// Last epoch observed with no sticky cancellation. A mismatch requires
    /// the runtime query, including cleanup/panic suppression. Sticky
    /// cancellation uses a permanent mismatching source/cache pair.
    pub const CANCEL_EPOCH_OFFSET: i32 = 120;
    pub const HELPER_DESCRIPTOR_SIZE: usize = 16;
    pub const HELPER_LENGTH_OFFSET: usize = 8;
}

/// Owner-only SATB enqueue prefix. Admission is through the existing runtime
/// barrier, which registers storage with the current marking epoch. Generated
/// code may append the overwritten and inserted reference (including nulls)
/// only in concurrent phase, with no possible new generational edge, room
/// for both words, and an acquire-loaded false epoch revocation flag. Write entries
/// before LENGTH; no safepoint may intervene.
/// The buffer is revoked on context refresh, safepoint, unregister and stopped
/// seal. Full/unadmitted buffers and generational edges use the original barrier.
/// Foreign consumers require stopped ownership, and retain bounded drain cursors.
pub mod barrier_buffer {
    pub const BASE_OFFSET: i32 = 0;
    pub const LENGTH_OFFSET: i32 = 8;
    pub const LIMIT_OFFSET: i32 = 16;
    /// Pointer to the current epoch's atomic private-publication revocation
    /// flag (set when closure begins, cleared once its first stopped seal
    /// reopens the drained buffers).
    pub const CLOSING_OFFSET: i32 = 24;
    pub const PAIR_ENTRIES: i64 = 2;
    pub const CONCURRENT_PHASE: i64 = 1;
}

pub mod handle_debug;

/// Compiler continuation prefix in async frame data slots. Result and task id
/// retain their existing offsets; slot two reserves the second result word.
pub mod continuation_frame {
    pub const NATIVE_CLEANUP: i64 = 1;
    pub const NATIVE_POLL: i64 = 2;
    /// A same-task heap activation owns a runtime root until its result is consumed.
    pub const NESTED_ROOT: i64 = 4;
    pub const RESULT_SLOT: usize = 0;
    pub const TASK_ID_SLOT: usize = 1;
    pub const POLL_SLOT: usize = 3;
    pub const CANCEL_SLOT: usize = 4;
    pub const FLAGS_SLOT: usize = 5;
    pub const CHILD_SLOT: usize = 6;
    /// Exact allocation base and runtime trace state; embedded addresses are never GC roots.
    pub const OWNER_SLOT: usize = 7;
    pub const TRACE_SLOT: usize = 8;
    /// This activation's immutable [own_bytes, bitmap_words, bits...] descriptor.
    pub const LAYOUT_SLOT: usize = 9;
    /// GC reference to a cold panic payload; null on the success path.
    pub const PANIC_SLOT: usize = 10;
    pub const PARAMETER_SLOT: usize = 11;
}

/// Immutable compiler-frame descriptor, separate from the async-frame header.
/// Words are `[own_bytes, bitmap_words, bits..., capacity_bytes, scc_id]`.
pub mod compiler_frame_descriptor {
    pub const OWN_BYTES_WORD: usize = 0;
    pub const BITMAP_WORDS_WORD: usize = 1;
    pub const HEADER_WORDS: usize = 2;
    /// Offsets relative to the end of the bitmap.
    pub const CAPACITY_WORD: usize = 0;
    pub const SCC_WORD: usize = 1;
    pub const TRAILER_WORDS: usize = 2;
}

/// Stack descriptors consumed by one stdout call. Each part is two 64-bit words:
/// a kind followed by integer/float bits or a managed String pointer. The runtime
/// copies/formats all parts before entering a blocking region.
pub mod output {
    /// Flags passed to willow_print_values. Zero selects unmodified stdout.
    pub const NEWLINE: u8 = 1;
    pub const STDERR: u8 = 2;

    pub const I64: u64 = 0;
    pub const U64: u64 = 1;
    pub const CHAR: u64 = 2;
    pub const BOOL: u64 = 3;
    pub const F64: u64 = 4;
    pub const STRING: u64 = 5;
}

/// Immutable descriptor nodes for standard container display.
pub mod display {
    pub const WORDS: usize = 5;
    pub const ARRAY: u64 = 100;
    pub const MAP: u64 = 101;
    pub const OPTION_NULLABLE: u64 = 102;
    pub const OPTION_BOXED: u64 = 103;
    pub const OPTION_PAIR: u64 = 104;
}
