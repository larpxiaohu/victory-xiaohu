#pragma once
#include "xiaohu_mod_api.h"

typedef struct XiaohuPresentV2 {
    uint32_t size;
    XiaohuPresent frame;
    uint32_t color_space; /* DXGI_COLOR_SPACE_TYPE, CUSTOM if unknown */
} XiaohuPresentV2;
typedef void (*XiaohuPresentCallbackV2)(const XiaohuPresentV2 *);
typedef int32_t (*XiaohuOnPresentV2)(XiaohuPresentCallbackV2);
