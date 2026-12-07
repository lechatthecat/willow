#include "willow_native.h"
#include <assert.h>
#include <stdio.h>
extern void willow_sched_run(void);
extern void willow_gc_register_mutator(void);
extern void willow_gc_unregister_mutator(void);
static uint32_t echo(uint8_t *capture, WillowCallbackView input, void **out) {
    (void)capture;
    return willow_callback_value_new(input, out);
}
void __willow_static_init(void) {}
void willow_user_main(void) {
    willow_gc_register_mutator();
    WillowCallbackScheduler *scheduler = NULL;
    WillowCallbackHandle *token = NULL, *clone = NULL;
    WillowCallbackRequest *request = NULL;
    WillowCallbackDescriptor descriptor;
    WillowCallbackView input = {1, 42, NULL, 0}, output;
    void *result = NULL;
    assert(willow_callback_scheduler_new(4, &scheduler) == 0);
    assert(willow_callback_descriptor(scheduler, 1, 1, 1, &descriptor) == 0);
    assert(willow_callback_register(scheduler, descriptor, NULL, echo, &token) == 0);
    assert(willow_callback_clone(token, &clone) == 0);
    assert(willow_callback_request(clone, input, &request) == 0);
    assert(willow_callback_close(token) == 2);
    WillowCallbackRequest *rejected = NULL;
    assert(willow_callback_request(clone, input, &rejected) == 2);
    assert(rejected == NULL);
    willow_callback_release(token);
    willow_callback_release(clone);
    /* The queued job retains both trampoline and environment after close. */
    willow_sched_run();
    assert(willow_callback_poll(request, &result) == 0);
    assert(willow_callback_value_view(result, &output) == 0);
    assert(output.scalar == 42);
    willow_callback_value_release(result);
    willow_callback_request_release(request);
    assert(willow_callback_register(scheduler, descriptor, NULL, echo, &token) == 0);
    assert(willow_callback_request(token, input, &request) == 0);
    assert(willow_callback_cancel(request) == 5);
    willow_callback_request_release(request);
    assert(willow_callback_request(token, input, &request) == 0);
    /* Main is attached: shutdown requests drain, returning WouldBlock. */
    assert(willow_callback_shutdown(scheduler) == 9);
    willow_callback_scheduler_release(scheduler);
    willow_sched_run();
    assert(willow_callback_poll(request, &result) == 4);
    willow_callback_request_release(request);
    willow_callback_release(token);
    willow_gc_unregister_mutator();
    puts("C callbacks: retained, cancelled, shutdown");
}
