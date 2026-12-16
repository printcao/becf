//! 多组骨骼权重（glTF `JOINTS_n`/`WEIGHTS_n`，n≥1）导入测试。
//!
//! 背景：glTF 2.0 规范允许同一顶点有多组 JOINTS/WEIGHTS（每组最多 4 个影响），
//! 用于超过 4 骨骼影响的模型；`JOINTS_0`/`WEIGHTS_0` 是第一组。历史实现只解析
//! 第 0 组，`JOINTS_1` 等被静默忽略。本文件用手工构造的未压缩 GLB 验证：
//! 1. 第 0 组仍进入 `CpuMesh.skins`（MFP/运行时 ABI 不变）；
//! 2. `JOINTS_1`/`WEIGHTS_1` 进入 `CpuMesh.extra_skin_sets`，组号/顶点顺序/
//!    归一化整数权重都正确；
//! 3. 只有 `JOINTS_1` 没有 `WEIGHTS_1`（违反规范成对要求）时显式报错。
//!
//! Draco 压缩路径：除下面的合成 Draco 样本（`multi_joints_draco.glb`，由
//! draco-core encoder 真实编码）外，`draco_probe.rs` 覆盖单组真实 Draco 骨骼样本。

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

/// 3 顶点三角形的 BIN：
/// POSITION(36) + indices(6, 对齐 2B) + JOINTS_0 u16×4(24) +
/// WEIGHTS_0 f32×4(48) + JOINTS_1 u8×4(12) + WEIGHTS_1 u8×4 normalized(12)。
fn multi_skin_bin() -> Vec<u8> {
    let mut bin = Vec::new();

    // POSITION：3 个顶点。
    for p in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
        for v in p {
            bin.extend_from_slice(&v.to_le_bytes());
        }
    }
    // indices：0,1,2（u16）。
    for i in [0u16, 1, 2] {
        bin.extend_from_slice(&i.to_le_bytes());
    }
    while bin.len() % 4 != 0 {
        bin.push(0);
    }

    // JOINTS_0（u16×4）：v0=[0,1,0,0] v1=[1,0,0,0] v2=全 0。
    for j in [[0u16, 1, 0, 0], [1, 0, 0, 0], [0, 0, 0, 0]] {
        for x in j {
            bin.extend_from_slice(&x.to_le_bytes());
        }
    }
    // WEIGHTS_0（f32×4）。
    for w in [[0.5f32, 0.5, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0], [0.0, 0.0, 0.0, 0.0]] {
        for x in w {
            bin.extend_from_slice(&x.to_le_bytes());
        }
    }
    // JOINTS_1（u8×4）：v0=[2,3,0,0] v1=[3,2,0,0] v2=全 0。
    for j in [[2u8, 3, 0, 0], [3, 2, 0, 0], [0, 0, 0, 0]] {
        bin.extend_from_slice(&j);
    }
    // WEIGHTS_1（u8×4，normalized）：v0=[128,127,0,0]≈[0.502,0.498]，
    // v1=[255,0,0,0]=1.0，v2=全 0。
    for w in [[128u8, 127, 0, 0], [255, 0, 0, 0], [0, 0, 0, 0]] {
        bin.extend_from_slice(&w);
    }

    assert_eq!(bin.len(), 140, "测试布局偏移写死，改动需同步 bufferView");
    bin
}

