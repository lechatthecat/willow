#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>

// Count generated return checks without changing their behavior or timing them.
static _Atomic uint64_t checks;
extern int32_t __real_willow_unwind_reason(void);
extern void __real_willow_println_i64(int64_t value);
#if defined(REQUEST_CANCEL_AFTER_PRINT) || defined(REQUEST_CANCEL_AFTER_CONCAT)
extern uint64_t willow_sched_current_task(void);
extern void willow_sched_cancel(uint64_t task);
#endif

#ifdef COUNT_STRING_CONCAT
static _Atomic uint64_t concats;
extern uint8_t *__real_willow_string_concat_n(uint64_t *parts, int64_t count);

uint8_t *__wrap_willow_string_concat_n(uint64_t *parts, int64_t count) {
    atomic_fetch_add_explicit(&concats, 1, memory_order_relaxed);
    uint8_t *result = __real_willow_string_concat_n(parts, count);
#ifdef REQUEST_CANCEL_AFTER_CONCAT
    willow_sched_cancel(willow_sched_current_task());
#endif
    return result;
}
#endif

int32_t __wrap_willow_unwind_reason(void) {
    atomic_fetch_add_explicit(&checks, 1, memory_order_relaxed);
    return __real_willow_unwind_reason();
}

void __wrap_willow_println_i64(int64_t value) {
    fprintf(stderr, "RETURN_CHECKS %" PRIu64 "\n",
            atomic_exchange_explicit(&checks, 0, memory_order_relaxed));
#ifdef COUNT_STRING_CONCAT
    fprintf(stderr, "CONCAT_CALLS %" PRIu64 "\n",
            atomic_exchange_explicit(&concats, 0, memory_order_relaxed));
#endif
    __real_willow_println_i64(value);
#ifdef REQUEST_CANCEL_AFTER_PRINT
    // Deterministic cancellation after the generated callee's last poll.
    if (value == 777) {
        willow_sched_cancel(willow_sched_current_task());
    }
#endif
}
