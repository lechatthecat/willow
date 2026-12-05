#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>

// Count generated return checks without changing their behavior or timing them.
static _Atomic uint64_t checks;
extern int32_t __real_willow_unwind_reason(void);
extern void __real_willow_println_i64(int64_t value);

int32_t __wrap_willow_unwind_reason(void) {
    atomic_fetch_add_explicit(&checks, 1, memory_order_relaxed);
    return __real_willow_unwind_reason();
}

void __wrap_willow_println_i64(int64_t value) {
    fprintf(stderr, "RETURN_CHECKS %" PRIu64 "\n",
            atomic_exchange_explicit(&checks, 0, memory_order_relaxed));
    __real_willow_println_i64(value);
}
