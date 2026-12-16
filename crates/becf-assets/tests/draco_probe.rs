//! 3D 资产线（2026-12-16）：Draco 压缩 GLB 的解码与失败口径。
//!
//! 第二轮 A3 起，`becf-assets` 通过纯 Rust 的 `draco-core` 真正解码
//! `KHR_draco_mesh_compression`。本文件覆盖：
//! 1. 声明了 Draco 但位流损坏（全零）→ 明确的“解码失败”错误（不再是
//!    “未链接解码器”的旧文案，也不会静默产出空网格）；
//! 2. 未压缩普通三角 GLB 照常解析（对照）；
//! 3. 真实 Khronos Box/glTF-Draco 样本（118B 压缩位流内联）解出 24 顶点 /
//!    36 索引 / 12 三角，顶点为单位立方体 8 角点；
//! 4. 扩展结构缺 bufferView → 明确的结构错误。
//!
//! 样本来源：
//! https://cdn.jsdelivr.net/gh/KhronosGroup/glTF-Sample-Models@master/2.0/Box/glTF-Draco/Box.gltf
//! https://cdn.jsdelivr.net/gh/KhronosGroup/glTF-Sample-Models@master/2.0/Box/glTF-Draco/Box.bin
//! （GitHub raw 在本机被连接重置，经 jsDelivr 镜像下载；Box.bin SHA256 见报告。）

fn glb_bytes(json: &str, bin: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let json_bytes = json.as_bytes();
    let json_pad = (4 - json_bytes.len() % 4) % 4;
    let bin_pad = (4 - bin.len() % 4) % 4;
    let total = 12 + 8 + json_bytes.len() + json_pad + 8 + bin.len() + bin_pad;

    out.extend_from_slice(&0x4654_6C67u32.to_le_bytes()); // magic glTF
    out.extend_from_slice(&2u32.to_le_bytes()); // version
    out.extend_from_slice(&(total as u32).to_le_bytes());

    out.extend_from_slice(&((json_bytes.len() + json_pad) as u32).to_le_bytes());
    out.extend_from_slice(&0x4E4F_534Au32.to_le_bytes()); // JSON
    out.extend_from_slice(json_bytes);
    out.extend(std::iter::repeat(b' ').take(json_pad));

    if !bin.is_empty() {
        out.extend_from_slice(&((bin.len() + bin_pad) as u32).to_le_bytes());
        out.extend_from_slice(&0x004E_4942u32.to_le_bytes()); // BIN
        out.extend_from_slice(bin);
        out.extend(std::iter::repeat(0u8).take(bin_pad));
    }
    out
}

/// 构造一个声明 KHR_draco 扩展、但压缩数据为给定字节的最小 GLB。
fn draco_glb(json_extra: &str, bin: &[u8]) -> Vec<u8> {
    let json = format!(
        r#"{{
          "asset": {{"version": "2.0", "generator": "draco-probe"}},
          "extensionsRequired": ["KHR_draco_mesh_compression"],
          "extensionsUsed": ["KHR_draco_mesh_compression"],
          "scene": 0,
          "scenes": [{{"nodes": [0]}}],
          "nodes": [{{"mesh": 0}}],
          "meshes": [{{
            "primitives": [{{
              "attributes": {{"POSITION": 0}},
              "indices": 1,
              "mode": 4,
              "extensions": {{
                "KHR_draco_mesh_compression": {{
                  "bufferView": 0,
                  "attributes": {{"POSITION": 0}}{json_extra}
                }}
              }}
            }}]
          }}],
          "accessors": [
            {{"componentType": 5126, "count": 3, "type": "VEC3"}},
            {{"componentType": 5123, "count": 3, "type": "SCALAR"}}
          ],
          "bufferViews": [
            {{"buffer": 0, "byteOffset": 0, "byteLength": {bin_len}}}
          ],
          "buffers": [{{"byteLength": {bin_len}}}]
        }}"#,
        bin_len = bin.len()
    );
    glb_bytes(&json, bin)
}

