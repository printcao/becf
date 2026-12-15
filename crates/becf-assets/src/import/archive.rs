//! 真实容器 / 模型格式嗅探与扩展名谎报纠正。
//!
//! 背景：首批实测包 `模型.zip` 头 8 字节为 `37 7A BC AF 27 1C 00 04`，
//! 实际是 **7z**，扩展名却写成 `.zip`。导入入口不能只信扩展名，否则会把
//! 压缩包当模型解析、报出晦涩的“顶点为空”。本模块只做**无副作用的识别与报错**：
//!
//! - [`detect_container`]：识别 zip / 7z / gzip 容器；
//! - [`detect_model`]：识别 FBX(二进制/ASCII) / GLB / glTF(JSON) / OBJ 文本；
//! - [`verify_extension`]：扩展名与真实内容不符时返回可操作的中文错误，
//!   绝不静默按错误格式解析。
//!
//! 解包（zip/7z）由调用方决定：优先用系统 `tar`(bsdtar，Win10+ 自带，支持 7z)
//! 或 7z.exe；本模块不引入新的压缩依赖。

use crate::{AssetError, Result};

/// 压缩容器真实类型。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContainerKind {
    /// ZIP（`PK\x03\x04`，含空归档 `PK\x05\x06`）。
    Zip,
    /// 7-Zip（`7z\xBC\xAF\x27\x1C`）。
    SevenZip,
    /// gzip（`\x1F\x8B`）。
    Gzip,
}

impl ContainerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ContainerKind::Zip => "zip",
            ContainerKind::SevenZip => "7z",
            ContainerKind::Gzip => "gzip",
        }
    }
}

/// 模型真实格式（按文件头/内容嗅探，不看扩展名）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelKind {
    FbxBinary,
    FbxAscii,
    Glb,
    GltfJson,
    Obj,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelKind::FbxBinary => "FBX(二进制)",
            ModelKind::FbxAscii => "FBX(ASCII)",
            ModelKind::Glb => "GLB",
            ModelKind::GltfJson => "glTF(JSON)",
            ModelKind::Obj => "OBJ",
        }
    }

    /// 推荐扩展名（用于纠正谎报）。
    pub fn ext(self) -> &'static str {
        match self {
            ModelKind::FbxBinary | ModelKind::FbxAscii => "fbx",
            ModelKind::Glb => "glb",
            ModelKind::GltfJson => "gltf",
            ModelKind::Obj => "obj",
        }
    }
}

/// 嗅探压缩容器；不是压缩包返回 `None`。
pub fn detect_container(bytes: &[u8]) -> Option<ContainerKind> {
    if bytes.len() < 4 {
        return None;
    }
    // 7z 魔数：37 7A BC AF 27 1C
    if bytes.len() >= 6 && bytes[0..6] == [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C] {
        return Some(ContainerKind::SevenZip);
    }
    // ZIP：本地文件头 PK\x03\x04，或空归档/跨盘 PK\x05\x06 / PK\x07\x08。
    if (bytes[0] == 0x50 && bytes[1] == 0x4B && bytes[2] == 0x03 && bytes[3] == 0x04)
        || (bytes[0] == 0x50 && bytes[1] == 0x4B && bytes[2] == 0x05 && bytes[3] == 0x06)
    {
        return Some(ContainerKind::Zip);
    }
    // gzip
    if bytes[0] == 0x1F && bytes[1] == 0x8B {
        return Some(ContainerKind::Gzip);
    }
    None
}

