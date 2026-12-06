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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex, RwLock};

    #[test]
    fn mutex_poison_recovery_preserves_value_and_flag() {
        let lock = Mutex::new(0);
        let _ = std::panic::catch_unwind(|| {
            let mut guard = lock.lock().unwrap();
            *guard = 7;
            panic!("inject poison");
        });
        assert!(lock.is_poisoned());
        *recover_lock(lock.lock()) += 1;
        assert_eq!(*recover_try_lock(lock.try_lock()).unwrap(), 8);
        assert!(lock.is_poisoned());
    }

    #[test]
    fn rwlock_poison_recovery_preserves_value_and_flag() {
        let lock = RwLock::new(0);
        let _ = std::panic::catch_unwind(|| {
            let mut guard = lock.write().unwrap();
            *guard = 7;
            panic!("inject poison");
        });
        assert!(lock.is_poisoned());
        assert_eq!(*recover_lock(lock.read()), 7);
        *recover_lock(lock.write()) += 1;
        assert_eq!(*recover_try_lock(lock.try_read()).unwrap(), 8);
        *recover_try_lock(lock.try_write()).unwrap() += 1;
        assert_eq!(*recover_lock(lock.read()), 9);
        assert!(lock.is_poisoned());
    }

    #[test]
    fn nonblocking_contention_and_clean_guards() {
        let mutex = Mutex::new(3);
        let guard = recover_lock(mutex.lock());
        assert!(recover_try_lock(mutex.try_lock()).is_none());
        drop(guard);
        assert_eq!(*recover_try_lock(mutex.try_lock()).unwrap(), 3);
        let rwlock = RwLock::new(4);
        let writer = recover_lock(rwlock.write());
        assert!(recover_try_lock(rwlock.try_read()).is_none());
        assert!(recover_try_lock(rwlock.try_write()).is_none());
        drop(writer);
        assert_eq!(*recover_try_lock(rwlock.try_read()).unwrap(), 4);
    }

    #[test]
    fn condition_variable_reacquisition_recovers_poison() {
        let lock = Mutex::new(false);
        let cv = Condvar::new();
        std::thread::scope(|scope| {
            let guard = lock.lock().unwrap();
            let worker = scope.spawn(|| {
                let mut guard = lock.lock().unwrap();
                *guard = true;
                cv.notify_one();
                panic!("inject poison before waiter reacquires");
            });
            let guard = recover_lock(cv.wait_while(guard, |done| !*done));
            assert!(*guard);
            assert!(lock.is_poisoned());
            assert!(worker.join().is_err());
        });
    }
}
