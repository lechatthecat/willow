use super::*;

#[test]
fn poisoned_wave_statistics_still_publish_during_unwind() {
    let _runtime = isolated_runtime();
    let (_, cycle) = root_handshake::begin().unwrap();
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = cycle.closure_waves.lock().unwrap();
            panic!("injected wave statistics poison");
        }))
        .is_err()
    );
    for count in [1, 8, 64] {
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _record = WaveRecorder {
                    cycle: &cycle,
                    counts: ClosureWaves {
                        waves: count,
                        ..ClosureWaves::default()
                    },
                };
                panic!("injected unwind through statistics publisher");
            }))
            .is_err()
        );
    }
    assert_eq!(
        cycle
            .closure_waves
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .waves,
        73
    );
    cancel_in(crate::runtime::current(), &cycle);
}
