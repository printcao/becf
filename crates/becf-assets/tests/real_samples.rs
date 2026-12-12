//! 真实样本导入验证（G7：几何/材质来自原文件，不允许盒体冒充）。
//!
//! 样本目录由环境变量 `BECF_REAL_SAMPLES` 指定，默认 `refs/samples`；缺失时跳过。

use becf_assets::{load_glb_full, EmbeddedImage};

fn read_sample(rel: &str) -> Option<Vec<u8>> {
    let base = std::env::var_os("BECF_REAL_SAMPLES")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("refs/samples"));
    std::fs::read(base.join(rel)).ok()
}

#[test]
fn akari_imports_vertices_materials_and_textures() {
    let Some(bytes) = read_sample("glb/chars/char_akari.glb") else {
        eprintln!("跳过：未找到 char_akari.glb 样本");
        return;
    };
    let imp = load_glb_full(&bytes).expect("char_akari 必须能解析");

    assert!(imp.stats.vertex_count > 0, "顶点数必须 > 0");
    assert!(imp.stats.triangle_count > 0, "三角数必须 > 0");
    assert!(imp.stats.mesh_count >= 1, "至少一个 mesh");
    assert!(imp.materials.len() >= 10, "角色应有多个材质");
    assert!(imp.stats.joint_count >= 100, "akari 应有上百骨骼关节");
    assert!(
        imp.images.iter().any(|i| i.decoded()),
        "至少一张内嵌贴图解码成功（JPEG/PNG）"
    );
    assert!(
        imp.materials
            .iter()
            .any(|m| m.base_color_texture.is_some()),
        "至少一个材质绑定 baseColorTexture（五官配色来源）"
    );
    // 每个网格都应带 UV（无 UV 时导入器补零，这里断言不 panic 且数量对齐）。
    for m in &imp.meshes {
        assert_eq!(m.uvs.len(), m.positions.len());
        assert_eq!(m.normals.len(), m.positions.len());
    }
}

#[test]
fn missing_or_unsupported_image_degrades_to_readable_placeholder() {
    // WebP 等未接入格式：不 panic，给出可读错误，to_texture 退化为占位纹理。
    let img = EmbeddedImage {
        index: 0,
        name: "Face".to_string(),
        mime: "image/webp".to_string(),
        width: 0,
        height: 0,
        rgba: None,
        decode_error: Some("WebP 内嵌图解码未接入".to_string()),
    };
    assert!(!img.decoded());
    let tex = img.to_texture();
    assert_eq!(tex.width, 16);
    assert_eq!(tex.height, 16);
    assert_eq!(tex.rgba.len(), 16 * 16 * 4);
    assert!(img.decode_error.as_ref().unwrap().contains("WebP"));
}

#[test]
fn book_stack_and_bench_have_geometry() {
    for rel in ["room/prop_book_stack.glb", "room/prop_bench.glb"] {
        let Some(bytes) = read_sample(rel) else {
            eprintln!("跳过：未找到 {rel}");
            continue;
        };
        let imp = load_glb_full(&bytes).expect("道具必须解析");
        assert!(imp.stats.vertex_count > 0, "{rel} 顶点>0");
        assert!(imp.stats.triangle_count > 0, "{rel} 三角>0");
    }
}
