#ifndef WILLOW_NATIVE_H
#define WILLOW_NATIVE_H
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
#define WILLOW_ALIGNOF(T) alignof(T)
#define WILLOW_ASSERT(C, M) static_assert(C, M)
#define WILLOW_NOEXCEPT noexcept
extern "C" {
#else
#define WILLOW_ALIGNOF(T) _Alignof(T)
#define WILLOW_ASSERT(C, M) _Static_assert(C, M)
#define WILLOW_NOEXCEPT
#endif
#define WILLOW_NATIVE_REVISION 1u
#define WILLOW_BRIDGE_REVISION 2u
#define WILLOW_BORROWED 0u
#define WILLOW_OWNED 1u
#define WILLOW_BYTES 0u
#define WILLOW_UTF8 1u
#define WILLOW_OK 0u
#define WILLOW_ERROR 1u
#define WILLOW_EXCEPTION 2u
typedef struct { uint64_t low, high; } WillowBridgeValue;
typedef struct { const uint8_t *ptr; size_t len; } WillowSliceU8;
typedef void (*WillowNativeRelease)(void *context);
typedef struct {
    const uint8_t *data;
    uint64_t len, capacity;
    void *context;
    WillowNativeRelease release;
    uint32_t ownership, encoding;
} WillowNativeBuffer;
typedef struct {
    uint32_t revision, little_endian, pointer_bits, buffer_size, buffer_align;
    uint32_t length_offset, release_offset, ownership_offset;
    uint32_t value_size, value_align, slice_size, slice_align;
} WillowNativeLayout;
/* Supported target families are little-endian 64-bit. No long/bool/enum ABI. */
WILLOW_ASSERT(sizeof(void *) == 8, "native_pointer_width");
WILLOW_ASSERT(sizeof(WillowBridgeValue) == 16, "native_value_layout");
WILLOW_ASSERT(sizeof(WillowNativeBuffer) == 48 && WILLOW_ALIGNOF(WillowNativeBuffer) == 8, "native_buffer_packing");
#define WILLOW_NATIVE_LAYOUT { WILLOW_NATIVE_REVISION, 1u, sizeof(void *) * 8u, sizeof(WillowNativeBuffer), WILLOW_ALIGNOF(WillowNativeBuffer), offsetof(WillowNativeBuffer, len), offsetof(WillowNativeBuffer, release), offsetof(WillowNativeBuffer, ownership), sizeof(WillowBridgeValue), WILLOW_ALIGNOF(WillowBridgeValue), sizeof(WillowSliceU8), WILLOW_ALIGNOF(WillowSliceU8) }
/* Retained callbacks use generation tokens, never Willow code pointers.
   Admission copies View bytes; token retain/release and shutdown are explicit. */
typedef struct WillowCallbackHandle WillowCallbackHandle;
typedef struct WillowCallbackScheduler WillowCallbackScheduler;
typedef struct WillowCallbackRequest WillowCallbackRequest;
typedef struct { uint32_t revision, argument, result, capability; uint64_t scheduler; } WillowCallbackDescriptor;
typedef struct { uint32_t schema; int64_t scalar; const uint8_t *data; size_t len; } WillowCallbackView;
typedef uint32_t (*WillowCallbackInvoke)(uint8_t *, WillowCallbackView, void **);
uint32_t willow_callback_value_new(WillowCallbackView, void **);
void willow_callback_value_release(void *);
uint32_t willow_callback_value_view(const void *, WillowCallbackView *);
uint32_t willow_callback_scheduler_new(size_t, WillowCallbackScheduler **);
uint32_t willow_callback_descriptor(const WillowCallbackScheduler *, uint32_t, uint32_t, uint32_t, WillowCallbackDescriptor *);
uint32_t willow_callback_register(const WillowCallbackScheduler *, WillowCallbackDescriptor, uint8_t *, WillowCallbackInvoke, WillowCallbackHandle **);
uint32_t willow_callback_clone(const WillowCallbackHandle *, WillowCallbackHandle **);
uint32_t willow_callback_close(const WillowCallbackHandle *);
void willow_callback_release(WillowCallbackHandle *);
uint32_t willow_callback_notify(const WillowCallbackHandle *, WillowCallbackView);
uint32_t willow_callback_request(const WillowCallbackHandle *, WillowCallbackView, WillowCallbackRequest **);
uint32_t willow_callback_poll(const WillowCallbackRequest *, void **);
uint32_t willow_callback_cancel(const WillowCallbackRequest *);
void willow_callback_request_release(WillowCallbackRequest *);
uint32_t willow_callback_shutdown(const WillowCallbackScheduler *);
void willow_callback_scheduler_release(WillowCallbackScheduler *);
#ifdef __cplusplus
}
#endif
#endif
