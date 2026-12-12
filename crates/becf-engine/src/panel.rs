//! 能力面板：从 [`crate::caps::CapabilityRegistry`] 自动生成控件。
//!
//! 这里不允许为某个能力手写一套独立表单；新增能力只需注册 schema，
//! 面板、稳定控件 ID、配置读写与体检都会自动覆盖。

use std::sync::{Mutex, OnceLock};

use becf_core::math::Rect;

use crate::caps::{
    status_badge, ApplyMode, Capability, CapabilityRegistry, CapabilityState, ParamKind,
    ParamValue, RenderRuntimeStatus,
};
use crate::theme::*;
use crate::ui::{Btn, Ui};

/// 面板向编辑器控制台投递的日志级别（与 [`crate::editor::LogLevel`] 对应）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanelLogLevel {
    Info,
    Ok,
    Warn,
    Error,
}

#[derive(Clone, Debug)]
pub struct PanelLogEntry {
    pub level: PanelLogLevel,
    pub text: String,
}

/// 顶部状态行的语义颜色。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Normal,
    Muted,
    Warn,
    Error,
    Ok,
}

#[derive(Clone, Debug)]
pub struct StatusRow {
    pub text: String,
    pub tone: StatusTone,
}

/// 面板与编辑器控制台之间的进程内队列。
///
/// app.rs 每帧直接调用 `cap_panel.draw(..)`，且该文件归 A 线所有、不能改签名，
/// 因此面板把“后端已切换/写盘失败”等日志放进全局队列，由 editor.rs 在
/// `draw_chrome` 每帧 drain 进 `Editor.logs`（控制台）。
static PANEL_LOGS: OnceLock<Mutex<Vec<PanelLogEntry>>> = OnceLock::new();

fn panel_log_queue() -> &'static Mutex<Vec<PanelLogEntry>> {
    PANEL_LOGS.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(Clone, Debug, Default)]
pub struct CapabilityPanel {
    pub open: bool,
    pub scroll: f32,
    /// 本帧实际生成过的稳定控件 ID（主要用于调试/体检快照）。
    pub rendered_ids: Vec<String>,
    pub last_saved: Option<String>,
    pub last_error: Option<String>,
}

impl CapabilityPanel {
    pub fn new() -> Self {
        Self::default()
    }

    /// 取出面板产生、待编辑器控制台显示的日志（editor.rs 每帧调用）。
    pub fn drain_logs() -> Vec<PanelLogEntry> {
        let mut guard = panel_log_queue()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        std::mem::take(&mut *guard)
    }

    fn emit_log(level: PanelLogLevel, text: &str) {
        if let Ok(mut guard) = panel_log_queue().lock() {
            guard.push(PanelLogEntry {
                level,
                text: text.to_string(),
            });
        }
    }

    /// 后端代码 → 面板展示名。未知/旧别名原样保留代码，不伪造映射。
    pub fn backend_label(code: &str) -> String {
        match code {
            "vk" => "Vulkan (vk)".to_string(),
            "gl" => "GL (gl)".to_string(),
            "rust" => "CPU 软件光栅 (rust)".to_string(),
            "cpp" => "C++ (cpp)".to_string(),
            // 旧别名：gpu 自 2026-12-09 第 11 轮起按 GL 解析（vk 是实验后端，需显式选择）。
            "gpu" => "GPU 自动（gpu→GL 默认）".to_string(),
            other => format!("{other}（未知后端）"),
        }
    }

    /// 注册表中全部参数的稳定控件 ID。
    pub fn control_ids(registry: &CapabilityRegistry) -> Vec<String> {
        let mut ids = Vec::new();
        for cap in &registry.caps {
            for param in &cap.params {
                ids.push(crate::caps::param_control_id(&cap.id, &param.key));
            }
        }
        ids
    }

    /// 面板顶部固定显示的运行时状态（纯文本版本，保留给体检/测试）。
    pub fn runtime_lines(runtime: &RenderRuntimeStatus, config_path: Option<&str>) -> Vec<String> {
        Self::runtime_rows(runtime, config_path)
            .into_iter()
            .map(|row| row.text)
            .collect()
    }

