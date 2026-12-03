use std::sync::{Condvar, Mutex};

#[derive(Debug, Default)]
pub struct RuntimeStopTheWorld {
    paused: Mutex<bool>,
    changed: Condvar,
}

impl RuntimeStopTheWorld {
    pub fn request_pause(&self) {
        let mut paused = self
            .paused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *paused = true;
        self.changed.notify_all();
    }

    pub fn resume(&self) {
        let mut paused = self
            .paused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *paused = false;
        self.changed.notify_all();
    }

    pub fn is_paused(&self) -> bool {
        *self
            .paused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poisoned_pause_lock_does_not_cascade_to_later_threads() {
        let sync = RuntimeStopTheWorld::default();
        assert!(
            std::panic::catch_unwind(|| {
                let _guard = sync.paused.lock().unwrap();
                panic!("injected while holding pause lock");
            })
            .is_err()
        );
        assert!(sync.paused.is_poisoned());
        for _ in 0..4 {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        sync.request_pause();
                        assert!(sync.is_paused());
                        sync.resume();
                        assert!(!sync.is_paused());
                    })
                    .join()
                    .unwrap();
            });
        }
    }

    #[test]
    fn stop_the_world_pause_flag_round_trips() {
        let sync = RuntimeStopTheWorld::default();
        sync.request_pause();
        assert!(sync.is_paused());
        sync.resume();
        assert!(!sync.is_paused());
    }
}