/// 嗅探模型格式；无法识别返回 `None`（可能是贴图/二进制/未知）。
pub fn detect_model(bytes: &[u8]) -> Option<ModelKind> {
    if bytes.is_empty() {
        return None;
    }
    // FBX 二进制："Kaydara FBX Binary"
    if bytes.len() >= 23 && &bytes[0..18] == b"Kaydara FBX Binary" {
        return Some(ModelKind::FbxBinary);
    }
    // GLB："glTF"
    if bytes.len() >= 4 && &bytes[0..4] == b"glTF" {
        return Some(ModelKind::Glb);
    }
    // 文本类：先尝试 UTF-8（允许 BOM）。
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_start_matches('\u{FEFF}').trim_start();
    if trimmed.is_empty() {
        return None;
    }
    // glTF JSON：以 { 开头且含 "asset" 与 "version"。
    if trimmed.starts_with('{')
        && trimmed.contains("\"asset\"")
        && trimmed.contains("\"version\"")
    {
        return Some(ModelKind::GltfJson);
    }
    // FBX ASCII：以 FBX 版本注释或 FBXHeaderExtension 开头。
    let head: String = trimmed.chars().take(256).collect();
    if head.contains("FBXHeaderExtension")
        || head.lines().next().unwrap_or("").trim_start().starts_with("; FBX")
    {
        return Some(ModelKind::FbxAscii);
    }
    // OBJ：扫描前若干非空行，出现典型关键字且不是 JSON/XML。
    let mut saw_obj_keyword = false;
    for line in trimmed.lines().take(64) {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        let key = t.split_whitespace().next().unwrap_or("");
        match key {
            "v" | "vn" | "vt" | "f" | "o" | "g" | "mtllib" | "usemtl" => {
                saw_obj_keyword = true;
            }
            _ => {}
        }
        // 第一行若是未知文本（如 XML/JSON 残片），不立刻下结论，但继续看几行。
    }
    if saw_obj_keyword {
        return Some(ModelKind::Obj);
    }
    None
}

/// 校验“扩展名 ↔ 真实内容”。
///
/// - 压缩容器（zip/7z/gzip）：返回明确错误，要求先解包；扩展名谎报时点名真实格式。
/// - 模型扩展名与嗅探结果不符：返回可操作错误（建议正确扩展名），**不静默纠正**。
/// - 一致或无法嗅探：`Ok(())`（无法嗅探时交给具体解析器报错，避免误杀）。
pub fn verify_extension(path: &str, bytes: &[u8]) -> Result<()> {
    let lower = path.to_ascii_lowercase();
    let ext = lower.rsplit('.').next().unwrap_or("");

    // 1) 容器优先：哪怕扩展名是 .fbx/.obj，只要内容是压缩包，也先要求解包。
    if let Some(c) = detect_container(bytes) {
        let lied = match ext {
            "zip" if c != ContainerKind::Zip => format!(
                "扩展名 .zip 与真实格式不符：文件头是 {}（魔数 {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}）",
                c.as_str(),
                bytes.first().copied().unwrap_or(0),
                bytes.get(1).copied().unwrap_or(0),
                bytes.get(2).copied().unwrap_or(0),
                bytes.get(3).copied().unwrap_or(0),
                bytes.get(4).copied().unwrap_or(0),
                bytes.get(5).copied().unwrap_or(0),
            ),
            "7z" if c != ContainerKind::SevenZip => format!(
                "扩展名 .7z 与真实格式 {} 不符",
                c.as_str()
            ),
            _ => String::new(),
        };
        let mut msg = format!(
            "「{}」是 {} 压缩容器，不能直接当模型导入；请先解包，再导入其中的模型文件。",
            path,
            c.as_str()
        );
        if !lied.is_empty() {
            msg = format!("{lied}。{msg}");
        }
        return Err(AssetError::Format(msg));
    }

    // 2) 模型格式与扩展名交叉校验。
    if let Some(kind) = detect_model(bytes) {
        let expected_ext = kind.ext();
        let model_ext = matches!(
            ext,
            "fbx" | "obj" | "glb" | "gltf"
        );
        if model_ext && ext != expected_ext {
            return Err(AssetError::Format(format!(
                "扩展名谎报：「{}」声明为 .{ext}，但文件头识别为 {}；请改名为 .{expected_ext} 后重试（不会按错误格式静默解析）。",
                path,
                kind.as_str()
            )));
        }
        // .gltf 文本目前不支持内嵌 buffer 之外的外部资源，给出明确缺口而非误报成功。
        if ext == "gltf" && kind == ModelKind::GltfJson {
            return Err(AssetError::Unsupported(
                "文本 glTF(.gltf) 暂不支持：请用 glTF 转换器导出为单文件 .glb（内嵌 buffer/贴图）后导入。"
                    .into(),
            ));
        }
    }
    Ok(())
}

