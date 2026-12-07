#import <Foundation/Foundation.h>
#import <LocalAuthentication/LocalAuthentication.h>
#include <stdint.h>
#include <stdio.h>

static void copy_la_error(NSError *error, char *buf, size_t cap) {
    if (buf == NULL || cap == 0) {
        return;
    }
    buf[0] = '\0';
    if (error == NULL) {
        return;
    }
    const char *desc = [[error localizedDescription] UTF8String];
    if (desc != NULL) {
        snprintf(buf, cap, "%s", desc);
    }
}

// Evaluates LAPolicyDeviceOwnerAuthentication (Touch ID, Apple Watch, or
// login password) synchronously with a bounded timeout.
//
// Return codes:
//   0  -> authenticated
//   1  -> cancelled by user or system
//   2  -> policy unavailable (headless / no interactive session)
//  -1  -> error (message copied into err_buf)
int32_t unixd_mcp_confirm_user_presence(
    const char *reason,
    uint64_t timeout_ms,
    char *err_buf,
    size_t err_cap
) {
    @autoreleasepool {
        if (reason == NULL) {
            return -1;
        }
        NSString *ns_reason = [NSString stringWithUTF8String:reason];
        if (ns_reason == NULL || [ns_reason length] == 0) {
            return -1;
        }
        LAContext *context = [[LAContext alloc] init];
        NSError *can_err = nil;
        LAPolicy policy = LAPolicyDeviceOwnerAuthentication;
        if (![context canEvaluatePolicy:policy error:&can_err]) {
            copy_la_error(can_err, err_buf, err_cap);
            return 2;
        }

        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        __block int32_t result = -1;
        __block NSError *eval_err = nil;

        [context evaluatePolicy:policy
                localizedReason:ns_reason
                          reply:^(BOOL success, NSError * _Nullable error) {
            if (success) {
                result = 0;
            } else if (error != nil &&
                       (error.code == LAErrorUserCancel ||
                        error.code == LAErrorSystemCancel ||
                        error.code == LAErrorAppCancel)) {
                result = 1;
                eval_err = error;
            } else {
                result = -1;
                eval_err = error;
            }
            dispatch_semaphore_signal(sem);
        }];

        const uint64_t max_ms = (uint64_t)INT64_MAX / (uint64_t)NSEC_PER_MSEC;
        dispatch_time_t deadline = (timeout_ms == 0 || timeout_ms >= max_ms)
            ? DISPATCH_TIME_FOREVER
            : dispatch_time(DISPATCH_TIME_NOW, (int64_t)(timeout_ms * NSEC_PER_MSEC));
        if (dispatch_semaphore_wait(sem, deadline) != 0) {
            [context invalidate];
            if (err_buf != NULL && err_cap > 0) {
                snprintf(err_buf, err_cap, "user presence confirmation timed out");
            }
            return 1;
        }

        if (result != 0 && eval_err != nil) {
            copy_la_error(eval_err, err_buf, err_cap);
        }
        return result;
    }
}
