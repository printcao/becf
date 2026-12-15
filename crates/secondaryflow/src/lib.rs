//! Secondaryflow.dll —— 驱动层：节点场景图、私有语句、媒体/纹理/物理。
//!
//! 架构口径（docs/port/00）：
//! - 只装通用机制与 loader 代码，**不写游戏玩法**（engine 玩法在 mainstream.dll）；
//! - C ABI 只收发 POD（数值、指针+长度、`#[repr(C)]` 结构），不跨 dll 传 Rust 结构；
//! - 既有宿主接口（sf_version / sf_enemy_quota / sf_stage_* / sf_player_*）保持不变。
//!
//! 模块：
//! - [`node`]：节点体系（Node / 场景图 / 遍历查询 / 增删改）；
//! - [`private_stmt`]：私有语句注册表（node_*、dialogue_*、sfx_play、tex_bind、physics_overlap）；
//! - [`media`]：.bf 媒体层与 modelflowpoint.dll 运行时加载；
//! - [`physics`]：AABB 重叠查询。

pub mod libs;
pub mod media;
pub mod modules;
pub mod node;
pub mod physics;
pub mod private_stmt;

/// ABI 版本。宿主用它判断接口是否可用；旧版导出 `sf_version` 保留为同一值。
#[no_mangle]
pub extern "C" fn sf_abi_version() -> u32 {
    2
}

/// 旧接口名（旧运行时调用），与 [`sf_abi_version`] 同义。
#[no_mangle]
pub extern "C" fn sf_version() -> u32 {
    2
}

const STAGE_NAMES: [&str; 6] = [
    "农村土路",
    "砖窑厂",
    "钢铁厂",
    "河谷阵地",
    "城墙外围",
    "指挥中枢",
];

/// 每关敌人配额：第 1 关 8 台，每关 +2，上限 20。
#[no_mangle]
pub extern "C" fn sf_enemy_quota(stage: u32) -> u32 {
    (8 + stage.saturating_sub(1) * 2).min(20)
}

#[no_mangle]
pub extern "C" fn sf_stage_count() -> u32 {
    STAGE_NAMES.len() as u32
}

#[no_mangle]
pub extern "C" fn sf_stage_name(stage: u32) -> *const u8 {
    if stage == 0 || stage as usize > STAGE_NAMES.len() {
        return std::ptr::null();
    }
    STAGE_NAMES[stage as usize - 1].as_ptr()
}

#[no_mangle]
pub extern "C" fn sf_stage_name_len(stage: u32) -> u32 {
    if stage == 0 || stage as usize > STAGE_NAMES.len() {
        return 0;
    }
    STAGE_NAMES[stage as usize - 1].len() as u32
}

/// 玩家基础参数：速度 / 开火冷却（毫秒），由驱动层统一调平衡。
#[no_mangle]
pub extern "C" fn sf_player_speed() -> u32 {
    96
}

#[no_mangle]
pub extern "C" fn sf_player_fire_ms() -> u32 {
    420
}