    /// 顶部状态行（带语义颜色）。
    ///
    /// 顺序：请求后端 / 当前后端 / 回退状态 / 回退原因（原样、醒目）/
    /// 重启提示 / CSM / 统计覆盖层 / 配置文件。
    pub fn runtime_rows(
        runtime: &RenderRuntimeStatus,
        config_path: Option<&str>,
    ) -> Vec<StatusRow> {
        let mut rows = Vec::new();

        rows.push(StatusRow {
            text: format!(
                "请求后端：{}",
                Self::backend_label(&runtime.requested_backend)
            ),
            tone: StatusTone::Normal,
        });
        rows.push(StatusRow {
            text: format!(
                "当前后端：{}",
                Self::backend_label(&runtime.active_backend)
            ),
            tone: StatusTone::Normal,
        });

        if runtime.fallback {
            rows.push(StatusRow {
                text: format!(
                    "回退状态：已回退（请求 {}，实际 {}）",
                    Self::backend_label(&runtime.requested_backend),
                    Self::backend_label(&runtime.active_backend)
                ),
                tone: StatusTone::Warn,
            });
            // 回退原因必须原样展示：A 线 vk 初始化失败时会把具体错误写进
            // fallback_reason（可能是 gl/rust 回退链），不能只显示“rust”。
            match runtime.fallback_reason.as_deref().map(str::trim) {
                Some(reason) if !reason.is_empty() => {
                    rows.push(StatusRow {
                        text: format!("回退原因：{reason}"),
                        tone: StatusTone::Error,
                    });
                }
                _ => {
                    rows.push(StatusRow {
                        text: "回退原因：运行时未提供具体原因".to_string(),
                        tone: StatusTone::Warn,
                    });
                }
            }
        } else {
            rows.push(StatusRow {
                text: "回退状态：未回退（按请求后端运行）".to_string(),
                tone: StatusTone::Muted,
            });
        }

        rows.push(StatusRow {
            text: "切换需重启：选择后写入配置，重启进程生效；BECF_RENDER_BACKEND 可临时覆盖"
                .to_string(),
            tone: StatusTone::Muted,
        });

        rows.push(StatusRow {
            text: format!(
                "CSM：{}",
                if runtime.csm_active {
                    "已生效".to_string()
                } else {
                    format!("未生效（{}）", runtime.csm_note)
                }
            ),
            tone: if runtime.csm_active {
                StatusTone::Ok
            } else {
                StatusTone::Warn
            },
        });
        rows.push(StatusRow {
            text: format!(
                "统计覆盖层：{}",
                if runtime.stats_overlay {
                    "启动日志已开启"
                } else {
                    "关闭"
                }
            ),
            tone: StatusTone::Muted,
        });
        rows.push(StatusRow {
            text: format!(
                "配置文件：{}",
                config_path.unwrap_or("未发现（仅内存）")
            ),
            tone: StatusTone::Muted,
        });

        rows
    }

