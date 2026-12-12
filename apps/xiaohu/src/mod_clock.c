#include <intrin.h>
#include <stdint.h>
extern int32_t xiaohu_mod_clock_from(uint32_t, float, uintptr_t);
/* Capture the immediate ABI caller, including calls made on a DLL worker. */
__declspec(noinline) int32_t xiaohu_mod_clock(uint32_t mode, float value) {
    return xiaohu_mod_clock_from(mode, value, (uintptr_t)_ReturnAddress());
}