/// 构造带 JOINTS_0/WEIGHTS_0/JOINTS_1/WEIGHTS_1 的 GLB。
/// `include_weights1=false` 时故意只声明 JOINTS_1（不成对）。
fn multi_skin_glb(include_weights1: bool) -> Vec<u8> {
    let weights1_attr = if include_weights1 {
        r#","WEIGHTS_1": 5"#
    } else {
        ""
    };
    let weights1_accessor = if include_weights1 {
        r#",{"bufferView":5,"componentType":5121,"count":3,"type":"VEC4","normalized":true}"#
    } else {
        ""
    };
    let weights1_view = if include_weights1 {
        r#",{"buffer":0,"byteOffset":128,"byteLength":12,"target":34962}"#
    } else {
        ""
    };

    let json = format!(
        r#"{{
          "asset": {{"version": "2.0", "generator": "multi-skin-test"}},
          "scene": 0,
          "scenes": [{{"nodes": [0]}}],
          "nodes": [{{"mesh": 0}}],
          "meshes": [{{"name": "multi", "primitives": [{{
            "attributes": {{
              "POSITION": 0,
              "JOINTS_0": 2,
              "WEIGHTS_0": 3,
              "JOINTS_1": 4{weights1_attr}
            }},
            "indices": 1,
            "mode": 4
          }}]}}],
          "accessors": [
            {{"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"}},
            {{"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"}},
            {{"bufferView": 2, "componentType": 5123, "count": 3, "type": "VEC4"}},
            {{"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC4"}},
            {{"bufferView": 4, "componentType": 5121, "count": 3, "type": "VEC4"}}{weights1_accessor}
          ],
          "bufferViews": [
            {{"buffer": 0, "byteOffset": 0, "byteLength": 36, "target": 34962}},
            {{"buffer": 0, "byteOffset": 36, "byteLength": 6, "target": 34963}},
            {{"buffer": 0, "byteOffset": 44, "byteLength": 24, "target": 34962}},
            {{"buffer": 0, "byteOffset": 68, "byteLength": 48, "target": 34962}},
            {{"buffer": 0, "byteOffset": 116, "byteLength": 12, "target": 34962}}{weights1_view}
          ],
          "buffers": [{{"byteLength": 140}}]
        }}"#,
        weights1_attr = weights1_attr,
        weights1_accessor = weights1_accessor,
        weights1_view = weights1_view
    );
    glb_bytes(&json, &multi_skin_bin())
}

#[test]
fn joins1_weights1_are_parsed_into_extra_skin_sets() {
    let import = becf_assets::load_glb_full(&multi_skin_glb(true))
        .expect("带两组权重的 GLB 必须解析成功");
    assert_eq!(import.meshes.len(), 1);
    let m = &import.meshes[0];
    assert_eq!(m.positions.len(), 3);
    assert_eq!(m.indices.len(), 3);

    // 第 0 组：保持旧字段与数值。
    assert_eq!(m.skins.len(), 3, "JOINTS_0/WEIGHTS_0 必须每顶点一份");
    assert_eq!(m.skins[0].joints, [0, 1, 0, 0]);
    assert!((m.skins[0].weights[0] - 0.5).abs() < 1e-6);
    assert!((m.skins[0].weights[1] - 0.5).abs() < 1e-6);
    assert_eq!(m.skins[1].joints, [1, 0, 0, 0]);
    assert!((m.skins[1].weights[0] - 1.0).abs() < 1e-6);

    // 第 1 组：进入 extra_skin_sets，组号正确、顺序与顶点对齐。
    assert_eq!(m.extra_skin_sets.len(), 1, "应解析出 1 个额外权重组");
    let set1 = &m.extra_skin_sets[0];
    assert_eq!(set1.set_index, 1);
    assert_eq!(set1.weights.len(), 3);
    assert_eq!(set1.weights[0].joints, [2, 3, 0, 0]);
    assert_eq!(set1.weights[1].joints, [3, 2, 0, 0]);
    assert_eq!(set1.weights[2].joints, [0, 0, 0, 0]);

    // normalized u8 权重必须按 255 缩放（不是把 128 当 128.0）。
    let w0 = set1.weights[0].weights;
    assert!((w0[0] - 128.0 / 255.0).abs() < 1e-6, "w0={w0:?}");
    assert!((w0[1] - 127.0 / 255.0).abs() < 1e-6, "w0={w0:?}");
    assert!((set1.weights[1].weights[0] - 1.0).abs() < 1e-6);
    assert!(set1.weights[2].weights.iter().all(|&w| w == 0.0));
}

#[test]
fn joins1_without_weights1_is_rejected() {
    // 违反 glTF 成对要求：JOINTS_1 存在但 WEIGHTS_1 缺失。
    let err = becf_assets::load_glb_full(&multi_skin_glb(false))
        .expect_err("不成对的 JOINTS_1 必须显式报错，不能静默丢弃");
    let msg = err.to_string();
    assert!(
        msg.contains("WEIGHTS_1") && msg.contains("JOINTS_1"),
        "错误应点名缺失的 WEIGHTS_1，实际：{msg}"
    );
}