    pub fn draw(
        &mut self,
        ui: &mut Ui,
        registry: &CapabilityRegistry,
        state: &mut CapabilityState,
        runtime: &RenderRuntimeStatus,
        w: f32,
        h: f32,
    ) {
        if !self.open {
            return;
        }

        ui.begin_overlay();
        self.rendered_ids.clear();
        let modal_w = (w - 96.0).clamp(560.0, 760.0);
        let modal_h = (h - 96.0).clamp(420.0, 720.0);
        let modal = Rect::new((w - modal_w) * 0.5, 48.0, modal_w, modal_h);

        ui.fb.rect_a(Rect::new(0.0, 0.0, w, h), 0x000000, 170);
        let body = ui.panel(modal, "能力注册表 · 自动生成");

        let close_r = Rect::new(modal.right() - 34.0, modal.y + 5.0, 24.0, 18.0);
        if ui.button_named(close_r, "X", Btn::Ghost, "cap_panel.close", true) {
            self.open = false;
        }

        // 顶部运行时状态：来自 App/帧缓冲，而不是配置意图。
        let status_x = body.x + 8.0;
        let status_w = body.w - 16.0;
        let mut status_rows: Vec<(String, StatusTone)> = Vec::new();

        let config_path = state.config_path().and_then(|p| p.to_str());
        for row in Self::runtime_rows(runtime, config_path) {
            // 回退原因等长文本按宽度换行，保证原样可见而不是被省略号截断。
            let wrapped = ui.wrap_text(&row.text, status_w - 20.0, 11.0);
            for (i, line) in wrapped.into_iter().enumerate() {
                let text = if i == 0 {
                    line
                } else {
                    format!("  {line}")
                };
                status_rows.push((text, row.tone));
            }
        }

        // 只把“渲染后端”自身的配置加载警告显示在状态区（例如旧值 gpu 不在新枚举内）。
        // 其它参数（ao/scale 等）的既有类型警告属于各自参数域，避免在后端切换面板里
        // 混入无关噪音；它们仍由 CapabilityState 记录、不影响后端写盘。
        for warning in state
            .warnings
            .iter()
            .filter(|w| w.contains("render.render_backend"))
            .take(2)
        {
            let text = format!("配置警告：{warning}");
            let wrapped = ui.wrap_text(&text, status_w - 20.0, 11.0);
            for line in wrapped {
                status_rows.push((line, StatusTone::Warn));
            }
        }

        if let Some(err) = &self.last_error {
            status_rows.push((format!("保存失败：{err}"), StatusTone::Error));
        } else if let Some(saved) = &self.last_saved {
            status_rows.push((saved.clone(), StatusTone::Ok));
        }

        let status_h = (status_rows.len() as f32 * 15.0 + 12.0).clamp(96.0, 260.0);
        let status = Rect::new(status_x, body.y + 6.0, status_w, status_h);
        ui.fb.rounded_rect(status, 5.0, BG_INPUT);
        for (i, (line, tone)) in status_rows.iter().enumerate() {
            let color = match tone {
                StatusTone::Normal => TEXT,
                StatusTone::Muted => TEXT_MUTED,
                StatusTone::Warn => WARN,
                StatusTone::Error => ERR,
                StatusTone::Ok => OK,
            };
            ui.text_ellipsis(
                status.x + 10.0,
                status.y + 7.0 + i as f32 * 15.0,
                status.w - 20.0,
                line,
                11.0,
                color,
            );
        }

        let content = Rect::new(
            body.x + 8.0,
            status.bottom() + 8.0,
            body.w - 16.0,
            body.bottom() - status.bottom() - 14.0,
        );

        if content.contains(ui.input.mouse) && ui.input.wheel != 0.0 {
            self.scroll = (self.scroll - ui.input.wheel * 26.0).max(0.0);
        }

        ui.fb.set_clip(content);
        let mut y = content.y - self.scroll;

        for cap in &registry.caps {
            let header_h = 36.0;
            let note_lines = if cap.availability_note.is_empty() {
                Vec::new()
            } else {
                ui.wrap_text(&cap.availability_note, content.w - 20.0, 10.0)
            };
            let note_h = note_lines.len() as f32 * 14.0;
            let card_h = header_h + note_h + cap.params.len() as f32 * 28.0 + 8.0;
            let card = Rect::new(content.x, y, content.w, card_h);

            // 即使卡片在裁剪区外，也先登记稳定 ID，供体检/调试使用。
            for param in &cap.params {
                self.rendered_ids
                    .push(crate::caps::param_control_id(&cap.id, &param.key));
            }

            if card.bottom() < content.y || card.y > content.bottom() {
                y += card_h + 8.0;
                continue;
            }

            ui.fb.rounded_rect(card, 5.0, BG_PANEL_HEAD);
            ui.fb.round_outline(card, 5.0, 1.0, BORDER);

            ui.text(card.x + 10.0, card.y + 6.0, &cap.name, 12.0, TEXT);
            ui.text_ellipsis(
                card.x + 10.0,
                card.y + 22.0,
                card.w - 20.0,
                &format!("{} · {}", cap.id, cap.category.as_str()),
                9.0,
                TEXT_FAINT,
            );

            let badge = status_badge(cap);
            let badge_color = if !cap.available {
                WARN
            } else if cap.apply == ApplyMode::NeedsReload {
                INFO
            } else {
                OK
            };
            let badge_w = if badge.chars().count() > 3 { 58.0 } else { 36.0 };
            let badge_r = Rect::new(card.right() - badge_w - 10.0, card.y + 7.0, badge_w, 16.0);
            ui.fb.rounded_rect(badge_r, 8.0, BG_INPUT);
            ui.text_center(
                badge_r.center().x,
                badge_r.y + 3.0,
                badge,
                9.0,
                badge_color,
            );

            let mut ry = card.y + header_h;
            if !note_lines.is_empty() {
                let note_color = if cap.available { TEXT_MUTED } else { WARN };
                for (i, line) in note_lines.iter().enumerate() {
                    ui.text(
                        card.x + 10.0,
                        card.y + 37.0 + i as f32 * 13.0,
                        line,
                        10.0,
                        note_color,
                    );
                }
                ry += note_h;
            }

            for param in &cap.params {
                let row = Rect::new(card.x + 10.0, ry, card.w - 20.0, 24.0);
                self.draw_param(ui, cap, param, state, row);
                ry += 28.0;
            }

            y += card_h + 8.0;
        }

        ui.fb.reset_clip();
        ui.end_overlay();
    }

