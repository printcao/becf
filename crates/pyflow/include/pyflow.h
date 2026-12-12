/*
 * pyflow.dll stable C ABI (G18).
 *
 * 六个导出函数：
 *   pyflow_version
 *   pyflow_init
 *   pyflow_run_source
 *   pyflow_run_pybe
 *   pyflow_register_host
 *   pyflow_shutdown
 *
 * 字符串内存约定：
 *   pyflow_version 返回静态字符串，调用方不得释放。
 *   pyflow_run_source / pyflow_run_pybe 的 *out_err 由 pyflow.dll 用
 *   LocalAlloc(LMEM_FIXED) 分配；调用方必须用 LocalFree 释放。
 *   成功时 *out_err 是 JSON 结果文本（例如 "3" 或 "null"）；
 *   失败时是 Python 异常文本。
 */
#ifndef PYFLOW_H
#define PYFLOW_H

#include <stddef.h>

#ifdef _WIN32
#define PYFLOW_API __declspec(dllexport)
#else
#define PYFLOW_API __attribute__((visibility("default")))
#endif

#ifdef __cplusplus
extern "C" {
#endif

#define PYFLOW_ABI_VERSION 1u

/* 2D 宿主 vtable。字段只能在末尾追加；size 为调用方结构体字节数。 */
typedef struct PyFlowHostVTable {
    unsigned int abi_version;
    unsigned int size;

    int (*log)(int level, const char *message);

    int (*rect)(double x, double y, double width, double height,
                unsigned int color);
    int (*text)(double x, double y, const char *text, double size,
                unsigned int color);
    int (*sprite)(const char *sprite_id, double x, double y,
                  double width, double height, double rotation,
                  double alpha);
    int (*texture)(const char *texture_id, const char *path);

    int (*hud_create)(const char *hud_id, const char *kind,
                      double x, double y, double width, double height);
    int (*hud_set_text)(const char *hud_id, const char *text);
    int (*hud_set_visible)(const char *hud_id, int visible);

    int (*node_create)(const char *node_id, const char *kind,
                       double x, double y);
    int (*node_destroy)(const char *node_id);
    int (*node_set_visible)(const char *node_id, int visible);
    int (*node_set_position)(const char *node_id, double x, double y);
    int (*node_set_layer)(const char *node_id, int layer);

    /* 末尾追加：pyflow.emit(name, payload_json)。 */
    int (*emit_event)(const char *name, const char *payload_json);

    /* 末尾追加：becf.call(name, args_json)；out_json 由宿主 LocalAlloc。 */
    int (*host_call)(const char *name, const char *args_json, char **out_json);
} PyFlowHostVTable;

/* 返回 "1.0.0 abi3.11-becf1"。 */
PYFLOW_API const char *pyflow_version(void);

/* 幂等初始化静态 CPython；成功返回 0。 */
PYFLOW_API int pyflow_init(void);

/*
 * 执行源码。
 * mode=257 (Py_file_input) 或 258 (Py_eval_input)。
 * filename 可为 NULL。成功返回 0，失败返回 -1。
 */
PYFLOW_API int pyflow_run_source(const char *source,
                                 const char *filename,
                                 int mode,
                                 char **out_err);

/*
 * 执行 PYBE 容器。
 * len==0 时 path_or_blob 是文件路径；否则是内存中的完整 PYBE 字节。
 * 当前切片支持源码型 body；marshal 字节码会明确返回错误。
 */
PYFLOW_API int pyflow_run_pybe(const char *path_or_blob,
                               size_t len,
                               char **out_err);

/* 注册 2D 宿主 vtable；abi/size 不匹配返回 -1。 */
PYFLOW_API int pyflow_register_host(const PyFlowHostVTable *vtable);

/* 关闭 CPython；进程退出前调用一次。 */
PYFLOW_API void pyflow_shutdown(void);

#ifdef __cplusplus
}
#endif

#endif /* PYFLOW_H */
