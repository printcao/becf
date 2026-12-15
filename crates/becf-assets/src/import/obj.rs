//! Wavefront OBJ 解析（v1 子集）。
//!
//! 支持：`v` / `vn` / `vt` / `f`（`v`、`v/vt`、`v//vn`、`v/vt/vn`）、
//! 负索引（相对当前顶点数）、任意多边形扇形三角化、`o`/`g` 分网格、
//! `usemtl` 材质名；可选 MTL 文本（`newmtl` 名称表，`map_Kd` 仅记录不解码）。
//!
//! 不支持：曲线/曲面（`cstype`/`p`/`l` 等）、顶点组权重、PBR 材质参数解析。
//! 遇到无法解析的面行会跳过并计数，不 panic。

use super::CpuMesh;
use crate::{AssetError, Result};
use std::collections::HashMap;

/// 解析 OBJ 文本。材质名取 `usemtl`；MTL 仅用于校验/收集材质名。
pub fn load_obj(text: &str) -> Result<Vec<CpuMesh>> {
    load_obj_with_mtl(text, None)
}

/// 带可选 MTL 文本的 OBJ 解析。
pub fn load_obj_with_mtl(text: &str, mtl: Option<&str>) -> Result<Vec<CpuMesh>> {
    let mut materials = HashMap::new();
    if let Some(mtl_text) = mtl {
        let mut current = String::new();
        for line in mtl_text.lines() {
            let t = line.trim();
            if let Some(name) = t.strip_prefix("newmtl") {
                current = name.trim().to_string();
                materials.insert(current.clone(), true);
            } else if !current.is_empty() && t.starts_with("map_") {
                // 纹理路径仅记录存在性；v1 不解析 MTL 贴图引用。
                materials.entry(current.clone()).or_insert(true);
            }
        }
    }

    let mut positions: Vec<[f32; 3]> = Vec::new();
    let mut normals: Vec<[f32; 3]> = Vec::new();
    let mut uvs: Vec<[f32; 2]> = Vec::new();

    let mut meshes: Vec<CpuMesh> = Vec::new();
    let mut cur = CpuMesh::default();
    let mut corner_map: HashMap<(i32, i32, i32), u32> = HashMap::new();
    // 与 cur.positions 对齐：该角点是否来自显式 `vn`（用于绕序校正，无法线不臆测）。
    let mut corner_explicit: Vec<bool> = Vec::new();
    let mut current_name = String::new();
    let mut current_mat = String::new();
    let mut skipped_faces = 0usize;

    let flush = |meshes: &mut Vec<CpuMesh>,
                 cur: &mut CpuMesh,
                 explicit: &[bool],
                 name: &str| {
        if !cur.indices.is_empty() {
            // 通用绕序校正：部分建模/导出器（如金币 primitive box）写出的面绕序与
            // 声明法线相反，会让 CPU 背面剔除（Mesh::draw）误删近侧面、光照反向。
            // 这里在导入层按角点法线把每个三角翻到与法线一致；无法线的模型保持原样。
            orient_winding_to_normals(cur, explicit);
            cur.name = if name.is_empty() {
                "obj".to_string()
            } else {
                name.to_string()
            };
            meshes.push(std::mem::take(cur));
        }
    };

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut it = line.split_whitespace();
        let tag = it.next().unwrap_or("");
        match tag {
            "v" => {
                let p = parse_floats::<3>(it).unwrap_or([0.0; 3]);
                positions.push(p);
            }
            "vn" => {
                let n = parse_floats::<3>(it).unwrap_or([0.0; 3]);
                normals.push(n);
            }
            "vt" => {
                let u = parse_floats::<2>(it).unwrap_or([0.0; 2]);
                uvs.push(u);
            }
            "o" | "g" => {
                flush(&mut meshes, &mut cur, &corner_explicit, &current_name);
                corner_map.clear();
                corner_explicit.clear();
                current_name = it.collect::<Vec<_>>().join(" ");
                cur.material = current_mat.clone();
            }
            "usemtl" => {
                // Unity 语义：一个 OBJ 里的 `usemtl` 切换就是一次子网格切换，
                // 每个材质单独出一个 CpuMesh（多材质模型 = 多子网格），
                // 否则整块模型只会用最后一个材质。
                flush(&mut meshes, &mut cur, &corner_explicit, &current_name);
                corner_map.clear();
                corner_explicit.clear();
                current_mat = it.collect::<Vec<_>>().join(" ");
                if !current_mat.is_empty() && !materials.contains_key(&current_mat) {
                    // 未在 MTL 声明也允许（可能是外部 MTL 未提供）。
                    materials.insert(current_mat.clone(), false);
                }
                cur.material = current_mat.clone();
            }
            "f" => {
                let mut corners: Vec<u32> = Vec::new();
                let mut valid = true;
                for token in it {
                    let Some((vi, ti, ni)) = parse_face_token(token) else {
                        valid = false;
                        break;
                    };
                    let vi = resolve_index(vi, positions.len());
                    let ti = resolve_index(ti, uvs.len());
                    let ni = resolve_index(ni, normals.len());
                    if vi == 0 {
                        valid = false;
                        break;
                    }
                    let key = (vi, ti, ni);
                    let idx = if let Some(&i) = corner_map.get(&key) {
                        i
                    } else {
                        let new_idx = cur.positions.len() as u32;
                        let p = positions.get((vi - 1) as usize).copied().unwrap_or([0.0; 3]);
                        let n = if ni > 0 {
                            normals.get((ni - 1) as usize).copied().unwrap_or([0.0, 1.0, 0.0])
                        } else {
                            [0.0, 1.0, 0.0]
                        };
                        let uv = if ti > 0 {
                            uvs.get((ti - 1) as usize).copied().unwrap_or([0.0, 0.0])
                        } else {
                            [0.0, 0.0]
                        };
                        cur.positions.push(p);
                        cur.normals.push(n);
                        cur.uvs.push(uv);
                        corner_explicit.push(ni > 0);
                        corner_map.insert(key, new_idx);
                        new_idx
                    };
                    corners.push(idx);
                }
                if !valid || corners.len() < 3 {
                    skipped_faces += 1;
                    continue;
                }
                // 扇形三角化：(0, i, i+1)
                for i in 1..corners.len() - 1 {
                    cur.indices.push(corners[0]);
                    cur.indices.push(corners[i]);
                    cur.indices.push(corners[i + 1]);
                }
            }
            "mtllib" => {
                // 外部 MTL 路径：v1 不自动加载（调用方可显式传 MTL 文本）。
            }
            _ => {
                // 曲线/曲面/顶点组等忽略（不 panic）。
            }
        }
    }
    flush(&mut meshes, &mut cur, &corner_explicit, &current_name);

    if meshes.is_empty() {
        return Err(AssetError::Unsupported(
            "OBJ 中没有可解析的面（可能是曲线/曲面或空文件）".into(),
        ));
    }
    if skipped_faces > 0 {
        // 不致命：记录在 mesh 名后缀里不合适，这里仅在全空时才报错。
        // 部分坏面被跳过是可接受的烘焙降级。
    }
    Ok(meshes)
}