    fn draw_param(
        &mut self,
        ui: &mut Ui,
        cap: &Capability,
        param: &crate::caps::ParamSchema,
        state: &mut CapabilityState,
        row: Rect,
    ) {
        let label_w = 104.0;
        let badge_w = 54.0;
        let control = Rect::new(
            row.x + label_w,
            row.y + 2.0,
            (row.w - label_w - badge_w).max(120.0),
            20.0,
        );

        ui.text(
            row.x,
            row.y + 5.0,
            &param.label,
            11.0,
            if cap.available { TEXT_DIM } else { TEXT_FAINT },
        );

        // vk 为实验后端（2026-12-09 口径）：在标签右侧、vk 选项左侧加一行醒目小字，
        // 避免被当成正式默认；默认已是 gl。
        if cap.id == "render.backend" && param.key == "backend" {
            let label_px = ui.font.measure(&param.label, 11.0);
            ui.text(
                row.x + label_px + 5.0,
                row.y + 6.0,
                "实验后端",
                9.0,
                WARN,
            );
        }

        let current = state
            .get(&cap.id, &param.key)
            .cloned()
            .unwrap_or_else(|| param.default.clone());

        if !cap.available {
            // 禁用态仍绘制当前值，避免“登记了但看不到”。
            ui.text_ellipsis(
                control.x,
                control.y + 4.0,
                control.w,
                &current.display(),
                11.0,
                TEXT_FAINT,
            );
            let lock = Rect::new(row.right() - badge_w, row.y + 3.0, badge_w, 16.0);
            ui.text_center(lock.center().x, lock.y + 3.0, "未接线", 9.0, WARN);
            return;
        }

        match &param.kind {
            ParamKind::Bool => {
                let mut on = current.as_bool().unwrap_or(false);
                let sw = Rect::new(control.right() - 38.0, control.y + 1.0, 38.0, 18.0);
                let cid = crate::caps::param_control_id(&cap.id, &param.key);
                if ui.switch_named(sw, &mut on, &cid, true) {
                    self.apply_value(cap, param, ParamValue::Bool(on), state);
                }
            }
            ParamKind::Enum(options) => {
                let options_ref: Vec<&str> = options.iter().map(String::as_str).collect();
                let sel = current
                    .as_str()
                    .and_then(|s| options.iter().position(|o| o == s))
                    .unwrap_or(0);
                let cid = crate::caps::param_control_id(&cap.id, &param.key);
                let next = ui.segmented_named(control, &options_ref, sel, 10.0, &cid, true);
                if next != sel {
                    if let Some(value) = options.get(next) {
                        self.apply_value(
                            cap,
                            param,
                            ParamValue::Str(value.clone()),
                            state,
                        );
                    }
                }
            }
            ParamKind::F32 { min, max, step } => {
                let mut value = current.as_f32().unwrap_or(param.default.as_f32().unwrap_or(0.0));
                let changed = ui.numeric_slider(control, &mut value, *min, *max, *step, 2);
                if changed {
                    self.apply_value(cap, param, ParamValue::F32(value), state);
                }
            }
            ParamKind::Int { min, max, step } => {
                let mut value =
                    current.as_i64().unwrap_or(param.default.as_i64().unwrap_or(0)) as f32;
                let changed = ui.numeric_slider(
                    control,
                    &mut value,
                    *min as f32,
                    *max as f32,
                    *step as f32,
                    0,
                );
                if changed {
                    let rounded = value.round() as i64;
                    self.apply_value(cap, param, ParamValue::Int(rounded), state);
                }
            }
            ParamKind::Color => {
                let color = current
                    .as_f32()
                    .map(|_| 0)
                    .unwrap_or_else(|| match current {
                        ParamValue::Color(c) => c,
                        _ => 0,
                    });
                ui.fb.rounded_rect(
                    Rect::new(control.x, control.y, 28.0, 18.0),
                    3.0,
                    color,
                );
                ui.text(
                    control.x + 36.0,
                    control.y + 4.0,
                    &current.display(),
                    11.0,
                    TEXT_DIM,
                );
            }
        }

        if cap.apply == ApplyMode::NeedsReload {
            let badge = Rect::new(row.right() - badge_w, row.y + 3.0, badge_w, 16.0);
            ui.text_center(badge.center().x, badge.y + 3.0, "需重载", 9.0, INFO);
        } else {
            let badge = Rect::new(row.right() - badge_w, row.y + 3.0, badge_w, 16.0);
            ui.text_center(badge.center().x, badge.y + 3.0, "即时", 9.0, OK);
        }
    }