#[test]
fn malformed_draco_payload_fails_with_decode_error() {
    // 全零“Draco 位流”：magic 不是 DRACO，解码器必须报错；错误要点名扩展与
    // “解码失败”，不能落到 accessor 解析的误导性“无 bufferView”文案。
    let bytes = draco_glb("", &[0u8; 64]);

    let err = becf_assets::load_glb_full(&bytes)
        .expect_err("损坏的 Draco 位流必须显式失败，不能静默产出空网格");
    let msg = format!("{err}");
    eprintln!("[draco-probe] 损坏位流错误文案：{msg}");

    assert!(
        msg.contains("KHR_draco_mesh_compression") && msg.contains("解码失败"),
        "报错应点名 Draco 扩展并说明解码失败，实际：{msg}"
    );
}

#[test]
fn draco_extension_without_buffer_view_is_rejected() {
    // 扩展结构缺 bufferView：属于“缺扩展字段”，必须给出可读结构错误。
    let json = r#"{
      "asset": {"version": "2.0"},
      "extensionsRequired": ["KHR_draco_mesh_compression"],
      "scene": 0,
      "scenes": [{"nodes": [0]}],
      "nodes": [{"mesh": 0}],
      "meshes": [{
        "primitives": [{
          "attributes": {"POSITION": 0},
          "mode": 4,
          "extensions": {"KHR_draco_mesh_compression": {"attributes": {"POSITION": 0}}}
        }]
      }],
      "accessors": [
        {"componentType": 5126, "count": 3, "type": "VEC3"}
      ],
      "bufferViews": [{"buffer": 0, "byteLength": 36}],
      "buffers": [{"byteLength": 36}]
    }"#;
    let bytes = glb_bytes(json, &[0u8; 36]);
    let err = becf_assets::load_glb_full(&bytes)
        .expect_err("缺 bufferView 的 Draco 扩展必须报错");
    let msg = format!("{err}");
    eprintln!("[draco-probe] 缺 bufferView 错误文案：{msg}");
    assert!(
        msg.contains("bufferView"),
        "错误应点名缺失的 bufferView，实际：{msg}"
    );
}

#[test]
fn plain_triangle_glb_still_loads() {
    // 对照：未压缩的最小三角 GLB 必须正常解析（证明上面的失败是 Draco 路径，
    // 而不是构造的 GLB 整体非法）。
    let json = r#"{
      "asset": {"version": "2.0"},
      "scene": 0,
      "scenes": [{"nodes": [0]}],
      "nodes": [{"mesh": 0}],
      "meshes": [{"primitives": [{"attributes": {"POSITION": 0}, "mode": 4}]}],
      "accessors": [
        {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
         "min": [0,0,0], "max": [1,1,1]}
      ],
      "bufferViews": [{"buffer": 0, "byteOffset": 0, "byteLength": 36}],
      "buffers": [{"byteLength": 36}]
    }"#;
    let mut bin = Vec::new();
    for v in [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bin.extend_from_slice(&v.to_le_bytes());
    }
    let bytes = glb_bytes(json, &bin);
    let import = becf_assets::load_glb_full(&bytes).expect("普通 GLB 应解析成功");
    assert_eq!(import.meshes.len(), 1);
    assert_eq!(import.meshes[0].positions.len(), 3);
}

