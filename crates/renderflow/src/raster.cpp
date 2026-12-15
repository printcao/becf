// renderflow C++ 渲染核心。
//
// 职责：三角形光栅化热点（裁剪矩形约束、深度缓冲、顶点色/透视正确 UV、
// nearest/linear + clamp/repeat 采样、alpha 混合），4 像素 SSE2 覆盖判定，
// 以及按 tile 的多线程分块（每 tile 内按提交顺序处理，保证深度测试语义与
// Rust 基准一致）。
//
// 与 becf-core::framebuffer 的 tri_clip_g / tri_clip_uv 保持逐位一致的数学：
// 同样的 to_screen 公式、同样的 barycentric 表达式顺序、/fp:precise 禁止 FMA。
//
// 边界纪律：本文件内允许 STL（仅在内部使用），任何 extern "C" 入口都不接收
// 也不返回 STL 类型；异常在入口内 catch(...) 收敛为错误码。

#include "rf.h"

// 2026-12-15 Android arm64 移植：SSE2/immintrin 仅 x86/x64 可用；
// 非 x86（arm64）走 cover4 的标量等价实现（见下方 #else 分支）。
#if defined(__x86_64__) || defined(_M_X64)
#define BECF_HAVE_SSE2 1
#include <immintrin.h>
#else
#define BECF_HAVE_SSE2 0
#endif

#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include <atomic>
#include <chrono>
#include <thread>
#include <vector>

