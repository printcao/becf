//! 链接静态 CPython 3.11.9，并把 pyflow 包冻结进二进制。
//!
//! 静态库目录由 `BECF_PYFLOW_BUILD` 指定；未设置时使用仓库内
//! `third_party/pyflow-build`。该目录不随公开仓库分发，构建 pyflow 时需自行准备。
use std::env;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // 注意：build.rs 本身在 host（Windows）上编译并运行，#[cfg(target_os)]
    // 反映的是 host 而非交叉目标；判断 Android 目标必须读 CARGO_CFG_TARGET_OS。
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        android_build();
        return;
    }

    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = env::var_os("BECF_PYFLOW_BUILD")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("../..").join("third_party").join("pyflow-build"));
    let root = root.as_path();
    let py_root = root.join("Python-3.11.9");
    let lib_dir = root.join("pcbuild-static").join("amd64");
    let lib = lib_dir.join("pythoncore_static.lib");
    if !lib.exists() {
        panic!(
            "缺少静态 CPython 库：{}。请设置 BECF_PYFLOW_BUILD 指向包含 Python-3.11.9 与 pcbuild-static 的目录。",
            lib.display()
        );
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let freeze = py_root
        .join("PCbuild")
        .join("amd64")
        .join("_freeze_module.exe");
    if !freeze.exists() {
        panic!("缺少 _freeze_module.exe：{}", freeze.display());
    }

    // (模块名, 相对 crates/pyflow 的源文件, 是否包)
    let modules = [
        ("pyflow", "python/pyflow/__init__.py", true),
        ("pyflow.draw", "python/pyflow/draw.py", false),
        ("pyflow.node", "python/pyflow/node.py", false),
        ("becf", "python/becf/__init__.py", true),
    ];

    let mut arrays = String::new();
    let mut entries = String::new();
    for (name, rel, is_package) in modules {
        let source = manifest.join(rel);
        if !source.exists() {
            panic!("缺少冻结源文件：{}", source.display());
        }
        let symbol = name.replace('.', "_");
        let header = out_dir.join(format!("{symbol}.h"));
        let status = Command::new(&freeze)
            .arg(name)
            .arg(&source)
            .arg(&header)
            .status()
            .expect("无法启动 _freeze_module.exe");
        if !status.success() {
            panic!("冻结 {name} 失败：{status}");
        }
        println!("cargo:rerun-if-changed={}", source.display());

        arrays.push_str(&format!("#include \"{symbol}.h\"\n"));
        entries.push_str(&format!(
            "{{\"{name}\", _Py_M__{symbol}, (int)sizeof(_Py_M__{symbol}), {is_package}, NULL}},\n",
            is_package = if is_package { 1 } else { 0 }
        ));
    }

    let arrays_path = out_dir.join("pyflow_frozen_arrays.inc");
    let entries_path = out_dir.join("pyflow_frozen_entries.inc");
    std::fs::write(&arrays_path, arrays).expect("写冻结数组片段失败");
    std::fs::write(&entries_path, entries).expect("写冻结表片段失败");

    cc::Build::new()
        .file(manifest.join("src/pyflow_frozen.c"))
        .include(&out_dir)
        .include(py_root.join("Include"))
        .include(py_root.join("PC"))
        .define("Py_NO_ENABLE_SHARED", None)
        .warnings(false)
        .compile("pyflow_frozen");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=static=pythoncore_static");
    // 发布 DLL 不保留 CodeView/PDB 引用；PDB 只留在 target 调试目录，不进 staging。
    println!("cargo:rustc-link-arg=/DEBUG:NONE");

    // pythoncore.vcxproj / pyproject.props 显式引用的 Windows 系统库；
    // 另补常见 Win32 导入库，避免静态库对象在最终 cdylib 链接时缺符号。
    for name in [
        "version",
        "ws2_32",
        "pathcch",
        "bcrypt",
        "advapi32",
        "shell32",
        "ole32",
        "oleaut32",
        "user32",
        "gdi32",
        "winspool",
        "comdlg32",
        "uuid",
        "rpcrt4",
        "shlwapi",
        "crypt32",
        "secur32",
        "iphlpapi",
        "userenv",
        "psapi",
        "dbghelp",
        "kernel32",
    ] {
        println!("cargo:rustc-link-lib={name}");
    }

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", lib.display());
    println!("cargo:rerun-if-changed={}", arrays_path.display());
    println!("cargo:rerun-if-changed={}", entries_path.display());
}

fn android_build() {
    // Android arm64 分支：链接预编译 CPython 3.11 共享库（Chaquopy target 包）。
    // 不使用 Windows 版 pythoncore_static.lib / _freeze_module.exe /
    // /DEBUG:NONE / 22 个 Win32 导入库。
    // 冻结模块降级见 src/pyflow_android_shim.c 与
    // dist_android/probe/pyflow-android-notes.md。
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let root = env::var_os("BECF_PYTHON311_ANDROID")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            manifest
                .join("../..")
                .join("third_party")
                .join("python311-android")
        });

    let include_dir = root.join("include").join("python3.11");
    let lib_dir = root.join("jniLibs").join("arm64-v8a");
    let python_so = lib_dir.join("libpython3.11.so");
    let python_h = include_dir.join("Python.h");

    if !python_h.exists() {
        panic!(
            "缺少 Android CPython 头文件：{}。请解压 Chaquopy target 包到 \
             third_party/python311-android，或设置 BECF_PYTHON311_ANDROID。",
            python_h.display()
        );
    }
    if !python_so.exists() {
        panic!(
            "缺少 Android CPython 共享库：{}。请解压 Chaquopy target 包到 \
             third_party/python311-android，或设置 BECF_PYTHON311_ANDROID。",
            python_so.display()
        );
    }

    // 空冻结表 + PyConfig 辅助函数；不编译 Windows 的 pyflow_frozen.c。
    cc::Build::new()
        .file(manifest.join("src/pyflow_android_shim.c"))
        .include(&include_dir)
        .warnings(false)
        .compile("pyflow_android_shim");

    println!("cargo:rustc-link-search=native={}", lib_dir.display());
    println!("cargo:rustc-link-lib=dylib=python3.11");
    // APK 内 libpython3.11.so 与 libpyflow.so 同目录；$ORIGIN 便于非 APK 部署。
    // Android 动态链接器对 rpath 支持有限，APK 场景主要靠 nativeLibraryDir。
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={}", python_so.display());
    println!("cargo:rerun-if-changed={}", python_h.display());
    println!(
        "cargo:rerun-if-changed={}",
        manifest.join("src/pyflow_android_shim.c").display()
    );
}
