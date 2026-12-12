//! 游戏内暂停/结算覆盖层。引擎只提供宿主状态机与按钮，不替代游戏玩法。

use becf_core::math::Rect;

use crate::theme::*;
use crate::ui::{Btn, Ui};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OverlayAction {
    pub resume: bool,
    pub restart: bool,
    pub exit: bool,
}

fn modal_card(ui: &mut Ui, w: f32, h: f32, title: &str, card_h: f32) -> Rect {
    ui.begin_overlay();
    ui.fb.rect_a(Rect::new(0.0, 0.0, w, h), 0x000000, 150);
    let card_w = 380.0;
    let card = Rect::new((w - card_w) * 0.5, (h - card_h) * 0.5, card_w, card_h);
    ui.fb.rounded_rect(card, RADIUS_LG, BG_PANEL);
    ui.fb.round_outline(card, RADIUS_LG, 1.0, BORDER_STRONG);
    ui.text(card.x + SPACE_4, card.y + SPACE_3, title, FS_LG, TEXT);
    ui.fb.rect_xywh(
        card.x + SPACE_4,
        card.y + 34.0,
        card.w - SPACE_4 * 2.0,
        1.0,
        BORDER,
    );
    card
}

pub fn draw_pause_overlay(ui: &mut Ui, w: f32, h: f32) -> OverlayAction {
    let card = modal_card(ui, w, h, "已暂停", 190.0);
    if ui.st.focus.current().is_none() {
        ui.st.focus.set_current(Some("pause.resume".to_string()));
    }

    let btn_w = 150.0;
    let btn_h = 34.0;
    let y = card.bottom() - 58.0;
    let resume_r = Rect::new(card.x + SPACE_4, y, btn_w, btn_h);
    let exit_r = Rect::new(card.right() - btn_w - SPACE_4, y, btn_w, btn_h);

    let resume = ui.button_named(resume_r, "继续 (Enter)", Btn::Primary, "pause.resume", true);
    let exit = ui.button_named(exit_r, "返回编辑器 (Esc)", Btn::Ghost, "pause.exit", true);

    ui.text(
        card.x + SPACE_4,
        card.y + 52.0,
        "P 继续 / Esc 返回编辑器",
        FS_SM,
        TEXT_MUTED,
    );

    ui.end_overlay();
    OverlayAction {
        resume,
        exit,
        ..Default::default()
    }
}

pub fn draw_settlement_overlay(ui: &mut Ui, w: f32, h: f32) -> OverlayAction {
    let card = modal_card(ui, w, h, "结算", 210.0);
    if ui.st.focus.current().is_none() {
        ui.st.focus.set_current(Some("settlement.restart".to_string()));
    }

    let btn_w = 150.0;
    let btn_h = 34.0;
    let y = card.bottom() - 58.0;
    let restart_r = Rect::new(card.x + SPACE_4, y, btn_w, btn_h);
    let exit_r = Rect::new(card.right() - btn_w - SPACE_4, y, btn_w, btn_h);

    let restart = ui.button_named(
        restart_r,
        "重新开始",
        Btn::Primary,
        "settlement.restart",
        true,
    );
    let exit = ui.button_named(exit_r, "返回编辑器", Btn::Ghost, "settlement.exit", true);

    ui.text(
        card.x + SPACE_4,
        card.y + 52.0,
        "结算数据由游戏侧上报；当前宿主只提供返回/重开动作。",
        FS_SM,
        TEXT_MUTED,
    );

    ui.end_overlay();
    OverlayAction {
        restart,
        exit,
        ..Default::default()
    }
}
