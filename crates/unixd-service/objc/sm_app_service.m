#import <Foundation/Foundation.h>
#import <ServiceManagement/ServiceManagement.h>
#include <stdint.h>
#include <stdio.h>

static void copy_error(NSError *error, char *buf, size_t cap) {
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

static int32_t map_status(NSInteger raw_status) {
    if (@available(macOS 13.0, *)) {
        switch ((SMAppServiceStatus)raw_status) {
            case SMAppServiceStatusNotRegistered:
                return 0;
            case SMAppServiceStatusEnabled:
                return 1;
            case SMAppServiceStatusRequiresApproval:
                return 2;
            case SMAppServiceStatusNotFound:
                return 3;
            default:
                return -1;
        }
    }
    return -1;
}

int32_t unixd_sm_register_agent(const char *plist_name, char *err_buf, size_t err_cap) {
    @autoreleasepool {
        if (plist_name == NULL) {
            return -2;
        }
        if (@available(macOS 13.0, *)) {
            NSString *name = [NSString stringWithUTF8String:plist_name];
            if (name == NULL) {
                return -2;
            }
            SMAppService *service = [SMAppService agentServiceWithPlistName:name];
            NSError *error = nil;
            BOOL ok = [service registerAndReturnError:&error];
            SMAppServiceStatus status = service.status;
            if (!ok) {
                if (status == SMAppServiceStatusRequiresApproval) {
                    return 2;
                }
                copy_error(error, err_buf, err_cap);
                return -2;
            }
            return map_status((NSInteger)status);
        }
        return -1;
    }
}

int32_t unixd_sm_unregister_agent(const char *plist_name, char *err_buf, size_t err_cap) {
    @autoreleasepool {
        if (plist_name == NULL) {
            return -2;
        }
        if (@available(macOS 13.0, *)) {
            NSString *name = [NSString stringWithUTF8String:plist_name];
            if (name == NULL) {
                return -2;
            }
            SMAppService *service = [SMAppService agentServiceWithPlistName:name];
            NSError *error = nil;
            BOOL ok = [service unregisterAndReturnError:&error];
            if (!ok) {
                copy_error(error, err_buf, err_cap);
                return -2;
            }
            return 0;
        }
        return -1;
    }
}

int32_t unixd_sm_agent_status(const char *plist_name) {
    @autoreleasepool {
        if (plist_name == NULL) {
            return -1;
        }
        if (@available(macOS 13.0, *)) {
            NSString *name = [NSString stringWithUTF8String:plist_name];
            if (name == NULL) {
                return -1;
            }
            SMAppService *service = [SMAppService agentServiceWithPlistName:name];
            return map_status((NSInteger)service.status);
        }
        return -1;
    }
}

int32_t unixd_sm_legacy_plist_status(const char *plist_path) {
    @autoreleasepool {
        if (plist_path == NULL) {
            return -1;
        }
        if (@available(macOS 13.0, *)) {
            NSString *path = [NSString stringWithUTF8String:plist_path];
            if (path == NULL) {
                return -1;
            }
            NSURL *url = [NSURL fileURLWithPath:path];
            return map_status((NSInteger)[SMAppService statusForLegacyURL:url]);
        }
        return -1;
    }
}
