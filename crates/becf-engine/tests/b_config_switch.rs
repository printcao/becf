//! B 线第 12 轮：开关写回 config（G-UI 状态持久化）。
//!
//! 直接验证 ConfigStore 的点分键写入/落盘/重载；面板开关在
//! `panel.rs` 中以 `switch_named` 绑定同一 `apply_value` 路径。

use becf_engine::caps::ConfigStore;

#[test]
fn bool_switch_writes_through_to_disk_and_reloads() {
    let path = std::env::temp_dir().join(format!(
        "becf-b-switch-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    let mut store = ConfigStore::load_or_empty(&path);
    store
        .set_dotted("ui.show_grid", becf_json::Json::Bool(true))
        .unwrap();
    store.save().expect("保存配置必须成功");

    // 磁盘文件确实包含该键。
    let text = std::fs::read_to_string(&path).expect("配置文件存在");
    assert!(text.contains("show_grid"), "落盘内容应含键名：{text}");
    assert!(text.contains("true"), "布尔值应为 true：{text}");

    // 重新加载后值一致。
    let reloaded = ConfigStore::load(&path).expect("重载配置");
    let value = reloaded
        .get_dotted("ui.show_grid")
        .expect("点分键可读取");
    assert_eq!(value, &becf_json::Json::Bool(true));

    // 关闭后再次保存，值翻转为 false。
    let mut store = ConfigStore::load(&path).unwrap();
    store
        .set_dotted("ui.show_grid", becf_json::Json::Bool(false))
        .unwrap();
    store.save().unwrap();
    let reloaded = ConfigStore::load(&path).unwrap();
    assert_eq!(
        reloaded.get_dotted("ui.show_grid"),
        Some(&becf_json::Json::Bool(false))
    );

    let _ = std::fs::remove_file(&path);
}
