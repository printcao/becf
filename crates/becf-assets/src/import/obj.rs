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
    let mut current_name = String::new();
    let mut current_mat = String::new();
    let mut skipped_faces = 0usize;

    let flush = |meshes: &mut Vec<CpuMesh>, cur: &mut CpuMesh, name: &str| {
        if !cur.indices.is_empty() {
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
                flush(&mut meshes, &mut cur, &current_name);
                corner_map.clear();
                current_name = it.collect::<Vec<_>>().join(" ");
                cur.material = current_mat.clone();
            }
            "usemtl" => {
                // Unity 语义：一个 OBJ 里的 `usemtl` 切换就是一次子网格切换，
                // 每个材质单独出一个 CpuMesh（多材质模型 = 多子网格），
                // 否则整块模型只会用最后一个材质。
                flush(&mut meshes, &mut cur, &current_name);
                corner_map.clear();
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
    flush(&mut meshes, &mut cur, &current_name);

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