namespace {

constexpr float kEpsW = 1e-4f;
constexpr float kEpsBary = 1e-4f;
constexpr int kTile = 64;

struct Tri {
    float a[4];
    float b[4];
    float c[4];
    uint32_t color;      // flat: 顶点 0 颜色（兼容单色调用）
    uint32_t col[3];     // flat: 三个顶点色（0x00RRGGBB）
    float ua, va, ub, vb, uc, vc;
    const uint8_t *tex;  // RGBA8
    int32_t tw, th;
    int32_t filter;      // 0 nearest 1 linear
    int32_t wrap;        // 0 clamp 1 repeat
    uint32_t tint;
    bool uv;
};

struct Frame {
    int32_t w, h;
    uint32_t *px;
    float *depth;
    float cx0, cy0, cx1, cy1;
};

Frame g_frame;
std::vector<Tri> g_tris;
std::atomic<uint64_t> g_pixels{0};
RfStats g_stats;
int g_last_err = RF_OK;

inline float fake_nan() { return 0.0f; }

inline uint32_t blend(uint32_t under, uint32_t over, int a) {
    if (a <= 0) return under;
    if (a >= 255) return over;
    uint32_t ia = (uint32_t)(255 - a);
    uint32_t aa = (uint32_t)a;
    uint32_t r = ((((over >> 16) & 0xFF) * aa + ((under >> 16) & 0xFF) * ia) / 255);
    uint32_t g = ((((over >> 8) & 0xFF) * aa + ((under >> 8) & 0xFF) * ia) / 255);
    uint32_t b = (((over & 0xFF) * aa + (under & 0xFF) * ia) / 255);
    return (r << 16) | (g << 8) | b;
}

inline int wrap_coord(int x, int maxv, int wrap) {
    if (wrap == 1) {
        int m = maxv + 1;
        int r = x % m;
        if (r < 0) r += m;
        return r;
    }
    if (x < 0) return 0;
    if (x > maxv) return maxv;
    return x;
}

inline void texel(const uint8_t *tex, int32_t tw, int32_t th, int x, int y,
                  int wrap, uint8_t out[4]) {
    x = wrap_coord(x, (int)tw - 1, wrap);
    y = wrap_coord(y, (int)th - 1, wrap);
    const uint8_t *p = tex + ((size_t)y * (size_t)tw + (size_t)x) * 4u;
    out[0] = p[0];
    out[1] = p[1];
    out[2] = p[2];
    out[3] = p[3];
}

inline void sample(const Tri &t, float u, float v, uint8_t out[4]) {
    if (t.filter == 0) {
        int x = (int)floorf(u * (float)t.tw);
        int y = (int)floorf(v * (float)t.th);
        texel(t.tex, t.tw, t.th, x, y, t.wrap, out);
        return;
    }
    float fx = u * (float)t.tw - 0.5f;
    float fy = v * (float)t.th - 0.5f;
    float x0f = floorf(fx);
    float y0f = floorf(fy);
    int x0 = (int)x0f;
    int y0 = (int)y0f;
    float tx = fx - truncf(fx);
    float ty = fy - truncf(fy);
    uint8_t c00[4], c10[4], c01[4], c11[4];
    texel(t.tex, t.tw, t.th, x0, y0, t.wrap, c00);
    texel(t.tex, t.tw, t.th, x0 + 1, y0, t.wrap, c10);
    texel(t.tex, t.tw, t.th, x0, y0 + 1, t.wrap, c01);
    texel(t.tex, t.tw, t.th, x0 + 1, y0 + 1, t.wrap, c11);
    for (int k = 0; k < 4; ++k) {
        float top = (float)c00[k] * (1.0f - tx) + (float)c10[k] * tx;
        float bot = (float)c01[k] * (1.0f - tx) + (float)c11[k] * tx;
        float val = top * (1.0f - ty) + bot * ty;
        // 等价 Rust f32::round（值域 0..255，非负时 floor(v+0.5) 即四舍五入）。
        float rv = (float)(int)(val + 0.5f);
        if (rv < 0.0f) rv = 0.0f;
        if (rv > 255.0f) rv = 255.0f;
        out[k] = (uint8_t)rv;
    }
}

// 屏幕空间量：x, y, 1/w（越大越近）。
inline void to_screen(const float p[4], int32_t w, int32_t h, float *sx, float *sy,
                      float *sinv) {
    float iw = 1.0f / p[3];
    *sx = ((p[0] * iw) * 0.5f + 0.5f) * (float)w;
    *sy = (1.0f - ((p[1] * iw) * 0.5f + 0.5f)) * (float)h;
    *sinv = iw;
}

struct TriScreen {
    float ax, ay, ainv;
    float bx, by, binv;
    float cx, cy, cinv;
    float inv_area;
    float x0f, x1f, y0f, y1f;
    bool ok;
    uint32_t r[3], g[3], b[3];
    float tr, tg, tb;
};

inline TriScreen prep(const Tri &t, const Frame &f) {
    TriScreen s;
    memset(&s, 0, sizeof(s));
    if (t.a[3] < kEpsW || t.b[3] < kEpsW || t.c[3] < kEpsW) return s;
    to_screen(t.a, f.w, f.h, &s.ax, &s.ay, &s.ainv);
    to_screen(t.b, f.w, f.h, &s.bx, &s.by, &s.binv);
    to_screen(t.c, f.w, f.h, &s.cx, &s.cy, &s.cinv);
    float area = (s.bx - s.ax) * (s.cy - s.ay) - (s.by - s.ay) * (s.cx - s.ax);
    if (fabsf(area) < 0.5f) return s;
    s.x0f = fminf(fminf(s.ax, s.bx), s.cx);
    s.x1f = fmaxf(fmaxf(s.ax, s.bx), s.cx);
    s.y0f = fminf(fminf(s.ay, s.by), s.cy);
    s.y1f = fmaxf(fmaxf(s.ay, s.by), s.cy);
    if (s.x1f <= s.x0f || s.y1f <= s.y0f) return s;
    s.inv_area = 1.0f / area;
    if (!t.uv) {
        s.r[0] = (t.col[0] >> 16) & 0xFF;
        s.g[0] = (t.col[0] >> 8) & 0xFF;
        s.b[0] = t.col[0] & 0xFF;
        s.r[1] = (t.col[1] >> 16) & 0xFF;
        s.g[1] = (t.col[1] >> 8) & 0xFF;
        s.b[1] = t.col[1] & 0xFF;
        s.r[2] = (t.col[2] >> 16) & 0xFF;
        s.g[2] = (t.col[2] >> 8) & 0xFF;
        s.b[2] = t.col[2] & 0xFF;
    } else if (t.tint == 0) {
        s.tr = s.tg = s.tb = 255.0f;
    } else {
        s.tr = (float)((t.tint >> 16) & 0xFF);
        s.tg = (float)((t.tint >> 8) & 0xFF);
        s.tb = (float)(t.tint & 0xFF);
    }
    s.ok = true;
    return s;
}

// 4 像素一组的覆盖判定。返回掩码，bary 结果写回 w0/w1/w2。
inline int cover4(float px0, float py, const TriScreen &s, float *w0, float *w1,
                  float *w2) {
#if BECF_HAVE_SSE2
    __m128 px = _mm_setr_ps(px0, px0 + 1.0f, px0 + 2.0f, px0 + 3.0f);
    __m128 pys = _mm_set1_ps(py);
    __m128 bx = _mm_set1_ps(s.bx), by = _mm_set1_ps(s.by);
    __m128 cx = _mm_set1_ps(s.cx), cy = _mm_set1_ps(s.cy);
    __m128 ax = _mm_set1_ps(s.ax), ay = _mm_set1_ps(s.ay);
    __m128 ia = _mm_set1_ps(s.inv_area);
    __m128 e0 = _mm_mul_ps(_mm_sub_ps(_mm_mul_ps(_mm_sub_ps(bx, px), _mm_sub_ps(cy, pys)),
                                      _mm_mul_ps(_mm_sub_ps(by, pys), _mm_sub_ps(cx, px))),
                           ia);
    __m128 e1 = _mm_mul_ps(_mm_sub_ps(_mm_mul_ps(_mm_sub_ps(cx, px), _mm_sub_ps(ay, pys)),
                                      _mm_mul_ps(_mm_sub_ps(cy, pys), _mm_sub_ps(ax, px))),
                           ia);
    __m128 e2 = _mm_sub_ps(_mm_sub_ps(_mm_set1_ps(1.0f), e0), e1);
    _mm_storeu_ps(w0, e0);
    _mm_storeu_ps(w1, e1);
    _mm_storeu_ps(w2, e2);
    __m128 e = _mm_set1_ps(-kEpsBary);
    __m128 m0 = _mm_cmpge_ps(e0, e);
    __m128 m1 = _mm_cmpge_ps(e1, e);
    __m128 m2 = _mm_cmpge_ps(e2, e);
    return _mm_movemask_ps(_mm_and_ps(_mm_and_ps(m0, m1), m2));
#else
    // arm64/其它架构：与 SSE 分支逐表达式同序的标量实现（4 像素）。
    int mask = 0;
    for (int k = 0; k < 4; ++k) {
        float px = px0 + (float)k;
        float e0 = ((s.bx - px) * (s.cy - py) - (s.by - py) * (s.cx - px)) * s.inv_area;
        float e1 = ((s.cx - px) * (s.ay - py) - (s.cy - py) * (s.ax - px)) * s.inv_area;
        float e2 = 1.0f - e0 - e1;
        w0[k] = e0;
        w1[k] = e1;
        w2[k] = e2;
        if (e0 >= -kEpsBary && e1 >= -kEpsBary && e2 >= -kEpsBary) {
            mask |= (1 << k);
        }
    }
    return mask;
#endif
}

void raster_span(const Tri &t, const TriScreen &s, const Frame &f, int y, int xa,
                 int xb, uint64_t *pix) {
    float py = (float)y + 0.5f;
    size_t row = (size_t)y * (size_t)f.w;
    float w0[4], w1[4], w2[4];
    int x = xa;
    while (x < xb) {
        int n = xb - x;
        int cnt = n >= 4 ? 4 : n;
        float px0 = (float)x + 0.5f;
        int mask = cover4(px0, py, s, w0, w1, w2);
        for (int k = 0; k < cnt; ++k) {
            if (!(mask & (1 << k))) continue;
            float b0 = w0[k], b1 = w1[k], b2 = w2[k];
            float inv = b0 * s.ainv + b1 * s.binv + b2 * s.cinv;
            size_t i = row + (size_t)(x + k);
            if (!(inv > f.depth[i])) continue;
            if (!t.uv) {
                uint32_t cr = (uint32_t)((float)s.r[0] * b0 + (float)s.r[1] * b1 +
                                         (float)s.r[2] * b2);
                uint32_t cg = (uint32_t)((float)s.g[0] * b0 + (float)s.g[1] * b1 +
                                         (float)s.g[2] * b2);
                uint32_t cb = (uint32_t)((float)s.b[0] * b0 + (float)s.b[1] * b1 +
                                         (float)s.b[2] * b2);
                if (cr > 255) cr = 255;
                if (cg > 255) cg = 255;
                if (cb > 255) cb = 255;
                f.px[i] = (cr << 16) | (cg << 8) | cb;
                f.depth[i] = inv;
            } else {
                float u = ((b0 * t.ua) * s.ainv + (b1 * t.ub) * s.binv + (b2 * t.uc) * s.cinv) / inv;
                float v = ((b0 * t.va) * s.ainv + (b1 * t.vb) * s.binv + (b2 * t.vc) * s.cinv) / inv;
                uint8_t c[4];
                sample(t, u, v, c);
                int a = (int)c[3];
                if (a == 0) continue;
                uint32_t rr = (uint32_t)((float)c[0] * s.tr / 255.0f);
                uint32_t gg = (uint32_t)((float)c[1] * s.tg / 255.0f);
                uint32_t bb = (uint32_t)((float)c[2] * s.tb / 255.0f);
                if (rr > 255) rr = 255;
                if (gg > 255) gg = 255;
                if (bb > 255) bb = 255;
                uint32_t col = (rr << 16) | (gg << 8) | bb;
                f.depth[i] = inv;
                if (a >= 255) {
                    f.px[i] = col;
                } else {
                    f.px[i] = blend(f.px[i], col, a);
                }
            }
            ++*pix;
        }
        x += cnt;
    }
}

void raster_tri(const Tri &t, const Frame &f, uint64_t *pix) {
    TriScreen s = prep(t, f);
    if (!s.ok) return;
    float cx0f = s.x0f < f.cx0 ? f.cx0 : s.x0f;
    float cx1f = s.x1f > f.cx1 ? f.cx1 : s.x1f;
    float cy0f = s.y0f < f.cy0 ? f.cy0 : s.y0f;
    float cy1f = s.y1f > f.cy1 ? f.cy1 : s.y1f;
    int xa = (int)floorf(cx0f);
    int xb = (int)ceilf(cx1f);
    int ya = (int)floorf(cy0f);
    int yb = (int)ceilf(cy1f);
    if (xa < 0) xa = 0;
    if (ya < 0) ya = 0;
    if (xb > f.w) xb = f.w;
    if (yb > f.h) yb = f.h;
    if (xb <= xa || yb <= ya) return;
    for (int y = ya; y < yb; ++y) raster_span(t, s, f, y, xa, xb, pix);
}

}  // namespace

