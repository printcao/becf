//! 3D 资产线（2026-12-16）：Draco 压缩 GLB 的真实报错口径。
//!
//! 仓库没有 Draco 解码器（全仓 grep 无 draco 依赖/解码分支），这里构造一个
//! 声明 `KHR_draco_mesh_compression` 的最小 GLB（POSITION accessor 无 bufferView，
//! 压缩数据放在扩展 bufferView），用公开入口 `load_glb_full` 实测失败文案。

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

#[test]
fn draco_required_extension_is_rejected_without_decoder() {
    // 真实 Draco GLB 的典型结构：extensionsRequired 声明，POSITION accessor
    // 不挂 bufferView（数据在 KHR_draco 扩展的 bufferView 里）。
    let json = r#"{
      "asset": {"version": "2.0", "generator": "draco-probe"},
      "extensionsRequired": ["KHR_draco_mesh_compression"],
      "extensionsUsed": ["KHR_draco_mesh_compression"],
      "scene": 0,
      "scenes": [{"nodes": [0]}],
      "nodes": [{"mesh": 0}],
      "meshes": [{
        "primitives": [{
          "attributes": {"POSITION": 0},
          "indices": 1,
          "mode": 4,
          "extensions": {
            "KHR_draco_mesh_compression": {
              "bufferView": 0,
              "attributes": {"POSITION": 0}
            }
          }
        }]
      }],
      "accessors": [
        {"componentType": 5126, "count": 3, "type": "VEC3", "min": [0,0,0], "max": [1,1,1]},
        {"componentType": 5123, "count": 3, "type": "SCALAR"}
      ],
      "bufferViews": [
        {"buffer": 0, "byteOffset": 0, "byteLength": 64}
      ],
      "buffers": [{"byteLength": 64}]
    }"#;
    let bytes = glb_bytes(json, &[0u8; 64]);

    let err = becf_assets::load_glb_full(&bytes)
        .expect_err("Draco 压缩 GLB 必须显式失败，不能静默产出空网格");
    let msg = format!("{err}");
    eprintln!("[draco-probe] load_glb_full 错误文案：{msg}");

    // 2026-12-16 起：入口显式识别 KHR_draco_mesh_compression 并给出可操作文案，
    // 不再落到 accessor 解析处误导成“sparse 不支持”。
    assert!(
        msg.contains("KHR_draco_mesh_compression") && msg.contains("Draco"),
        "报错应明确点名 Draco 解码器缺失，实际：{msg}"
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
