#include <windows.h>
#include "../../../include/xiaohu_mod_api_v3.h"

/* Resolve ownership once during registration. The v1 lifetime rule prohibits
   unloading a registered DLL. Handles therefore identify it across events. */
uintptr_t xiaohu_callback_module(uintptr_t address) {
    HMODULE module = NULL;
    if (!GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS |
                            GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
                            (LPCWSTR)address, &module))
        return 0;
    return (uintptr_t)module;
}

/* Keep the protected call entirely in native code. Do not swallow debugger
   traps, stack overflow, language runtime exceptions or fail-fast signals. */
static LONG filter_fault(DWORD code) {
    switch (code) {
    case EXCEPTION_ACCESS_VIOLATION:
    case EXCEPTION_IN_PAGE_ERROR:
    case EXCEPTION_ILLEGAL_INSTRUCTION:
    case EXCEPTION_INT_DIVIDE_BY_ZERO:
    case EXCEPTION_INT_OVERFLOW:
        return EXCEPTION_EXECUTE_HANDLER;
    default:
        return EXCEPTION_CONTINUE_SEARCH;
    }
}

#define GUARDED(call) \
    __try { call; return 0; } \
    __except (filter_fault(GetExceptionCode())) { return GetExceptionCode(); }

DWORD xiaohu_guard_present(XiaohuPresentCallback cb, const XiaohuPresent *event) {
    GUARDED(cb(event))
}
DWORD xiaohu_guard_audio(XiaohuAudioCallback cb, const XiaohuAudio *event) {
    GUARDED(cb(event))
}
DWORD xiaohu_guard_input(XiaohuInputCallback cb, const XiaohuInput *event, int32_t *consumed) {
    GUARDED(*consumed = cb(event))
}
DWORD xiaohu_guard_submitted(void (*cb)(uint64_t, void *), uint64_t frame, void *queue) {
    GUARDED(cb(frame, queue))
}

DWORD xiaohu_guard_present_v2(XiaohuPresentCallbackV2 cb, const XiaohuPresentV2 *event) {
    GUARDED(cb(event))
}
DWORD xiaohu_guard_view(XiaohuPreViewCallback cb, uint64_t frame, XiaohuViewPose *pose, int32_t *edited) {
    GUARDED(*edited = cb(frame, pose))
}
DWORD xiaohu_guard_update(XiaohuGameUpdateCallback cb, uint64_t id, uint32_t phase, uint64_t timestamp) {
    GUARDED(cb(id, phase, timestamp))
}
DWORD xiaohu_guard_retired(XiaohuRetiredCallback cb, uint64_t frame, int32_t success) {
    GUARDED(cb(frame, success))
}