extern "C" {

int32_t rf_cpp_version(void) { return 1; }

int32_t rf_cpp_begin(const RfFrame *frame) {
    try {
        if (!frame || !frame->pixels || !frame->depth || frame->width <= 0 ||
            frame->height <= 0) {
            g_last_err = RF_E_BAD_FRAME;
            return g_last_err;
        }
        g_frame.w = frame->width;
        g_frame.h = frame->height;
        g_frame.px = frame->pixels;
        g_frame.depth = frame->depth;
        g_frame.cx0 = frame->clip_x0;
        g_frame.cy0 = frame->clip_y0;
        g_frame.cx1 = frame->clip_x1;
        g_frame.cy1 = frame->clip_y1;
        g_tris.clear();
        g_pixels.store(0, std::memory_order_relaxed);
        memset(&g_stats, 0, sizeof(g_stats));
        g_last_err = RF_OK;
        return RF_OK;
    } catch (...) {
        g_last_err = RF_E_INTERNAL;
        return g_last_err;
    }
}

int32_t rf_cpp_tri_flat(const float *a, const float *b, const float *c,
                        uint32_t color) {
    return rf_cpp_tri_flat3(a, b, c, color, color, color);
}

int32_t rf_cpp_tri_flat3(const float *a, const float *b, const float *c,
                         uint32_t c0, uint32_t c1, uint32_t c2) {
    try {
        if (!a || !b || !c) return g_last_err = RF_E_BAD_FRAME;
        if (g_tris.size() >= (size_t)200000) return g_last_err = RF_E_OVERFLOW;
        Tri t;
        memset(&t, 0, sizeof(t));
        memcpy(t.a, a, sizeof(float) * 4);
        memcpy(t.b, b, sizeof(float) * 4);
        memcpy(t.c, c, sizeof(float) * 4);
        t.color = c0;
        t.col[0] = c0;
        t.col[1] = c1;
        t.col[2] = c2;
        t.uv = false;
        g_tris.push_back(t);
        return RF_OK;
    } catch (...) {
        return g_last_err = RF_E_INTERNAL;
    }
}

int32_t rf_cpp_tri_uv(const float *a, const float *b, const float *c, float ua,
                     float va, float ub, float vb, float uc, float vc,
                     const uint8_t *tex, int32_t tw, int32_t th, int32_t filter,
                     int32_t wrap, uint32_t tint) {
    try {
        if (!a || !b || !c || !tex || tw <= 0 || th <= 0)
            return g_last_err = RF_E_BAD_FRAME;
        if (g_tris.size() >= (size_t)200000) return g_last_err = RF_E_OVERFLOW;
        Tri t;
        memset(&t, 0, sizeof(t));
        memcpy(t.a, a, sizeof(float) * 4);
        memcpy(t.b, b, sizeof(float) * 4);
        memcpy(t.c, c, sizeof(float) * 4);
        t.ua = ua;
        t.va = va;
        t.ub = ub;
        t.vb = vb;
        t.uc = uc;
        t.vc = vc;
        t.tex = tex;
        t.tw = tw;
        t.th = th;
        t.filter = filter;
        t.wrap = wrap;
        t.tint = tint;
        t.uv = true;
        g_tris.push_back(t);
        return RF_OK;
    } catch (...) {
        return g_last_err = RF_E_INTERNAL;
    }
}

int32_t rf_cpp_end(void) {
    try {
        auto t0 = std::chrono::steady_clock::now();
        int ntiles_x = (g_frame.w + kTile - 1) / kTile;
        int ntiles_y = (g_frame.h + kTile - 1) / kTile;
        int total_tiles = ntiles_x * ntiles_y;
        int hw = (int)std::thread::hardware_concurrency();
        int workers = hw > 0 ? hw : 1;
        if (workers > 8) workers = 8;
        if (total_tiles < workers) workers = total_tiles > 0 ? total_tiles : 1;

        std::atomic<int> next{0};
        std::vector<std::thread> pool;
        std::vector<uint64_t> counts((size_t)workers, 0);
        for (int wi = 0; wi < workers; ++wi) {
            pool.emplace_back([&, wi]() {
                uint64_t pix = 0;
                for (;;) {
                    int ti = next.fetch_add(1, std::memory_order_relaxed);
                    if (ti >= total_tiles) break;
                    int tx = ti % ntiles_x;
                    int ty = ti / ntiles_x;
                    int xa = tx * kTile;
                    int ya = ty * kTile;
                    int xb = xa + kTile;
                    int yb = ya + kTile;
                    if (xb > g_frame.w) xb = g_frame.w;
                    if (yb > g_frame.h) yb = g_frame.h;
                    Frame tile = g_frame;
                    tile.cx0 = fmaxf(tile.cx0, (float)xa);
                    tile.cy0 = fmaxf(tile.cy0, (float)ya);
                    tile.cx1 = fminf(tile.cx1, (float)xb);
                    tile.cy1 = fminf(tile.cy1, (float)yb);
                    for (size_t k = 0; k < g_tris.size(); ++k)
                        raster_tri(g_tris[k], tile, &pix);
                }
                counts[(size_t)wi] = pix;
            });
        }
        for (auto &th : pool) th.join();
        uint64_t pix = 0;
        for (auto v : counts) pix += v;
        auto t1 = std::chrono::steady_clock::now();
        g_stats.tris = g_tris.size();
        g_stats.pixels = pix;
        g_stats.us = (uint64_t)std::chrono::duration_cast<std::chrono::microseconds>(t1 - t0).count();
        g_stats.threads = workers;
        g_pixels.store(pix, std::memory_order_relaxed);
        return RF_OK;
    } catch (...) {
        return g_last_err = RF_E_INTERNAL;
    }
}

int32_t rf_cpp_stats(RfStats *out) {
    if (!out) return RF_E_BAD_FRAME;
    *out = g_stats;
    return RF_OK;
}

}  // extern "C"
