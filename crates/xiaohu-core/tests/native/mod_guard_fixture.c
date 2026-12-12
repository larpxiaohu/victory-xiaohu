#include <windows.h>
#include "../../../../include/xiaohu_mod_api.h"

int32_t xiaohu_test_faulting_input(const XiaohuInput *event) {
    (void)event;
    /* Exercise exception dispatch without invalid memory access. */
    RaiseException(EXCEPTION_ACCESS_VIOLATION, 0, 0, NULL);
    return 1;
}

/* Same input registers and signature as the worker ABI tail, with a final
   indirect call eligible for a sibling jump in the release build. */
typedef int32_t (*WorkerClock)(uint32_t, float, uintptr_t);
int32_t xiaohu_test_tail_clock(WorkerClock clock, uintptr_t owner) {
    return clock(1, 0.0f, owner);
}
