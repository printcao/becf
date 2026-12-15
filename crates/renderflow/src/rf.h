// renderflow ABI —— 跨语言边界只允许 POD / 裸指针+长度。
//
// 硬规矩（docs/port/00 第 15 节）：
//  * 不传 std::string / std::vector / Rust String / Vec；
//  * 不返回堆内存所有权，生命周期由调用方（Rust 帧缓冲）持有；
//  * C++ 异常不跨边界：所有 extern "C" 入口内部 catch(...) 后返回错误码；
//  * 渲染后端只吃帧缓冲描述 + 三角形批次 + 只读纹理，不反向依赖 Rust。
//
// 顶点为裁剪空间 xyzw（与 becf-core Framebuffer::tri_clip_g 输入一致）。
// 颜色为 0x00RRGGBB；纹理为 RGBA8 行优先、长度 w*h*4。

#ifndef RENDERFLOW_RF_H
#define RENDERFLOW_RF_H

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    RF_OK = 0,
    RF_E_BAD_FRAME = 1,
    RF_E_OVERFLOW = 2,
    RF_E_INTERNAL = 3
};

/* 帧目标：像素/深度缓冲由 Rust 持有，C++ 只写不分配。 */
typedef struct RfFrame {
    int32_t width;
    int32_t height;
    uint32_t *pixels; /* 长度 width*height，0x00RRGGBB */
    float *depth;     /* 长度 width*height，1/w，越大越近 */
    float clip_x0; /* [x0,x1)，与 becf-core Rect 同语义（可为小数） */
    float clip_y0;
    float clip_x1;
    float clip_y1;
} RfFrame;

typedef struct RfStats {
    uint64_t tris;      /* 本帧提交三角形数 */
    uint64_t pixels;    /* 通过深度测试并写入的像素数 */
    uint64_t us;        /* end_frame 耗时（微秒） */
    int32_t threads;    /* 本帧工作线程数 */
    int32_t _pad;
} RfStats;

int32_t rf_cpp_version(void);
int32_t rf_cpp_begin(const RfFrame *frame);
int32_t rf_cpp_tri_flat(const float *a, const float *b, const float *c,
                        uint32_t color);
/* 顶点色渐变三角形（对应 Rust tri_clip_g 的 cola/colb/colc）。 */
int32_t rf_cpp_tri_flat3(const float *a, const float *b, const float *c,
                         uint32_t c0, uint32_t c1, uint32_t c2);
int32_t rf_cpp_tri_uv(const float *a, const float *b, const float *c,
                     float ua, float va, float ub, float vb, float uc, float vc,
                     const uint8_t *tex, int32_t tw, int32_t th,
                     int32_t filter /*0=nearest,1=linear*/,
                     int32_t wrap /*0=clamp,1=repeat*/,
                     uint32_t tint /*0=white, else 0x00RRGGBB*/);
int32_t rf_cpp_end(void);
int32_t rf_cpp_stats(RfStats *out);

#ifdef __cplusplus
}
#endif

#endif /* RENDERFLOW_RF_H */
