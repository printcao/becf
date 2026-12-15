//! 场景天空盒（P0-SKY）与 `.bscene` 的 round-trip。
//!
//! 口径：`.bscene` v1 向后兼容——老文件没有 `sky` 行 → 读侧补默认 procedural；
//! 保存一定写回 `sky …` 行；新建场景（`EntityWorld::new`）默认就是 procedural。

use becf_engine::entity::EntityWorld;
use becf_engine::scene_io;
use becf_engine::skybox::{SkyboxMode, SkyboxSettings};

fn tmp(name: &str) -> std::path::PathBuf {
    let mut p = std::env::temp_dir();
    p.push(format!("becf_sky_{name}_{}.bscene", std::process::id()));
    p
}

#[test]
fn new_world_has_procedural_sky_by_default() {
    let w = EntityWorld::new("t");
    assert_eq!(w.sky.mode, SkyboxMode::Procedural, "默认场景自带 procedural 天空");
    assert_eq!(w.sky, SkyboxSettings::default());
}

#[test]
fn save_writes_sky_line_and_reload_restores_fields() {
    let mut w = EntityWorld::new("sky");
    w.sky = SkyboxSettings {
        mode: SkyboxMode::Solid,
        top: 0x0012_3456,
        horizon: 0x00ab_cdef,
        bottom: 0x0033_4455,
        exposure: 1.75,
        sun_dir: [0.0, 1.0, 0.0],
        sun_color: 0x00ff_8800,
        sun_size: 0.12,
        cubemap: String::new(),
    }
    .sanitized()
    .unwrap();
    let p = tmp("roundtrip");
    scene_io::save_world_to_path(&w, &p).expect("存盘");
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.contains("sky mode solid"), "必须写回 sky 行：\n{text}");

    let back = scene_io::load_world_from_path(&p).expect("读回");
    assert_eq!(back.sky, w.sky, "字段逐个相等");
    let _ = std::fs::remove_file(&p);
}

#[test]
fn legacy_scene_without_sky_line_gets_default() {
    let p = tmp("legacy");
    std::fs::write(
        &p,
        "# becf scene v1\nscene \"legacy\"\n\n# becf prefab v1\nprefab \"根\"\nnode 0 \"根\" kind Group parent -\n",
    )
    .unwrap();
    let w = scene_io::load_world_from_path(&p).expect("读回老场景");
    assert_eq!(w.sky, SkyboxSettings::default(), "老场景自动补默认 procedural");
    let _ = std::fs::remove_file(&p);
}
