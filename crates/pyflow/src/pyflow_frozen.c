/* pyflow 自定义冻结模块表。
 *
 * 标准库由 CPython 自身的 _PyImport_FrozenStdlib 提供；这里只追加
 * pyflow / pyflow.draw / pyflow.node。get_code 置 NULL，导入器使用
 * 冻结字节数组经 marshal 反序列化，不依赖 deepfreeze 生成的 C 函数。
 */
#include <Python.h>

#include "pyflow_frozen_arrays.inc"

static const struct _frozen pyflow_custom_frozen[] = {
#include "pyflow_frozen_entries.inc"
    {0, 0, 0, 0, 0}
};

void pyflow_install_frozen_modules(void) {
    PyImport_FrozenModules = pyflow_custom_frozen;
}

/* 静态嵌入时不使用 deepfreeze 生成的静态代码对象；冻结字节数组由导入器反序列化。 */
int _Py_Deepfreeze_Init(void) {
    return 0;
}

void _Py_Deepfreeze_Fini(void) {
}

/* pythoncore 的 Windows 动态加载代码在 MS_COREDLL 下引用该全局；静态 DLL 中给空值。 */
void *PyWin_DLLhModule = 0;

/* Rust 侧不复制庞大的 PyConfig 布局；只通过该辅助函数设置 program_name。 */
void pyflow_config_set_program_name(PyConfig *config, wchar_t *program_name) {
    config->program_name = program_name;
}

void pyflow_config_set_site_import(PyConfig *config, int enabled) {
    config->site_import = enabled;
}
