//! 主题：becf 的单强调色深色配色。所有 UI 颜色只从这里取，保证一致性。

use becf_core::color::Color;

// 底层
pub const BG_DEEP: Color = 0x0B0D10;
pub const BG_PANEL: Color = 0x15181D;
pub const BG_PANEL_HEAD: Color = 0x191D24;
pub const BG_RAISED: Color = 0x1A1E25;
pub const BG_INPUT: Color = 0x12151A;
pub const BG_HOVER: Color = 0x22272F;
pub const BG_ACTIVE: Color = 0x2A3038;

// 线
pub const BORDER: Color = 0x1E232B;
pub const BORDER_STRONG: Color = 0x2A3038;

// 文本
pub const TEXT: Color = 0xDFE6EE;
pub const TEXT_DIM: Color = 0xC9D1DB;
pub const TEXT_MUTED: Color = 0x8D96A6;
pub const TEXT_FAINT: Color = 0x5C6675;

// 强调（becf 品牌青绿）
pub const ACCENT: Color = 0x35D0BA;
pub const ACCENT_DIM: Color = 0x1E3A36;
pub const ACCENT_TEXT: Color = 0x08110F;

// 语义
pub const OK: Color = 0x48C78E;
pub const WARN: Color = 0xE8A33D;
pub const WARN_DIM: Color = 0x3A2C17;
pub const ERR: Color = 0xF2555A;
pub const INFO: Color = 0x4C8DFF;

// 场景视图
pub const VIEW_BG: Color = 0x101318;
pub const GRID: Color = 0x1B2028;
pub const GRID_FAR: Color = 0x161B22;

// 布局常量：4/8px 间距栅格
pub const SPACE_1: f32 = 4.0;
pub const SPACE_2: f32 = 8.0;
pub const SPACE_3: f32 = 12.0;
pub const SPACE_4: f32 = 16.0;
pub const SPACE_5: f32 = 20.0;

// 字号层级
pub const FS_XS: f32 = 10.0;
pub const FS_SM: f32 = 11.0;
pub const FS_BASE: f32 = 12.0;
pub const FS_MD: f32 = 13.0;
pub const FS_LG: f32 = 15.0;

// 圆角与阴影
pub const RADIUS_SM: f32 = 4.0;
pub const RADIUS: f32 = 6.0;
pub const RADIUS_LG: f32 = 8.0;
pub const SHADOW: Color = 0x000000;
pub const SHADOW_ALPHA: u8 = 120;

// 布局常量
pub const TOPBAR_H: f32 = 32.0;
pub const TOOLBAR_H: f32 = 40.0;
pub const STATUSBAR_H: f32 = 24.0;
pub const GAP: f32 = SPACE_1;