    fn apply_value(
        &mut self,
        cap: &Capability,
        param: &crate::caps::ParamSchema,
        value: ParamValue,
        state: &mut CapabilityState,
    ) {
        let is_backend_switch = cap.id == "render.backend" && param.key == "backend";
        let shown = value.display();
        match state.set(cap, param, value.clone()) {
            Ok(()) => {
                self.last_error = None;
                let key = param.config_key.as_deref().unwrap_or("（仅内存）");
                self.last_saved = Some(format!("已写入 {key} = {shown}"));
                if is_backend_switch {
                    // 精确文案：渲染后端已切换为 X，重启生效。
                    Self::emit_log(
                        PanelLogLevel::Ok,
                        &format!("渲染后端已切换为 {shown}，重启生效"),
                    );
                }
            }
            Err(e) => {
                self.last_error = Some(e.clone());
                if is_backend_switch {
                    // 写盘失败必须在编辑器控制台留错误行，不能只在面板上一闪而过。
                    Self::emit_log(
                        PanelLogLevel::Error,
                        &format!("渲染后端切换失败（{shown}）：{e}"),
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::{CapabilityRegistry, CapabilityState, ConfigStore};
    use std::sync::Mutex as StdMutex;

    // 全局日志队列是进程级的；两个用例都 drain，串行化避免互相偷走条目。
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    #[test]
    fn backend_label_maps_all_codes_and_keeps_unknown() {
        assert_eq!(CapabilityPanel::backend_label("vk"), "Vulkan (vk)");
        assert_eq!(CapabilityPanel::backend_label("gl"), "GL (gl)");
        assert_eq!(
            CapabilityPanel::backend_label("rust"),
            "CPU 软件光栅 (rust)"
        );
        assert_eq!(CapabilityPanel::backend_label("cpp"), "C++ (cpp)");
        // 旧别名 gpu 不被吞掉，也不伪装成 vk。
        assert!(CapabilityPanel::backend_label("gpu").contains("gpu"));
        assert!(CapabilityPanel::backend_label("future").contains("future"));
    }

    #[test]
    fn runtime_rows_show_request_active_and_verbatim_reason() {
        let mut runtime = RenderRuntimeStatus::default();
        runtime.requested_backend = "vk".into();
        runtime.active_backend = "gl".into();
        runtime.fallback = true;
        runtime.fallback_reason = Some(
            "vk 初始化失败：VK_ERROR_INITIALIZATION_FAILED，已回退 gl".to_string(),
        );

        let rows = CapabilityPanel::runtime_rows(&runtime, Some("config/engine.becfcfg"));
        let joined = rows
            .iter()
            .map(|r| r.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(joined.contains("请求后端：Vulkan (vk)"), "{joined}");
        assert!(joined.contains("当前后端：GL (gl)"), "{joined}");
        // 回退原因必须原样出现（错误码/原始描述），不能只剩 “rust”。
        assert!(
            joined.contains("VK_ERROR_INITIALIZATION_FAILED"),
            "{joined}"
        );
        assert!(joined.contains("切换需重启"), "{joined}");
        assert!(
            rows.iter()
                .any(|r| r.tone == StatusTone::Error && r.text.contains("回退原因")),
            "回退原因行必须是醒目错误色：{joined}"
        );
    }

    #[test]
    fn runtime_rows_fallback_without_reason_is_not_silent() {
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

        assert!(joined.contains("已回退"), "{joined}");
        assert!(joined.contains("未提供具体原因"), "{joined}");
    }

    #[test]
    fn backend_switch_persists_config_and_emits_editor_log() {
        let _guard = TEST_LOCK.lock().unwrap();
        CapabilityPanel::drain_logs();

        let registry = CapabilityRegistry::default_registry();
        let path = std::env::temp_dir().join(format!(
            "becf-c-backend-{}-{}.json",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut state = CapabilityState::new(&registry, ConfigStore::load_or_empty(&path));
        let mut panel = CapabilityPanel::new();

        let cap = registry.get("render.backend").expect("render.backend 已注册");
        let param = cap.param("backend").expect("backend 参数已注册");
        panel.apply_value(cap, param, ParamValue::Str("gl".into()), &mut state);

        assert!(
            panel.last_error.is_none(),
            "切换写盘不应失败：{}",
            panel.last_error.unwrap_or_default()
        );
        assert!(
            panel.last_saved.as_ref().unwrap().contains("gl"),
            "面板应显示已写入：{:?}",
            panel.last_saved
        );

        let logs = CapabilityPanel::drain_logs();
        assert!(
            logs.iter()
                .any(|l| l.level == PanelLogLevel::Ok
                    && l.text == "渲染后端已切换为 gl，重启生效"),
            "缺少精确切换日志：{logs:?}"
        );

        let raw = std::fs::read_to_string(&path).expect("配置文件存在");
        assert!(raw.contains("render_backend"), "{raw}");
        assert!(raw.contains("\"gl\""), "{raw}");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn backend_switch_failure_is_visible_and_logged() {
        let _guard = TEST_LOCK.lock().unwrap();
        CapabilityPanel::drain_logs();

        let registry = CapabilityRegistry::default_registry();
        // 内存配置没有持久化路径，save 必然失败。
        let mut state = CapabilityState::in_memory(&registry);
        let mut panel = CapabilityPanel::new();

        let cap = registry.get("render.backend").unwrap();
        let param = cap.param("backend").unwrap();
        panel.apply_value(cap, param, ParamValue::Str("vk".into()), &mut state);

        assert!(panel.last_error.is_some(), "写盘失败必须在面板可见");
        let logs = CapabilityPanel::drain_logs();
        assert!(
            logs.iter().any(|l| {
                l.level == PanelLogLevel::Error && l.text.contains("渲染后端切换失败")
            }),
            "写盘失败必须进编辑器日志：{logs:?}"
        );
    }
}
