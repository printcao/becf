//! G12 自动体检：注册表条目必须有 UI 入口、参数必须能配置往返、
//! 即时生效项不得被错误标成“需重载”。

use becf_engine::caps::{
    status_badge, ApplyMode, CapabilityRegistry, ConfigStore, ParamKind, ParamSchema, ParamValue,
    RenderRuntimeStatus,
};
use becf_engine::panel::{CapabilityPanel, StatusTone};

fn alternate_value(param: &ParamSchema) -> ParamValue {
    match &param.kind {
        ParamKind::Bool => ParamValue::Bool(!param.default.as_bool().unwrap_or(false)),
        ParamKind::Enum(options) => {
            let default = param.default.as_str().unwrap_or("");
            let idx = options
                .iter()
                .position(|o| o == default)
                .unwrap_or(0);
            ParamValue::Str(options[(idx + 1) % options.len()].clone())
        }
        ParamKind::F32 { min, max, step } => {
            let mut value = min + (max - min) * 0.37;
            if *step > 0.0 {
                value = min + ((value - min) / step).round() * step;
            }
            ParamValue::F32(value.clamp(*min, *max))
        }
        ParamKind::Int { min, max, step } => {
            let mut value = *min + ((max - min) as f64 * 0.37) as i64;
            if *step > 0 {
                value = min + ((value - min) / step).max(0) * step;
            }
            ParamValue::Int(value.clamp(*min, *max))
        }
        ParamKind::Color => ParamValue::Color(0x123456),
    }
}

#[test]
fn every_registered_parameter_has_generated_ui_entry() {
    let registry = CapabilityRegistry::default_registry();
    let ui_ids = CapabilityPanel::control_ids(&registry);

    for cap in &registry.caps {
        for param in &cap.params {
            let id = format!("{}.{}", cap.id, param.key);
            assert!(
                ui_ids.contains(&id),
                "能力 {} 无 UI 入口（参数 {} 未由面板生成）",
                cap.id,
                param.key
            );
        }
    }

    assert_eq!(
        ui_ids.len(),
        registry.caps.iter().map(|c| c.params.len()).sum::<usize>()
    );
}

