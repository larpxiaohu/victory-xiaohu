#pragma once
#include "xiaohu_present_v2.h"
#ifdef __cplusplus
extern "C" {
#endif
/* v2 discovery keeps the v1 prefix. The two named exports also work for
   clients negotiating v1. Epoch is nonzero only during an attached offline
   title, unique per attachment. Recheck before publishing captured data. */
typedef void (*XiaohuRetiredCallback)(uint64_t frame, int32_t success);
uint64_t xiaohu_local_recording_epoch_v1(void);
int32_t xiaohu_on_present_v2(XiaohuPresentCallbackV2 callback);
enum XiaohuCallbackKind {
    XIAOHU_PRESENT=1, XIAOHU_INPUT=2, XIAOHU_AUDIO=3, XIAOHU_SUBMITTED=4,
    XIAOHU_PRESENT_V2=5, XIAOHU_RETIRED=6
};
typedef struct XiaohuModApiV2 {
    XiaohuModApi prefix;
    uint64_t (*local_epoch)(void);
    int32_t (*on_present_v2)(XiaohuPresentCallbackV2);
    /* After submission and GPU completion. Zero signals a failed wait.
       Callbacks may run on another thread. Match by title frame. */
    int32_t (*on_retired)(XiaohuRetiredCallback);
    /* Outside callbacks only. Removes all registrations of this function for
       kind and waits for running calls. Serialize with your own registration.
       All mod DLLs remain loaded for the process lifetime. */
    int32_t (*unregister_callback)(uint32_t kind, uintptr_t function_address);
} XiaohuModApiV2;
#ifdef __cplusplus
}
#endif