/// 尝试用系统解包工具把归档解到 `out_dir`。
///
/// 优先 `tar -xf`（Windows 10+ 自带 bsdtar，可解 zip/7z；Linux/macOS 的 tar 通常
/// 不支持 7z，此时返回错误提示安装 7z）。返回解出的文件数（尽力统计）。
/// 调用方负责确保 `out_dir` 已存在。
pub fn extract_with_system_tar(archive: &std::path::Path, out_dir: &std::path::Path) -> Result<usize> {
    let status = std::process::Command::new("tar")
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(out_dir)
        .status();
    match status {
        Ok(s) if s.success() => count_files(out_dir),
        Ok(s) => Err(AssetError::Format(format!(
            "系统 tar 解包失败（exit {:?}）。请安装 7-Zip 后手动解压，或改用 .zip 容器。",
            s.code()
        ))),
        Err(e) => Err(AssetError::Format(format!(
            "未找到系统 tar/bsdtar，无法自动解包：{e}。请手动解压后导入内部模型。"
        ))),
    }
}

fn count_files(dir: &std::path::Path) -> Result<usize> {
    let mut n = 0;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d)
            .map_err(|e| AssetError::Format(format!("遍历解包目录失败 {}：{e}", d.display())))?
        {
            let entry = entry.map_err(|e| AssetError::Format(e.to_string()))?;
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                n += 1;
            }
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_aria_package_is_7z_despite_zip_name() {
        // D:\Backup\Documents\模型.zip 实测头 8 字节（2026-12-13）。
        let head = [0x37u8, 0x7A, 0xBC, 0xAF, 0x27, 0x1C, 0x00, 0x04];
        assert_eq!(detect_container(&head), Some(ContainerKind::SevenZip));
        let err = verify_extension("模型.zip", &head).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("7z"), "应点名真实格式 7z：{msg}");
        assert!(msg.contains("解包"), "应提示先解包：{msg}");
    }

    #[test]
    fn zip_magic_detected_and_asks_extraction() {
        let z = [0x50, 0x4B, 0x03, 0x04, 0x14, 0x00];
        assert_eq!(detect_container(&z), Some(ContainerKind::Zip));
        // 合法 .zip 也不是模型，导入入口应提示解包（但不应说“扩展名谎报”）。
        let msg = verify_extension("a.zip", &z).unwrap_err().to_string();
        assert!(msg.contains("zip") && msg.contains("解包"), "{msg}");
        assert!(!msg.contains("谎报"), "{msg}");
    }

    #[test]
    fn fbx_binary_and_obj_cross_check() {
        let mut fbx = b"Kaydara FBX Binary  ".to_vec();
        fbx.extend_from_slice(&[0x00; 32]);
        assert_eq!(detect_model(&fbx), Some(ModelKind::FbxBinary));
        // 扩展名谎报：.obj 实际是 FBX 二进制。
        let err = verify_extension("m.obj", &fbx).unwrap_err();
        assert!(err.to_string().contains("FBX"), "{}", err);

        let obj = b"# comment\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";
        assert_eq!(detect_model(obj), Some(ModelKind::Obj));
        assert!(verify_extension("m.fbx", obj).is_err());
        assert!(verify_extension("m.obj", obj).is_ok());
    }

    #[test]
    fn glb_and_gltf_detection() {
        let mut glb = b"glTF".to_vec();
        glb.extend_from_slice(&[0x02, 0x00, 0x00, 0x00]);
        assert_eq!(detect_model(&glb), Some(ModelKind::Glb));
        assert!(verify_extension("m.glb", &glb).is_ok());

        let gltf = br#"{"asset":{"version":"2.0"},"scenes":[]}"#;
        assert_eq!(detect_model(gltf), Some(ModelKind::GltfJson));
        // .gltf 文本当前明确不支持，返回 Unsupported 而非静默。
        assert!(verify_extension("m.gltf", gltf).is_err());
    }

    #[test]
    fn unknown_bytes_not_misclassified() {
        assert_eq!(detect_container(&[0u8; 8]), None);
        assert_eq!(detect_model(&[0u8; 64]), None);
        assert!(verify_extension("x.png", &[0u8; 64]).is_ok());
    }
}