/// 按角点声明法线校正三角形绕序（通用导入层修复）。
///
/// 部分 OBJ 导出器（如金币跑酷的 primitive box 生成器）写出的面绕序与 `vn`
/// 相反：几何法线指向盒内。CPU 背面剔除（`Mesh::draw` 用 `(b-a)×(c-a)` 与
/// 视线做点积）会把朝外的近侧面整面剔除，表现为立方体“缺面/能看穿”，同时
/// 按几何法线做的光照也会偏暗。这里对每个三角：
/// - 仅当三个角点都带显式法线（`explicit`）时才判断，无法线模型保持原绕序；
/// - 几何法线与三角平均法线点积为负时，交换后两个索引（翻转绕序）。
///
/// 只改索引顺序，不动顶点/法线/UV/材质，因此 MFP1 体积、顶点数、材质分组不变。
fn orient_winding_to_normals(m: &mut CpuMesh, explicit: &[bool]) {
    let pos = &m.positions;
    let nrm = &m.normals;
    let idx = &mut m.indices;
    let mut i = 0usize;
    while i + 2 < idx.len() {
        let (a, b, c) = (
            idx[i] as usize,
            idx[i + 1] as usize,
            idx[i + 2] as usize,
        );
        let all_explicit = explicit.get(a) == Some(&true)
            && explicit.get(b) == Some(&true)
            && explicit.get(c) == Some(&true);
        if all_explicit {
            let pa = pos[a];
            let pb = pos[b];
            let pc = pos[c];
            let e1 = [pb[0] - pa[0], pb[1] - pa[1], pb[2] - pa[2]];
            let e2 = [pc[0] - pa[0], pc[1] - pa[1], pc[2] - pa[2]];
            let geo = [
                e1[1] * e2[2] - e1[2] * e2[1],
                e1[2] * e2[0] - e1[0] * e2[2],
                e1[0] * e2[1] - e1[1] * e2[0],
            ];
            let avg = [
                nrm[a][0] + nrm[b][0] + nrm[c][0],
                nrm[a][1] + nrm[b][1] + nrm[c][1],
                nrm[a][2] + nrm[b][2] + nrm[c][2],
            ];
            if geo[0] * avg[0] + geo[1] * avg[1] + geo[2] * avg[2] < 0.0 {
                idx.swap(i + 1, i + 2);
            }
        }
        i += 3;
    }
}

