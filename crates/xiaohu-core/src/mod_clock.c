#include <stdint.h>
#include <intrin.h>

extern int32_t xiaohu_clock_from(uint32_t mode, float value, uintptr_t caller);

/* Capture the calling instruction at the ABI boundary, before entering Rust. */
__declspec(noinline) int32_t xiaohu_clock(uint32_t mode, float value) {
    return xiaohu_clock_from(mode, value, (uintptr_t)_ReturnAddress());
}
