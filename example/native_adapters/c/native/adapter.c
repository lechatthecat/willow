#include "willow_native.h"
#include <stdlib.h>
#include <string.h>
#if defined(_MSC_VER)
#include <intrin.h>
static volatile __int64 allocations = 0, releases = 0;
#define COUNT_INCREMENT(p) _InterlockedIncrement64(p)
#define COUNT_READ(p) _InterlockedCompareExchange64(p, 0, 0)
#else
#include <stdatomic.h>
static _Atomic int64_t allocations = 0, releases = 0;
#define COUNT_INCREMENT(p) atomic_fetch_add(p, 1)
#define COUNT_READ(p) atomic_load(p)
#endif
static void release_buffer(void *context) { free(context); COUNT_INCREMENT(&releases); }
void adapter_layout(WillowNativeLayout *out) { const WillowNativeLayout value = WILLOW_NATIVE_LAYOUT; *out = value; }
int64_t adapter_add(int64_t a, int64_t b) { return (int64_t)((uint64_t)a + (uint64_t)b); }
int64_t adapter_allocations(void) { return COUNT_READ(&allocations); }
int64_t adapter_releases(void) { return COUNT_READ(&releases); }
uint32_t adapter_echo(WillowSliceU8 input, uint32_t encoding, uint32_t mode, WillowNativeBuffer *out) {
    memset(out, 0, sizeof(*out));
    if ((input.len && !input.ptr) || input.len > 1048576) return WILLOW_ERROR;
    uint8_t *data = (uint8_t *)malloc(input.len ? input.len : 1);
    if (!data) return WILLOW_ERROR;
    if (input.len) memcpy(data, input.ptr, input.len);
    COUNT_INCREMENT(&allocations);
    out->data = data; out->len = input.len; out->capacity = input.len;
    out->context = data; out->release = release_buffer;
    out->ownership = WILLOW_OWNED; out->encoding = encoding;
    if (mode == 1) out->len = out->capacity + 1;
    if (mode == 2 && input.len) data[0] = 0xff;
    if (mode == 3) out->ownership = 99;
    if (mode == 4) return WILLOW_ERROR;
    if (mode == 5) out->data = NULL;
    if (mode == 6) out->capacity = UINT64_MAX;
    return WILLOW_OK;
}