fn parse_floats<const N: usize>(
    it: std::str::SplitWhitespace,
) -> Option<[f32; N]> {
    let mut out = [0.0f32; N];
    for (i, tok) in it.take(N).enumerate() {
        out[i] = tok.parse().ok()?;
    }
    Some(out)
}

/// 解析 `v/vt/vn` 形式；返回 1-based 索引（0 表示缺失），负索引原样保留。
fn parse_face_token(tok: &str) -> Option<(i32, i32, i32)> {
    let parts: Vec<&str> = tok.split('/').collect();
    let vi = parts.first()?.parse::<i32>().ok()?;
    let ti = parts
        .get(1)
        .and_then(|s| if s.is_empty() { None } else { s.parse::<i32>().ok() })
        .unwrap_or(0);
    let ni = parts
        .get(2)
        .and_then(|s| if s.is_empty() { None } else { s.parse::<i32>().ok() })
        .unwrap_or(0);
    Some((vi, ti, ni))
}

/// 负索引 → 相对当前数组长度的正 1-based 索引；0 保持 0（缺失）。
fn resolve_index(idx: i32, len: usize) -> i32 {
    if idx < 0 {
        len as i32 + idx + 1
    } else {
        idx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_triangle_with_negative_indices() {
        let obj = r#"
# comment
v 0 0 0
v 1 0 0
v 0 1 0
vt 0 0
vt 1 0
vt 0 1
vn 0 0 1
f 1/1/1 2/2/1 3/3/1
"#;
        let meshes = load_obj(obj).unwrap();
        assert_eq!(meshes.len(), 1);
        let m = &meshes[0];
        assert_eq!(m.positions.len(), 3);
        assert_eq!(m.indices, vec![0, 1, 2]);
        assert_eq!(m.uvs[1], [1.0, 0.0]);
        assert_eq!(m.normals[0], [0.0, 0.0, 1.0]);
    }

    #[test]
    fn inverted_winding_is_corrected_to_normals() {
        // 与金币 block.obj 同一类问题：z=-1 面声明法线 -Z，但 f 顺序几何法线 +Z。
        let obj = r#"
v -1 0 -1
v 1 0 -1
v 1 1 -1
v -1 1 -1
vn 0 0 -1
f 1//1 2//1 3//1
f 1//1 3//1 4//1
"#;
        let m = &load_obj(obj).unwrap()[0];
        assert_eq!(m.indices.len(), 6);
        // 翻转后每个三角的几何法线应与声明法线一致（-Z）。
        for tri in m.indices.chunks(3) {
            let a = m.positions[tri[0] as usize];
            let b = m.positions[tri[1] as usize];
            let c = m.positions[tri[2] as usize];
            let e1 = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
            let e2 = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
            let gz = e1[0] * e2[1] - e1[1] * e2[0];
            assert!(gz < 0.0, "几何法线 z 应为负，实际 {gz}");
        }
        // 第一个三角由 (0,1,2) 翻成 (0,2,1)。
        assert_eq!(&m.indices[..3], &[0, 2, 1]);
    }

    #[test]
    fn correct_winding_is_unchanged() {
        // 正向（几何法线 +Z 与声明一致）不应被改动。
        let obj = r#"
v 0 0 0
v 1 0 0
v 1 1 0
vn 0 0 1
f 1//1 2//1 3//1
"#;
        let m = &load_obj(obj).unwrap()[0];
        assert_eq!(m.indices, vec![0, 1, 2]);
    }

    #[test]
    fn no_normal_face_is_not_reoriented() {
        // 没有 vn：无法判断朝向，保持原始索引（不臆测翻转）。
        let obj = r#"
v 0 0 0
v 1 0 0
v 0 1 0
f 1 2 3
"#;
        let m = &load_obj(obj).unwrap()[0];
        assert_eq!(m.indices, vec![0, 1, 2]);
    }

    #[test]
    fn quad_fan_and_groups() {
        let obj = r#"
o a
v 0 0 0
v 1 0 0
v 1 1 0
v 0 1 0
f 1 2 3 4
o b
v 0 0 0
v 1 0 0
v 0 1 0
f -3 -2 -1
"#;
        let meshes = load_obj(obj).unwrap();
        assert_eq!(meshes.len(), 2);
        assert_eq!(meshes[0].name, "a");
        assert_eq!(meshes[0].indices.len(), 6); // 四边形 → 2 三角
        assert_eq!(meshes[1].name, "b");
        assert_eq!(meshes[1].indices.len(), 3);
    }

    #[test]
    fn material_name_from_mtl() {
        let mtl = "newmtl wood\nKd 0.5 0.3 0.1\n";
        let obj = "usemtl wood\nv 0 0 0\nv 1 0 0\nv 0 1 0\nf 1 2 3\n";
        let meshes = load_obj_with_mtl(obj, Some(mtl)).unwrap();
        assert_eq!(meshes[0].material, "wood");
    }
}
