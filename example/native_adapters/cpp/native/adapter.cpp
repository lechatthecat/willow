#include "willow_native.h"
#include <mutex>
#include <stdexcept>
#include <atomic>
class Counter {
public:
    std::mutex mutex;
    int64_t value;
    explicit Counter(int64_t n): value(n) {}
};
static std::atomic<int64_t> allocations{0}, releases{0};
extern "C" void adapter_layout(WillowNativeLayout *out) noexcept { const WillowNativeLayout value = WILLOW_NATIVE_LAYOUT; *out = value; }
extern "C" uint32_t counter_new(int64_t value, void **out) noexcept {
    *out = nullptr;
    try { *out = new Counter(value); allocations++; return WILLOW_OK; }
    catch (...) { return WILLOW_EXCEPTION; }
}
extern "C" uint32_t counter_read(void *object, int64_t *out) noexcept {
    try { Counter &c = *static_cast<Counter *>(object); std::lock_guard<std::mutex> lock(c.mutex);
        if (c.value < 0) throw std::runtime_error("negative value");
        *out = c.value; return WILLOW_OK; }
    catch (...) { return WILLOW_EXCEPTION; }
}
extern "C" uint32_t counter_close(void *object) noexcept {
    try { delete static_cast<Counter *>(object); releases++; return WILLOW_OK; }
    catch (...) { return WILLOW_EXCEPTION; }
}
extern "C" int64_t counter_balance(void) noexcept { return allocations.load() - releases.load(); }