/// meshopt（EXT_meshopt_compression）解码接入后的口径（第五轮）：
/// 无回退但位流损坏（全零，非合法 meshopt 流）时必须显式报“解码失败”，
/// 不得把压缩字节当顶点读；带未压缩回退（bufferView 仍有 buffer）时按回退
/// 数据照常解析。合法压缩流的端到端解码见 meshopt_probe.rs。
#[test]
fn meshopt_corrupt_stream_errors_and_fallback_decodes() {
    let mut bin = Vec::new();
    for v in [0.0f32, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0] {
        bin.extend_from_slice(&v.to_le_bytes());
    }
    let base = |view: &str, buffers: &str| {
        format!(
            r#"{{
              "asset": {{"version": "2.0"}},
              "extensionsUsed": ["EXT_meshopt_compression"],
              "scene": 0,
              "scenes": [{{"nodes": [0]}}],
              "nodes": [{{"mesh": 0}}],
              "meshes": [{{"primitives": [{{"attributes": {{"POSITION": 0}}, "mode": 4}}]}}],
              "accessors": [{{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3",
                "min": [0,0,0], "max": [1,1,1]}}],
              "bufferViews": [{view}],
              "buffers": [{buffers}]
            }}"#
        )
    };
    let ext = r#""extensions": {"EXT_meshopt_compression": {"buffer": 0, "byteOffset": 0, "byteLength": 36, "byteStride": 12, "count": 3, "mode": "ATTRIBUTES", "filter": "NONE"}}"#;

    // 无回退（bufferView 没有 buffer 字段）且位流是未压缩浮点字节：
    // meshopt 解码器必须拒绝并点名扩展/解码失败，不能静默读出乱码顶点。
    let json = base(&format!(r#"{{"byteLength": 36, {ext}}}"#), r#"{"byteLength": 36}"#);
    let err = becf_assets::load_glb_full(&glb_bytes(&json, &bin))
        .expect_err("损坏的 meshopt 位流必须报错");
    let msg = err.to_string();
    assert!(
        msg.contains("EXT_meshopt_compression") && msg.contains("解码失败"),
        "错误必须点名扩展与解码失败，实际：{msg}"
    );

    // 带回退（bufferView 仍有 buffer）：按回退数据解析出 3 个顶点。
    let json_ok = base(
        &format!(r#"{{"buffer": 0, "byteOffset": 0, "byteLength": 36, {ext}}}"#),
        r#"{"byteLength": 36}"#,
    );
    let import = becf_assets::load_glb_full(&glb_bytes(&json_ok, &bin))
        .expect("有未压缩回退的 bufferView 应照常解析回退数据");
    assert_eq!(import.meshes.len(), 1);
    assert_eq!(import.meshes[0].positions.len(), 3);
}

/// Khronos Box/glTF-Draco 的真实 Draco 位流（Box.bin 前 118B；bufferView
/// byteLength=118，原 buffer 120B 尾部 2B 为对齐填充）。
/// 来源 URL 见模块文档；SHA256 见 docs/reports/draco-20261216.md。
const BOX_DRACO_BIN: [u8; 118] = [
    0x44, 0x52, 0x41, 0x43, 0x4f, 0x02, 0x02, 0x01, 0x01, 0x00, 0x00, 0x00, 0x08, 0x0c, 0x01,
    0x0b, 0x00, 0x00, 0x03, 0x5f, 0x5b, 0x0a, 0x01, 0x01, 0x10, 0x55, 0x04, 0x5c, 0xe3, 0x8d,
    0x46, 0x02, 0xff, 0x00, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x09, 0x03, 0x00, 0x01, 0x02,
    0x01, 0x01, 0x09, 0x03, 0x00, 0x00, 0x03, 0x01, 0x01, 0x01, 0x00, 0x03, 0x03, 0x01, 0x30,
    0x01, 0x10, 0x03, 0x00, 0x24, 0x96, 0x13, 0x0a, 0x24, 0x04, 0x00, 0x00, 0x00, 0x00, 0xff,
    0x07, 0x00, 0x00, 0x00, 0x00, 0x00, 0xbf, 0x00, 0x00, 0x00, 0xbf, 0x00, 0x00, 0x00, 0xbf,
    0x00, 0x00, 0x80, 0x3f, 0x0b, 0x06, 0x03, 0x01, 0x01, 0x01, 0x01, 0x01, 0x40, 0x01, 0x00,
    0xff, 0x00, 0x00, 0x00, 0x7f, 0x00, 0x00, 0x00, 0xff, 0x02, 0xa1, 0x41, 0x08,
];

#[test]
fn real_draco_box_decodes_vertices_and_indices() {
    // 结构对齐真实 Box.gltf：indices/NORMAL/POSITION 三个 accessor 均无
    // bufferView，压缩数据在扩展 bufferView；属性映射 NORMAL->uid0、
    // POSITION->uid1。节点用单位变换（原样本的旋转矩阵不影响顶点数断言）。
    let json = r#"{
      "asset": {"version": "2.0", "generator": "COLLADA2GLTF"},
      "extensionsRequired": ["KHR_draco_mesh_compression"],
      "extensionsUsed": ["KHR_draco_mesh_compression"],
      "scene": 0,
      "scenes": [{"nodes": [0]}],
      "nodes": [{"mesh": 0}],
      "meshes": [{
        "name": "Mesh",
        "primitives": [{
          "attributes": {"NORMAL": 1, "POSITION": 2},
          "indices": 0,
          "mode": 4,
          "material": 0,
          "extensions": {
            "KHR_draco_mesh_compression": {
              "bufferView": 0,
              "attributes": {"NORMAL": 0, "POSITION": 1}
            }
          }
        }]
      }],
      "materials": [{
        "name": "Red",
        "pbrMetallicRoughness": {"baseColorFactor": [0.8, 0, 0, 1], "metallicFactor": 0, "roughnessFactor": 1}
      }],
      "accessors": [
        {"componentType": 5123, "count": 36, "type": "SCALAR", "min": [0], "max": [23]},
        {"componentType": 5126, "count": 24, "type": "VEC3"},
        {"componentType": 5126, "count": 24, "type": "VEC3"}
      ],
      "bufferViews": [
        {"buffer": 0, "byteOffset": 0, "byteLength": 118}
      ],
      "buffers": [{"byteLength": 118}]
    }"#;
    let bytes = glb_bytes(json, &BOX_DRACO_BIN);

    let import = becf_assets::load_glb_full(&bytes)
        .expect("真实 Draco Box 必须解码成功");
    assert_eq!(import.meshes.len(), 1, "应只有一个网格");
    let m = &import.meshes[0];

    // 24 个顶点（6 面 × 4 角，法线不共享）、36 个索引、12 个三角。
    assert_eq!(m.positions.len(), 24, "POSITION 顶点数应为 24");
    assert_eq!(m.indices.len(), 36, "索引数应为 36");
    assert_eq!(m.triangle_count(), 12, "三角数应为 12");
    assert!(
        m.indices.iter().all(|&i| (i as usize) < m.positions.len()),
        "所有索引必须落在顶点范围内"
    );

    // 解码出的位置是单位立方体的 8 个角点（±0.5）；Draco 量化反量化允许小误差。
    for p in &m.positions {
        for c in 0..3 {
            assert!(
                (p[c].abs() - 0.5).abs() < 1e-3,
                "顶点坐标应在 ±0.5 附近，实际 {p:?}"
            );
        }
    }

    // NORMAL 随 Draco 解码（24 个）；无 UV 时导入器补零，数量必须对齐。
    assert_eq!(m.normals.len(), 24);
    assert_eq!(m.uvs.len(), 24);
    assert_eq!(m.material, "Red");

    // 统计信息应反映解码后的几何。
    assert_eq!(import.stats.vertex_count, 24);
    assert_eq!(import.stats.triangle_count, 12);
}

/// Khronos `RiggedSimple/glTF-Draco` 真实带骨骼 Draco 样本（gltf+bin 合成 GLB）。
///
/// 来源：
/// https://cdn.jsdelivr.net/gh/KhronosGroup/glTF-Sample-Models@master/2.0/RiggedSimple/glTF-Draco/RiggedSimple.gltf
/// https://cdn.jsdelivr.net/gh/KhronosGroup/glTF-Sample-Models@master/2.0/RiggedSimple/glTF-Draco/RiggedSimple0.bin
/// （本机 raw.githubusercontent 连接重置，经 fastly.jsdelivr.net 下载；两文件合成 GLB 后内联进仓库。）
/// SHA256：RiggedSimple.gltf `EF345D43…`、RiggedSimple0.bin `C0196C3E…`、
/// 合成 GLB `346C2254C4ADB2C50759D208462DA983EE0ED98F488E378BE415C6B616A08BAE`。
const RIGGED_SIMPLE_DRACO_GLB: &[u8] = include_bytes!("data/riggedsimple_draco.glb");

#[test]
fn real_draco_skinned_sample_decodes_joints_and_weights() {
    // 第三轮收口：Draco 压缩的 JOINTS_0（u16，unique id 0）+ WEIGHTS_0（float×4，unique id 3）
    // 的端到端验证。原 Round2 只覆盖 POSITION/NORMAL/UV，骨骼属性未用真实样本验证过。
    let import = becf_assets::load_glb_full(RIGGED_SIMPLE_DRACO_GLB)
        .expect("真实带骨骼 Draco 样本必须解码成功");
    assert_eq!(import.meshes.len(), 1, "RiggedSimple 应只有 1 个网格");
    let m = &import.meshes[0];
    eprintln!(
        "[draco-skin] verts={} indices={} tris={} skins(per-vertex)={} skinInfo={:?}",
        m.positions.len(),
        m.indices.len(),
        m.triangle_count(),
        m.skins.len(),
        import.skins
    );
    assert_eq!(m.positions.len(), 160, "POSITION 顶点数应为 160");
    assert_eq!(m.indices.len(), 564, "索引数应为 564");
    assert_eq!(m.triangle_count(), 188, "三角数应为 188");
    assert!(
        m.indices.iter().all(|&i| (i as usize) < m.positions.len()),
        "所有索引必须落在顶点范围内"
    );

    // 每顶点 4 骨骼索引 + 4 权重必须与顶点数对齐（Draco 解码得到，不是补零默认）。
    assert_eq!(m.skins.len(), m.positions.len(), "JOINTS_0/WEIGHTS_0 必须每顶点一份");
    for (vi, sw) in m.skins.iter().enumerate() {
        for &j in &sw.joints {
            assert!(j < 2, "顶点 {vi} 的关节索引 {j} 超出 skin.joints=2");
        }
        let sum: f32 = sw.weights.iter().sum();
        assert!(
            (sum - 1.0).abs() < 0.05,
            "顶点 {vi} 权重和应≈1（归一化/反量化正确），实际 {sum}：{:?}",
            sw.weights
        );
        assert!(
            sw.weights.iter().all(|w| w.is_finite() && *w > -0.02),
            "顶点 {vi} 权重不应为负数/NaN：{:?}",
            sw.weights
        );
    }
    // 真实分配：既不是全 0 也不是全同一关节（证明解码出的是样本权重而不是默认值）。
    let j0 = m.skins.iter().filter(|s| s.joints[0] == 0).count();
    let j1 = m.skins.iter().filter(|s| s.joints[0] == 1).count();
    eprintln!("[draco-skin] 主关节分布 joint0={j0} joint1={j1}");
    assert!(j0 > 0 && j1 > 0, "样本应同时包含两根骨骼的权重，实际 joint0={j0} joint1={j1}");

    // skins 元数据（glTF skin 描述）也必须解析出来。
    assert_eq!(import.skins.len(), 1, "RiggedSimple 应有 1 个 skin");
    assert_eq!(import.skins[0].joint_count, 2, "skin 应有 2 个关节");
    assert!(
        import.skins[0].has_inverse_bind_matrices,
        "skin 应声明 inverseBindMatrices"
    );

    // 骨骼层级（parse_glb_rig）走同一 GLB，Draco 扩展不应阻碍 Rig 解析。
    let rig = becf_assets::parse_glb_rig(RIGGED_SIMPLE_DRACO_GLB)
        .expect("带骨骼 Draco GLB 的 Rig 必须解析成功");
    assert_eq!(rig.joints.len(), 2, "Rig 应有 2 个关节");
    eprintln!(
        "[draco-skin] rig joints: {:?}",
        rig.joints
            .iter()
            .map(|j| (j.name.clone(), j.parent))
            .collect::<Vec<_>>()
    );
    assert_eq!(rig.joints.iter().filter(|j| j.parent < 0).count(), 1, "应恰好 1 个根关节");
}
