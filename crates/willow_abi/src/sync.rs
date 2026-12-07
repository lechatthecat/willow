//! Shared poison policy for the compiler, runtime and generated Rust bridges.

use std::sync::{LockResult, TryLockError, TryLockResult};

/// Recover the acquired guard after an unwind, without clearing the poison flag.
///
/// Poison is advisory: unwinding cleanup must still release resources and visit
/// GC roots. Recovery neither repairs an interrupted mutation nor makes a fatal
/// runtime invariant recoverable; the runtime FFI boundary still terminates on
/// unexpected Rust panics. Keeping the flag preserves diagnostic evidence.
/// Also use this for condition-variable reacquisition and poisoned try-locks.
#[inline]
pub fn recover_lock<T>(result: LockResult<T>) -> T {
    match result {
        Ok(value) => value,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Nonblocking acquisition with the same poison policy; `None` means contention.
#[inline]
pub fn recover_try_lock<T>(result: TryLockResult<T>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(TryLockError::Poisoned(poisoned)) => Some(recover_lock(Err(poisoned))),
        Err(TryLockError::WouldBlock) => None,
    }
}

// Tests live out of line: generated Rust bridges embed this file's text.
#[cfg(test)]
mod tests;