#[test]
fn no_extra_sets_when_only_joins0() {
    // 回归：只有第 0 组时 extra_skin_sets 为空（旧行为不变）。
    let json = r#"{
      "asset": {"version": "2.0"},
      "scene": 0,
      "scenes": [{"nodes": [0]}],
      "nodes": [{"mesh": 0}],
      "meshes": [{"primitives": [{
        "attributes": {"POSITION": 0, "JOINTS_0": 2, "WEIGHTS_0": 3},
        "indices": 1, "mode": 4
      }]}],
      "accessors": [
        {"bufferView": 0, "componentType": 5126, "count": 3, "type": "VEC3"},
        {"bufferView": 1, "componentType": 5123, "count": 3, "type": "SCALAR"},
        {"bufferView": 2, "componentType": 5123, "count": 3, "type": "VEC4"},
        {"bufferView": 3, "componentType": 5126, "count": 3, "type": "VEC4"}
      ],
      "bufferViews": [
        {"buffer": 0, "byteOffset": 0, "byteLength": 36},
        {"buffer": 0, "byteOffset": 36, "byteLength": 6},
        {"buffer": 0, "byteOffset": 44, "byteLength": 24},
        {"buffer": 0, "byteOffset": 68, "byteLength": 48}
      ],
      "buffers": [{"byteLength": 116}]
    }"#;
    // 复用 multi_skin_bin 的前 116B（POSITION+idx+JOINTS0+WEIGHTS0）。
    let bin: Vec<u8> = multi_skin_bin().into_iter().take(116).collect();
    let import = becf_assets::load_glb_full(&glb_bytes(json, &bin)).unwrap();
    let m = &import.meshes[0];
    assert_eq!(m.skins.len(), 3);
    assert!(m.extra_skin_sets.is_empty());
}

/// 由 draco-core encoder 真实编码的 3 顶点 Draco 位流（223B），
/// 扩展 attributes 映射：POSITION=0、JOINTS_0=1、WEIGHTS_0=2、JOINTS_1=3、
/// WEIGHTS_1=4。WEIGHTS 为 normalized u8（解码需 /255），JOINTS_1 为 u8。
/// SHA256 见 docs/reports/draco-20261216.md §10。
const MULTI_JOINTS_DRACO_GLB: &[u8] =
    include_bytes!("data/multi_joints_draco.glb");

#[test]
fn synthesized_draco_multi_joint_sets_decode() {
    let import = becf_assets::load_glb_full(MULTI_JOINTS_DRACO_GLB)
        .expect("含 JOINTS_1/WEIGHTS_1 的合成 Draco GLB 必须解码成功");
    assert_eq!(import.meshes.len(), 1);
    let m = &import.meshes[0];
    assert_eq!(m.positions.len(), 3);
    assert_eq!(m.indices.len(), 3);

    // 第 0 组（Draco unique id 1/2）。
    assert_eq!(m.skins.len(), 3);
    assert_eq!(m.skins[0].joints, [0, 1, 0, 0]);
    assert!((m.skins[0].weights[0] - 128.0 / 255.0).abs() < 1e-5);
    assert!((m.skins[0].weights[1] - 127.0 / 255.0).abs() < 1e-5);
    assert_eq!(m.skins[1].joints, [1, 0, 0, 0]);
    assert!((m.skins[1].weights[0] - 1.0).abs() < 1e-5);
    assert_eq!(m.skins[2].joints, [0, 0, 0, 0]);

    // 第 1 组（Draco unique id 3/4）：证明 Draco 路径也按语义名取到了第二组。
    assert_eq!(m.extra_skin_sets.len(), 1);
    let set1 = &m.extra_skin_sets[0];
    assert_eq!(set1.set_index, 1);
    assert_eq!(set1.weights.len(), 3);
    assert_eq!(set1.weights[0].joints, [2, 3, 0, 0]);
    assert!((set1.weights[0].weights[0] - 1.0).abs() < 1e-5);
    assert_eq!(set1.weights[1].joints, [3, 2, 0, 0]);
    assert!((set1.weights[1].weights[0] - 128.0 / 255.0).abs() < 1e-5);
    assert!((set1.weights[1].weights[1] - 127.0 / 255.0).abs() < 1e-5);
    assert_eq!(set1.weights[2].joints, [0, 0, 0, 0]);
    assert!(set1.weights[2].weights.iter().all(|&w| w == 0.0));
}
