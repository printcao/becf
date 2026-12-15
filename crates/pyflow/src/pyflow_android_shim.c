/* Android arm64 专用 C 垫片（仅在 target_os=android 时由 build.rs 编译）。
 *
 * 与 Windows 侧 pyflow_frozen.c 的差异：
 * 1. 不调用 _freeze_module，不生成/链接 pyflow 四个模块的冻结字节数组；
 *    PyImport_FrozenModules 被置为仅含终止项的空表。pyflow / pyflow.draw /
 *    pyflow.node / becf 改为运行时从 APK assets 解压目录（PYTHONPATH）导入 .py。
 * 2. PyConfig 字段偏移由 Chaquopy 3.11.17 头文件（include/python3.11）保证。
 * 3. 额外提供 pyflow_config_apply_android_env：isolated 配置默认忽略
 *    PYTHONHOME/PYTHONPATH，这里在 Py_InitializeFromConfig 之前把宿主 setenv
 *    的值写入 config。该函数仅通过编译验证，未在 Android 设备上运行验证。
 */
#include <Python.h>

#include <stdlib.h>

static const struct _frozen pyflow_android_empty_frozen[] = {
    {0, 0, 0, 0, 0}
};

/* 空冻结表：不覆盖标准库冻结表（3.11 中标准库冻结模块由
 * _PyImport_FrozenStdlib 单独提供），仅保证自定义模块没有冻结条目。 */
void pyflow_install_frozen_modules(void) {
    PyImport_FrozenModules = (const struct _frozen *)pyflow_android_empty_frozen;
}

void pyflow_config_set_program_name(PyConfig *config, wchar_t *program_name) {
    config->program_name = program_name;
}

void pyflow_config_set_site_import(PyConfig *config, int enabled) {
    config->site_import = enabled;
}

/* 读取宿主在 pyflow_init 前设置的 PYTHONHOME / PYTHONPATH。
 * PyConfig_Clear 会释放 home / pythonpath_env（均由 Py_DecodeLocale 分配，
 * 与 PyMem_RawFree 配对）。 */
void pyflow_config_apply_android_env(PyConfig *config) {
    config->use_environment = 1;

    const char *home = getenv("PYTHONHOME");
    if (home != NULL && home[0] != '\0') {
        wchar_t *w_home = Py_DecodeLocale(home, NULL);
        if (w_home != NULL) {
            config->home = w_home;
        }
    }

    const char *pythonpath = getenv("PYTHONPATH");
    if (pythonpath != NULL && pythonpath[0] != '\0') {
        wchar_t *w_path = Py_DecodeLocale(pythonpath, NULL);
        if (w_path != NULL) {
            config->pythonpath_env = w_path;
        }
    }
}
