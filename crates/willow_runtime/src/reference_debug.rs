use crate::string::willow_string_as_str;
use std::cell::RefCell;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceCallContext {
    pub file: String,
    pub line: i32,
    pub col: i32,
    pub callee: String,
    pub param: String,
    pub param_type: String,
    pub mode: String,
    pub place_kind: String,
    pub place_name: String,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ReferenceCallState {
    // Boxed: a task stack exchanges this state at every resume and suspend,
    // so it stays two words wide instead of copying the whole context.
    current: Option<Box<ReferenceCallContext>>,
    parents: Vec<Option<Box<ReferenceCallContext>>>,
}

std::thread_local! {
    static REFERENCE_CALL_STATE: RefCell<ReferenceCallState> =
        const { RefCell::new(ReferenceCallState {
            current: None,
            parents: Vec::new(),
        }) };
}

pub(crate) fn snapshot_current() -> ReferenceCallState {
    REFERENCE_CALL_STATE.with(|state| state.borrow().clone())
}

pub(crate) fn replace_current(context: ReferenceCallState) -> ReferenceCallState {
    REFERENCE_CALL_STATE.with(|state| std::mem::replace(&mut *state.borrow_mut(), context))
}

/// # Safety
/// Each non-null string argument must be the current address of a live, word-aligned Willow
/// String, with its length and UTF-8 bytes initialized and stable while read.
unsafe fn ws(ptr: *const u8) -> String {
    // SAFETY: The string ABI permits null or a live UTF-8 payload throughout this borrow.
    unsafe { willow_string_as_str(ptr) }.to_string()
}

pub fn current_reference_call() -> Option<ReferenceCallContext> {
    REFERENCE_CALL_STATE.with(|state| state.borrow().current.as_deref().cloned())
}

pub fn clear_current_reference_call() {
    REFERENCE_CALL_STATE.with(|state| {
        let mut state = state.borrow_mut();
        state.current = state.parents.pop().unwrap_or(None);
    });
}

pub fn reference_call_context_text(ctx: &ReferenceCallContext) -> String {
    format!(
        "  reference call: {} parameter `{}` {} {} at {}:{}:{} using {} `{}`",
        ctx.callee,
        ctx.param,
        ctx.mode,
        ctx.param_type,
        ctx.file,
        ctx.line,
        ctx.col,
        ctx.place_kind,
        ctx.place_name
    )
}

pub fn print_current_reference_call_context() {
    if let Some(ctx) = current_reference_call() {
        eprintln!("{}", reference_call_context_text(&ctx));
    }
}

/// Save the caller's reference metadata before argument hooks replace it.
/// One scope covers the whole call, so multiple reference arguments still
/// select the last argument while a nested call can restore its parent.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_debug_reference_call_scope_push() {
    REFERENCE_CALL_STATE.with(|state| {
        let mut state = state.borrow_mut();
        let parent = state.current.clone();
        state.parents.push(parent);
    });
}

/// # Safety
/// Each non-null string argument must be the current address of a live, word-aligned Willow
/// String, with its length and UTF-8 bytes initialized and stable while read.
#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub unsafe extern "C" fn willow_debug_reference_call(
    file: *const u8,
    line: i32,
    col: i32,
    callee: *const u8,
    param: *const u8,
    param_type: *const u8,
    mode: *const u8,
    place_kind: *const u8,
    place_name: *const u8,
) {
    REFERENCE_CALL_STATE.with(|state| {
        // SAFETY: The caller lends each optional Willow String until ws has copied its text.
        let context = unsafe {
            ReferenceCallContext {
                file: ws(file),
                line,
                col,
                callee: ws(callee),
                param: ws(param),
                param_type: ws(param_type),
                mode: ws(mode),
                place_kind: ws(place_kind),
                place_name: ws(place_name),
            }
        };
        state.borrow_mut().current = Some(Box::new(context));
    });
}

#[unsafe(no_mangle)]
#[willow_runtime_macros::ffi_boundary]
pub extern "C" fn willow_debug_reference_call_clear() {
    clear_current_reference_call();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gc::{isolated_runtime, willow_gc_init};
    use crate::string::willow_string_from_str;

    fn ws_ptr(s: &str) -> *mut u8 {
        willow_string_from_str(s)
    }

    #[test]
    fn reference_debug_unit_01_records_and_clears_reference_context() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        // SAFETY: The fixture supplies Willow strings allocated in the isolated heap and kept
        // live through this call.
        unsafe {
            willow_debug_reference_call(
                ws_ptr("main.wi"),
                7,
                13,
                ws_ptr("increment"),
                ws_ptr("x"),
                ws_ptr("i64"),
                ws_ptr("&mut"),
                ws_ptr("local"),
                ws_ptr("n"),
            )
        };

        let ctx = current_reference_call().expect("reference context should be recorded");
        assert_eq!(ctx.callee, "increment");
        assert_eq!(ctx.mode, "&mut");
        assert_eq!(
            reference_call_context_text(&ctx),
            "  reference call: increment parameter `x` &mut i64 at main.wi:7:13 using local `n`"
        );

        willow_debug_reference_call_clear();
        assert!(current_reference_call().is_none());
    }

    #[test]
    fn reference_debug_unit_02_nested_scope_restores_parent_context() {
        let _guard = isolated_runtime();
        // SAFETY: The test controls its isolated runtime at this reset boundary; no other
        // mutator or subsequent access relies on the discarded heap.
        unsafe { willow_gc_init() };
        willow_debug_reference_call_scope_push();
        // SAFETY: The fixture supplies Willow strings allocated in the isolated heap and kept
        // live through this call.
        unsafe {
            willow_debug_reference_call(
                ws_ptr("main.wi"),
                3,
                9,
                ws_ptr("Outer::init"),
                ws_ptr("seed"),
                ws_ptr("i64"),
                ws_ptr("&mut"),
                ws_ptr("local"),
                ws_ptr("n"),
            )
        };
        willow_debug_reference_call_scope_push();
        // SAFETY: The fixture supplies Willow strings allocated in the isolated heap and kept
        // live through this call.
        unsafe {
            willow_debug_reference_call(
                ws_ptr("main.wi"),
                8,
                17,
                ws_ptr("Inner::init"),
                ws_ptr("seed"),
                ws_ptr("i64"),
                ws_ptr("&mut"),
                ws_ptr("local"),
                ws_ptr("seed"),
            )
        };

        willow_debug_reference_call_clear();
        assert_eq!(
            current_reference_call().map(|ctx| ctx.callee),
            Some("Outer::init".to_string())
        );
        willow_debug_reference_call_clear();
        assert!(current_reference_call().is_none());
    }
}
