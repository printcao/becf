//! 程序化表面（能力 `render.surface`）—— 模型/卷名 → 表面种类（木纹 / 墙面 / 布绒）。
//!
//! 口径（与仓库已有"按模型名区分金属"的约定一致，见 `editor_render::gpu_pack`）：
//! 当前场景格式没有 per-entity 材质组件，表面种类由模型/卷文件名（`MeshComp.volume`）
//! 里的词根决定；真正的花纹由 `becf-gpu::scene_gl` 片元着色器按世界坐标程序化生成
//! （`u_surface_kind`，无贴图也生效），这里只做分类。
//!
//! 返回值是 `becf-gpu::scene_gl::SceneGl::set_surface_kind` 的入参：
//! `0` 无、`1` 木纹、`2` 墙面、`3` 布绒。

/// 不做程序化表面调制（默认：普通模型）。
pub const SURFACE_NONE: u8 = 0;
/// 木纹（年轮环带 + 纵向纤维）。
pub const SURFACE_WOOD: u8 = 1;
/// 墙面（灰泥/石膏：低频斑驳 + 麻点）。
pub const SURFACE_PLASTER: u8 = 2;
/// 布绒（经纬编织 + 绒面起伏）。
pub const SURFACE_CLOTH: u8 = 3;

/// 模型 / 卷名 → 表面种类（大小写不敏感；中英文词根都认）。
///
/// 优先级：木纹 > 墙面 > 布绒（一个名字只归一类）。不含任何词根 → [`SURFACE_NONE`]。
pub fn surface_kind_of(name: &str) -> u8 {
    let low = name.to_ascii_lowercase();
    if low.contains("wood") || low.contains("timber") || name.contains('木') {
        return SURFACE_WOOD;
    }
    if low.contains("plaster")
        || low.contains("stucco")
        || low.contains("wall")
        || name.contains("墙")
    {
        return SURFACE_PLASTER;
    }
    if low.contains("cloth")
        || low.contains("fabric")
        || low.contains("velvet")
        || low.contains("cotton")
        || low.contains("flannel")
        || name.contains('布')
        || name.contains("绒")
    {
        return SURFACE_CLOTH;
    }
    SURFACE_NONE
}

/// 网格引用（`MeshRef.volume` + `MeshRef.segment`）→ 表面种类。
///
/// 场景里 `Mesh volume obj segment wood_crate` 这类写法：volume 是逻辑卷名（常为 `obj`/`model`），
/// 真正的模型资源名在 segment；两者都看，卷名先命中优先，否则看段名。
pub fn surface_kind_of_mesh(volume: &str, segment: &str) -> u8 {
    let k = surface_kind_of(volume);
    if k != SURFACE_NONE {
        k
    } else {
        surface_kind_of(segment)
    }
}

/// 表面种类的展示名（诊断日志/文档用）。
pub fn surface_name(kind: u8) -> &'static str {
    match kind {
        SURFACE_WOOD => "wood",
        SURFACE_PLASTER => "plaster",
        SURFACE_CLOTH => "cloth",
        _ => "none",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_wood_plaster_cloth_by_name() {
        assert_eq!(surface_kind_of("models/crate_wood.obj"), SURFACE_WOOD);
        assert_eq!(surface_kind_of("assets/TimberBeam.obj"), SURFACE_WOOD);
        assert_eq!(surface_kind_of("木箱.obj"), SURFACE_WOOD);
        assert_eq!(surface_kind_of("models/plaster_wall.obj"), SURFACE_PLASTER);
        assert_eq!(surface_kind_of("Wall_A.obj"), SURFACE_PLASTER);
        assert_eq!(surface_kind_of("墙面01.obj"), SURFACE_PLASTER);
        assert_eq!(surface_kind_of("models/cloth_sofa.glb"), SURFACE_CLOTH);
        assert_eq!(surface_kind_of("velvet_cushion.bf"), SURFACE_CLOTH);
        assert_eq!(surface_kind_of("布绒枕头.obj"), SURFACE_CLOTH);
        assert_eq!(surface_kind_of("models/sofa_fabric.obj"), SURFACE_CLOTH);
    }

    #[test]
    fn plain_models_stay_unmodulated() {
        assert_eq!(surface_kind_of("models/cube.obj"), SURFACE_NONE);
        assert_eq!(surface_kind_of("character.bf"), SURFACE_NONE);
        assert_eq!(surface_kind_of(""), SURFACE_NONE);
        assert_eq!(surface_kind_of("金属球.obj"), SURFACE_NONE);
        assert_eq!(surface_name(SURFACE_NONE), "none");
        assert_eq!(surface_name(SURFACE_WOOD), "wood");
        assert_eq!(surface_name(SURFACE_PLASTER), "plaster");
        assert_eq!(surface_name(SURFACE_CLOTH), "cloth");
    }

    #[test]
    fn mesh_ref_uses_segment_when_volume_is_generic() {
        // 场景行 `Mesh volume obj segment wood_crate`：volume 只是 "obj"，要看 segment。
        assert_eq!(surface_kind_of_mesh("obj", "wood_crate"), SURFACE_WOOD);
        assert_eq!(surface_kind_of_mesh("obj", "plaster_wall"), SURFACE_PLASTER);
        assert_eq!(surface_kind_of_mesh("obj", "cloth_cushion"), SURFACE_CLOTH);
        assert_eq!(surface_kind_of_mesh("obj", "ground"), SURFACE_NONE);
        assert_eq!(surface_kind_of_mesh("obj", "plain_box"), SURFACE_NONE);
        // 卷名本身带词根时优先（如 model 包名 velvet_pack / segment body）。
        assert_eq!(surface_kind_of_mesh("velvet_pack", "wood_crate"), SURFACE_CLOTH);
        assert_eq!(surface_kind_of_mesh("", "Wall"), SURFACE_PLASTER);
    }

    #[test]
    fn priority_is_wood_then_plaster_then_cloth() {
        // 名字同时含多个词根时按固定优先级归类，避免随文件名格式抖动。
        assert_eq!(surface_kind_of("wood_wall.obj"), SURFACE_WOOD);
        assert_eq!(surface_kind_of("wall_cloth.obj"), SURFACE_PLASTER);
    }
}