#[test]
fn every_parameter_roundtrips_through_config() {
    let registry = CapabilityRegistry::default_registry();
    let path = std::env::temp_dir().join(format!(
        "becf-caps-ui-parity-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    let mut state = becf_engine::CapabilityState::new(
        &registry,
        ConfigStore::load_or_empty(&path),
    );

    for cap in &registry.caps {
        for param in &cap.params {
            let value = alternate_value(param);
            state
                .set(cap, param, value.clone())
                .unwrap_or_else(|e| panic!("{}:{} 写入失败：{e}", cap.id, param.key));
        }
    }

    let loaded = ConfigStore::load(&path).expect("保存后的配置必须可解析");
    let reloaded = becf_engine::CapabilityState::new(&registry, loaded);

    for cap in &registry.caps {
        for param in &cap.params {
            let expected = alternate_value(param);
            let actual = reloaded
                .get(&cap.id, &param.key)
                .unwrap_or_else(|| panic!("{}:{} 重读后缺失", cap.id, param.key));
            assert_eq!(
                actual, &expected,
                "{}:{} 配置往返不一致",
                cap.id, param.key
            );
        }
    }

    let _ = std::fs::remove_file(&path);
}

#[test]
fn checkbox_change_writes_config_and_reads_back() {
    let registry = CapabilityRegistry::default_registry();
    let path = std::env::temp_dir().join(format!(
        "becf-gui-checkbox-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));

    let mut state = becf_engine::CapabilityState::new(
        &registry,
        ConfigStore::load_or_empty(&path),
    );
    let cap = registry.get("render.ao").expect("render.ao 必须注册");
    let param = cap.param("enabled").expect("AO enabled 必须注册");

    state
        .set(cap, param, ParamValue::Bool(false))
        .expect("checkbox 写入必须成功");
    assert_eq!(
        state.get("render.ao", "enabled"),
        Some(&ParamValue::Bool(false))
    );

    let reloaded = becf_engine::CapabilityState::new(
        &registry,
        ConfigStore::load(&path).expect("配置必须可重读"),
    );
    assert_eq!(
        reloaded.get("render.ao", "enabled"),
        Some(&ParamValue::Bool(false))
    );

    let _ = std::fs::remove_file(&path);
}

#[test]
fn immediate_capabilities_are_not_marked_needs_reload() {
    let registry = CapabilityRegistry::default_registry();

    for cap in &registry.caps {
        let badge = status_badge(cap);
        if cap.apply == ApplyMode::Immediate {
            assert_ne!(
                badge,
                "需重载",
                "能力 {} 是 Immediate，却被标记为需重载",
                cap.id
            );
        }
        if cap.apply == ApplyMode::NeedsReload && cap.available {
            assert_eq!(
                badge,
                "需重载",
                "可用且需重载的能力 {} 必须显示“需重载”",
                cap.id
            );
        }
    }
}

// ── 第四轮收口（2026-12-16 深夜）：render.ao / render.surface 真实接线后的契约 ──

#[test]
fn ao_and_surface_caps_are_available_wired_and_truthful() {
    use becf_engine::caps::{apply_runtime_overrides, render_ao_runtime, render_surface_runtime};
    let registry = CapabilityRegistry::default_registry();
    let ao = registry.get("render.ao").expect("render.ao 必须注册");
    let sf = registry.get("render.surface").expect("render.surface 必须注册");

    // 已落地真实实现 → available=true，且不再是第三轮的"未接线"说明。
    for cap in [ao, sf] {
        assert!(cap.available, "{} 已真实接线，必须 available=true", cap.id);
        assert!(
            !cap.availability_note.contains("未接线") && !cap.availability_note.contains("无实现"),
            "{} 说明仍是旧口径：{}",
            cap.id,
            cap.availability_note
        );
        assert!(
            cap.deps.iter().any(|d| d.contains("becf-gpu")),
            "{} deps 必须写明真实消费方（becf-gpu）：{:?}",
            cap.id,
            cap.deps
        );
        assert_eq!(cap.apply, ApplyMode::Immediate, "{} 每帧同步 → 即时生效", cap.id);
    }
    assert!(ao.params.iter().any(|p| p.key == "enabled"));
    assert!(ao.params.iter().any(|p| p.key == "strength"));
    assert!(sf.params.iter().any(|p| p.key == "enabled"));
    for cap in [ao, sf] {
        for p in &cap.params {
            assert!(
                p.config_key.as_deref().is_some_and(|k| k.starts_with(&format!("{}.", cap.id))),
                "{} 参数 {} 必须带配置键",
                cap.id,
                p.key
            );
        }
    }

    // 面板值 → 运行时：默认 (true, 1.0) / true；关掉后面板读回 false 且写入 becf-gpu 全局。
    let path = std::env::temp_dir().join(format!(
        "becf-ao-surface-{}-{}.json",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut state =
        becf_engine::CapabilityState::new(&registry, ConfigStore::load_or_empty(&path));
    assert_eq!(render_ao_runtime(&state), (true, 1.0));
    assert!(render_surface_runtime(&state));
    apply_runtime_overrides(&state);
    assert_eq!(becf_gpu::ao_cap(), (true, 1.0));
    assert!(becf_gpu::surface_cap());

    state
        .set(ao, ao.param("enabled").unwrap(), ParamValue::Bool(false))
        .unwrap();
    state
        .set(ao, ao.param("strength").unwrap(), ParamValue::F32(0.35))
        .unwrap();
    state
        .set(sf, sf.param("enabled").unwrap(), ParamValue::Bool(false))
        .unwrap();
    assert_eq!(render_ao_runtime(&state), (false, 0.35));
    assert!(!render_surface_runtime(&state));
    apply_runtime_overrides(&state);
    assert_eq!(becf_gpu::ao_cap(), (false, 0.35));
    assert!(!becf_gpu::surface_cap());

    // 复原默认，避免全局态影响后续测试。
    state
        .set(ao, ao.param("enabled").unwrap(), ParamValue::Bool(true))
        .unwrap();
    state
        .set(ao, ao.param("strength").unwrap(), ParamValue::F32(1.0))
        .unwrap();
    state
        .set(sf, sf.param("enabled").unwrap(), ParamValue::Bool(true))
        .unwrap();
    apply_runtime_overrides(&state);
    assert_eq!(becf_gpu::ao_cap(), (true, 1.0));
    assert!(becf_gpu::surface_cap());
    let _ = std::fs::remove_file(&path);
}

#[test]
fn unavailable_pbr_capabilities_are_not_fake_available() {
    let registry = CapabilityRegistry::default_registry();

    // render.shadow 已由软光栅地面投影（缓存+远→近排序）落地并置 available=true，
    // 不再属于"无运行时链路"的 PBR 项；其能力说明已写明非 CSM。
    for id in ["render.exposure", "render.bloom", "render.fxaa"] {
        let cap = registry
            .get(id)
            .unwrap_or_else(|| panic!("缺少能力登记：{id}"));
        assert!(
            !cap.available,
            "{id} 当前没有完整运行时链路，不能谎报 available=true"
        );
        assert!(
            cap.availability_note.contains("GPU 场景管线")
                && cap.availability_note.contains("软件光栅"),
            "{id} 的不可用说明必须写明 GPU 场景管线/软件光栅口径"
        );
    }
}

#[test]
fn registry_ids_and_config_keys_are_unique() {
    let registry = CapabilityRegistry::default_registry();
    let mut cap_ids = std::collections::HashSet::new();
    let mut config_keys = std::collections::HashSet::new();

    for cap in &registry.caps {
        assert!(cap_ids.insert(cap.id.clone()), "能力 ID 重复：{}", cap.id);
        assert!(!cap.params.is_empty(), "能力 {} 至少要有一个参数", cap.id);

        let mut param_keys = std::collections::HashSet::new();
        for param in &cap.params {
            assert!(
                param_keys.insert(param.key.clone()),
                "能力 {} 参数 key 重复：{}",
                cap.id,
                param.key
            );
            if let Some(key) = &param.config_key {
                assert!(
                    config_keys.insert(key.clone()),
                    "配置键重复：{key}（能力 {}.{}）",
                    cap.id,
                    param.key
                );
            }
        }
    }
}

// ===== C 线第 11 轮：渲染后端枚举/默认/描述/运行时状态（2026-12-09）=====

#[test]
fn render_backend_enum_default_and_required_wording() {
    let registry = CapabilityRegistry::default_registry();
    let cap = registry
        .get("render.backend")
        .expect("render.backend 必须注册");

    assert_eq!(cap.apply, ApplyMode::NeedsReload, "后端切换必须标注需重启");
    assert!(cap.available, "render.backend 已接线，必须 available=true");

    let param = cap.param("backend").expect("backend 参数必须存在");
    match &param.kind {
        ParamKind::Enum(options) => {
            assert_eq!(
                options,
                &vec![
                    "vk".to_string(),
                    "gl".to_string(),
                    "rust".to_string(),
                    "cpp".to_string()
                ],
                "后端枚举必须是 vk/gl/rust/cpp（旧 rust/cpp 两值口径已废弃）"
            );
        }
        other => panic!("backend 必须是 Enum，实际 {other:?}"),
    }
    assert_eq!(
        param.default.as_str(),
        Some("gl"),
        "默认后端必须是 gl（vk 为实验，不作默认）"
    );
    assert_eq!(
        param.config_key.as_deref(),
        Some("render.render_backend"),
        "必须映射到 render.render_backend"
    );

    // 描述（参数级 + 卡片可见的 availability_note）必须写清规定口径。
    let desc = param.description.as_deref().unwrap_or("");
    for needle in [
        "gl 为当前默认",
        "实验后端",
        "已可显式选择",
        "gl_probe 六项断言",
        "角色帧与 GL 对齐前不作默认",
        "rust",
        "cpp",
        "无 GPU",
        "重启",
        "BECF_RENDER_BACKEND",
        "自动回退",
        "状态区显示原因",
    ] {
        assert!(desc.contains(needle), "参数描述缺少 {needle:?}：{desc}");
    }
    for needle in [
        "vk",
        "gl",
        "rust",
        "cpp",
        "实验后端",
        "gl_probe 六项断言",
        "BECF_RENDER_BACKEND",
        "回退原因",
    ] {
        assert!(
            cap.availability_note.contains(needle),
            "卡片说明缺少 {needle:?}：{}",
            cap.availability_note
        );
    }
}

#[test]
fn render_backend_runtime_rows_show_request_active_and_reason() {
    let mut runtime = RenderRuntimeStatus::default();
    runtime.requested_backend = "vk".to_string();
    runtime.active_backend = "gl".to_string();
    runtime.fallback = true;
    runtime.fallback_reason =
        Some("vk 初始化失败：VK_ERROR_DEVICE_LOST，已回退 gl".to_string());

    let rows = CapabilityPanel::runtime_rows(&runtime, Some("config/engine.becfcfg"));
    let joined = rows
        .iter()
        .map(|r| r.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(joined.contains("请求后端：Vulkan (vk)"), "{joined}");
    assert!(joined.contains("当前后端：GL (gl)"), "{joined}");
    assert!(joined.contains("VK_ERROR_DEVICE_LOST"), "回退原因必须原样显示：{joined}");
    assert!(joined.contains("切换需重启"), "必须提示切换需重启：{joined}");
    assert!(
        rows.iter()
            .any(|r| r.tone == StatusTone::Error && r.text.contains("回退原因")),
        "回退原因必须是醒目错误色行：{joined}"
    );
}

#[test]
fn render_backend_runtime_rows_cover_all_labels_and_no_reason_case() {
    for (code, expected) in [
        ("vk", "Vulkan (vk)"),
        ("gl", "GL (gl)"),
        ("rust", "CPU 软件光栅 (rust)"),
        ("cpp", "C++ (cpp)"),
    ] {
        assert_eq!(CapabilityPanel::backend_label(code), expected);
    }

    // fallback=true 但没有原因时，也不许只显示一个后端名而静默。
    let mut runtime = RenderRuntimeStatus::default();
    runtime.requested_backend = "vk".into();
    runtime.active_backend = "rust".into();
    runtime.fallback = true;
    runtime.fallback_reason = None;
    let joined = CapabilityPanel::runtime_rows(&runtime, None)
        .into_iter()
        .map(|r| r.text)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("未提供具体原因"), "{joined}");
}
