//! 跨组接口验收：Asset Db / 宿主清单 / 项目级天空 / 多碰撞体 / C# 预检查。
//!
//! 这些都是「别的组要用、但必须只有一份实现」的接口，所以在这里用真实文件断言，
//! 而不是每个入口各自单测。

use std::path::PathBuf;

use becf_engine::asset_db::{AssetDb, AssetKind};
use becf_engine::component::{self, ComponentKind};
use becf_engine::entity::{EntityKind, EntityWorld};
use becf_engine::host_entry::{HostEntry, HostManifest, MANIFEST_NAME};
use becf_engine::pack::{check_csharp, find_csc, parse_cs_diag};
use becf_engine::skybox::SkyboxMode;

fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("becf_xgroup_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn asset_db_scans_real_project_layout() {
    let dir = tmp("assets");
    std::fs::create_dir_all(dir.join("assets/models")).unwrap();
    std::fs::create_dir_all(dir.join("scenes")).unwrap();
    std::fs::write(dir.join("assets/models/knight.obj"), b"o knight\n").unwrap();
    std::fs::write(dir.join("scenes/main.bscene"), b"# becf scene v1\n").unwrap();
    let db = AssetDb::load(&dir);
    assert_eq!(db.len(), 2);
    assert_eq!(db.list(AssetKind::Model).len(), 1);
    assert_eq!(db.list(AssetKind::Scene).len(), 1);
    // id 不带扩展名，resolve 回真实文件
    let p = db.resolve_path("assets/models/knight").expect("id 命中");
    assert!(p.is_file());
    // 绝对路径必须被拒（打包/资产引用不走绝对路径）
    assert!(AssetDb::load(&dir).get(r"C:\windows\a.obj").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn project_manifest_carries_default_sky() {
    let dir = tmp("manifest");
    std::fs::create_dir_all(dir.join("scenes")).unwrap();
    let mut m = becf_engine::ProjectManifest::new(
        "t".into(),
        dir.display().to_string(),
        "empty".into(),
        "gl".into(),
        1,
    );
    m.skybox.top = 0x102030;
    m.skybox.mode = SkyboxMode::Solid;
    m.save(&dir).unwrap();
    let back = becf_engine::ProjectManifest::load(&dir).unwrap();
    assert_eq!(back.skybox.mode, SkyboxMode::Solid);
    assert_eq!(back.skybox.top, 0x102030);
    // 便捷读取同源
    assert_eq!(
        becf_engine::ProjectManifest::skybox_of(&dir).top,
        0x102030
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn host_entry_discovers_manifest_and_exports_env() {
    let dir = tmp("host");
    std::fs::create_dir_all(dir.join("scenes")).unwrap();
    std::fs::write(dir.join("scenes/main.bscene"), b"# becf scene v1\n").unwrap();
    let mut m = HostManifest::new_for("mainstream", ".");
    m.scene = Some("scenes/main.bscene".into());
    m.sky.mode = SkyboxMode::Solid;
    let file = m.write(&dir).unwrap();
    assert!(file.ends_with(MANIFEST_NAME));
    std::env::remove_var(becf_engine::host_entry::ENV_MANIFEST);
    let e = HostEntry::discover(&dir).unwrap();
    assert_eq!(e.project_root(), dir);
    assert!(e.scene_path().unwrap().is_file());
    assert_eq!(e.skybox().mode, SkyboxMode::Solid);
    let pairs = e.env_pairs();
    assert!(pairs.iter().any(|(k, v)| k == "BECF_PROJECT_ROOT"
        && v == &dir.display().to_string()));
    assert!(e.summary().contains("game=mainstream"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn entity_supports_multiple_colliders() {
    let mut w = EntityWorld::new("t");
    let id = w.insert("t", "walls", EntityKind::Group);
    let e = w.entities.iter_mut().find(|x| x.id == id).unwrap();
    let a = component::add_default(e, ComponentKind::Collider).unwrap();
    let b = component::add_default(e, ComponentKind::Collider).unwrap();
    assert_eq!((a, b), (0, 1), "两个碰撞体必须是两个不同实例");
    component::set_field(e, ComponentKind::Collider, 1, "shape", component::FieldValue::Choice(1))
        .unwrap();
    let first = component::get_field(e, ComponentKind::Collider, 0, "shape").unwrap();
    let second = component::get_field(e, ComponentKind::Collider, 1, "shape").unwrap();
    assert_ne!(first.display(), second.display(), "字段写入不能串到第 0 个");
    // 存储层真的有两个
    let ent = w.entities.iter().find(|x| x.id == id).unwrap();
    assert_eq!(ent.colliders.len(), 2);
}

#[test]
fn csharp_precheck_reports_file_line() {
    let dir = tmp("cs");
    std::fs::create_dir_all(dir.join("scripts")).unwrap();
    std::fs::write(
        dir.join("scripts/ok.cs"),
        "public static class Ok { static void on_start() { BecfGenerated.BecfHost.Log(\"hi\"); } }\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("scripts/bad.cs"),
        "public static class Bad {\n  static void on_start() { int x = ; }\n}\n",
    )
    .unwrap();
    if find_csc().is_none() {
        eprintln!("跳过：本机没有 csc（未知 ≠ 通过）");
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let r = check_csharp(&dir);
    assert_eq!(r.files, 2);
    assert!(!r.diags.is_empty(), "坏语法必须报诊断");
    let bad = r
        .diags
        .iter()
        .find(|d| d.file.ends_with("bad.cs"))
        .expect("诊断必须指回 bad.cs");
    assert_eq!(bad.line, 2, "行号必须指回用户文件第 2 行: {bad}");
    assert!(bad.code.starts_with("CS"), "代码必须是 CSxxxx（不能是 error 前缀）：{bad}");
    // 正确文件不该出现在诊断里（预检查不是“有文件就报错”）
    assert!(!r.diags.iter().any(|d| d.file.ends_with("ok.cs")), "{:?}", r.diags);
    assert!(parse_cs_diag(r"C:\x\a.cs(1,2): error CS1002: ; expected").is_some());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn play_sky_prefers_scene_world_over_fallback() {
    use becf_engine::skybox::SkyboxSettings;
    let mut w = EntityWorld::new("t");
    w.sky.mode = SkyboxMode::Solid;
    w.sky.top = 0x112233;
    w.sky.exposure = 2.0;
    let fallback = SkyboxSettings::default();
    // 有场景 → 用场景里的 sky（Play/--capture 同一个函数）
    let s = becf_engine::game::sky_for(Some(&w), fallback.clone());
    assert_eq!(s.mode, SkyboxMode::Solid);
    assert_eq!(s.top, 0x112233);
    assert!((s.exposure - 2.0).abs() < 1e-6);
    // 没场景 → 回落值原样返回
    let s2 = becf_engine::game::sky_for(None, fallback.clone());
    assert_eq!(s2.top, fallback.top);
    assert_eq!(s2.mode, fallback.mode);
}
