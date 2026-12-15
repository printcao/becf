//! 统一脚本宿主（D 线）：节点 / 媒体 / 物理 / 对话 / 输入 / JSON / 日志。
//!
//! 多语言后端（BECF / C# / Lua / Python，按扩展名经后端注册表选择）共用这一套
//! 宿主能力，不在每个游戏或每种语言里各写一份。游戏层（如 becf-engine）实现
//! [`GameHost`]，把调用转发到 Secondaryflow.dll（运行时加载）与自身状态。
//!
//! BECF 后端通过 [`BecfHost`] 实现 `becf_script::Host`；其它后端由 B 线的
//! 统一注册表把同一组 [`GameHost`] 方法暴露成各自语言的绑定。
//!
//! 所有方法都不得 panic：SF 缺失 / 媒体不可用 / 脚本错误时返回安全默认值，
//! 游戏保留节点默认行为（docs/port/00 第 7、9 节）。

use becf_script::{Host, Value};

/// 游戏层提供给脚本的宿主能力。全部带默认空实现，便于只实现其中一部分。
pub trait GameHost {
    /// 日志：level 0=info 1=warn 2=error。
    fn host_log(&mut self, _level: u8, _msg: &str) {}

    // ── 节点（转发 SF 私有语句 / 节点 C ABI） ──
    fn node_move(&mut self, _id: u32, _x: f32, _y: f32, _z: f32, _yaw: f32) -> i32 {
        0
    }
    fn node_set(&mut self, _id: u32, _key: &str, _value: &str) -> i32 {
        0
    }
    fn node_get(&mut self, _id: u32, _key: &str) -> String {
        String::new()
    }
    fn node_find(&mut self, _name: &str) -> u32 {
        0
    }

    // ── 脚本化世界几何（BECF 场景构建） ──────────────────────────────────────
    // 设计口径：Rust 只提供“画一个盒子/圆柱/球/…、建组、材质表、碰撞边界”等
    // 通用设施；任何家具的尺寸/位置/颜色常量都由 BECF 脚本照抄原作，Rust 不写。
    /// 清空脚本构建的动态节点（start 幂等重建用）。
    fn world_clear(&mut self) {}
    /// 玩家活动边界（XZ），由场景脚本按原作房间尺寸设置。
    fn world_bounds(&mut self, _min_x: f32, _max_x: f32, _min_z: f32, _max_z: f32) {}
    /// 注册材质名→颜色/表面/细节强度；返回材质句柄（名字符串）。
    fn mat_define(&mut self, _name: &str, _color: u32, _surface: &str, _detail: f32) -> String {
        String::new()
    }
    /// 建组：parent=0 为根；ry 绕 Y；opts 可含 s（均匀缩放）或 sx/sy/sz。
    fn node_group(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _ry: f32,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 盒体：w/h/d 为全尺寸（非半边长）；mat 为材质句柄/十六进制/材质字典；
    /// opts 可含 rx/ry/rz、sx/sy/sz、collider、emissive、strength。
    #[allow(clippy::too_many_arguments)]
    fn node_box(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _w: f32,
        _h: f32,
        _d: f32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 圆柱/圆台（轴 Y）：r_top/r_bot/h，seg 边数。
    #[allow(clippy::too_many_arguments)]
    fn node_cyl(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _r_top: f32,
        _r_bot: f32,
        _h: f32,
        _seg: i32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 球：r，w_seg/h_seg 经纬分段。
    fn node_sphere(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _r: f32,
        _w_seg: i32,
        _h_seg: i32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 二十面体（原作 `home-parts.js:224 icoGeo`，detail=0 固定 20 面）：
    /// r 为外接球半径；opts 可含 rx/ry/rz、sx/sy/sz、collider、emissive、strength。
    fn node_ico(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _r: f32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 窗帘褶皱条 + 金色束带（源码 `journey-rooms.js:99-127` heavy / `:421-435` sheer）。
    ///
    /// 段数/尺寸/相位由 becf-engine `cloth.rs::curtain_folds` 生成；`kind` 为
    /// `"sheer"`/`"heavy"`；`main`/`alt`/`tie` 为材质句柄（sheer 的 alt 可与 main
    /// 相同）；`angle` 为帘组绕 Y 旋转（heavy panel）。返回帘组节点 id。
    #[allow(clippy::too_many_arguments)]
    fn node_curtain(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _w: f32,
        _h: f32,
        _kind: &str,
        _angle: f32,
        _main: &Value,
        _alt: &Value,
        _tie: &Value,
    ) -> u32 {
        0
    }
    /// 圆锥（轴 Y，顶点朝上）。
    fn node_cone(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _r: f32,
        _h: f32,
        _seg: i32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 圆环（XY 平面，环面法线 +Z，与原作 torus 一致）。
    fn node_torus(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _r: f32,
        _tube: f32,
        _r_seg: i32,
        _t_seg: i32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 两点间梁（原作 beam：截面 w×h、沿两点连线的盒体）。
    #[allow(clippy::too_many_arguments)]
    fn node_beam(
        &mut self,
        _parent: u32,
        _x0: f32,
        _y0: f32,
        _z0: f32,
        _x1: f32,
        _y1: f32,
        _z1: f32,
        _w: f32,
        _h: f32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 环形段（原作 `home-parts.js:105 arcGeo`；脊瓦/瓦垄）。
    /// r0/r1 为轴向两端半径，len 轴向长度，a0/a1 起止角，seg 弧段数，
    /// cap 为 z=len 端扇盖；mat/opts 与其它 node_* 一致。
    #[allow(clippy::too_many_arguments)]
    fn node_arc(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _r0: f32,
        _r1: f32,
        _len: f32,
        _a0: f32,
        _a1: f32,
        _seg: i32,
        _cap: bool,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 旋转体（原作 `home-parts.js:404 potGeo`）。
    /// profile 为 `[[r,y],...]` 点列，seg 径向段数。
    fn node_lathe(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _profile: &Value,
        _seg: i32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 2D 轮廓沿 +Z 拉伸（原作 `journey-rooms.js:586 ExtrudeGeometry`）。
    /// contour 为 `[[x,y],...]` 闭合轮廓，depth 为拉伸厚度。
    fn node_extrude(
        &mut self,
        _parent: u32,
        _x: f32,
        _y: f32,
        _z: f32,
        _contour: &Value,
        _depth: f32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 锁定/解锁固定相机（截图机位用；ex..tz 为眼位与注视点）。
    fn camera_set(
        &mut self,
        _ex: f32,
        _ey: f32,
        _ez: f32,
        _tx: f32,
        _ty: f32,
        _tz: f32,
    ) {
    }

    // ── 节点空间/元数据查询（纯宿主设施；“是否可交互/该不该打开”由脚本判定） ──
    /// 当前最近的可交互节点 id（空间查询，半径由引擎配置提供）；无则空串。
    fn nearest_interact_id(&self) -> String {
        String::new()
    }
    /// 玩家到指定节点的 XZ 距离（米）。
    fn node_distance(&self, _id: &str) -> f64 {
        0.0
    }
    /// 节点显示标签（场景 `label`）。
    fn node_label(&self, _id: &str) -> String {
        String::new()
    }
    /// 节点绑定的对话块 id（场景 `talk`）；无则空串。
    fn node_dialogue_id(&self, _id: &str) -> String {
        String::new()
    }
    /// 节点世界坐标的 JSON 数组 `[x,y,z]`（供玩法脚本拼装 `ui.markers`）。
    ///
    /// 几何/坐标归引擎（F 线房间脚本），任务脚本不硬编码家具坐标；
    /// 节点不存在时返回 `"[]"`。默认空数组，保证其它 `GameHost` 实现无需改动。
    fn node_pos_json(&self, _id: &str) -> String {
        "[]".to_string()
    }

    // ── 对话通道（SF 私有语句 dialogue_open/close） ──
    fn dialogue_open(&mut self, _text_id: &str) {}
    fn dialogue_close(&mut self) {}
    /// 对话是否打开（渲染/状态查询）。
    fn dialogue_active(&self) -> bool {
        false
    }
    /// 推进对话打字机/翻页。返回：
    /// `"typing"`（当前句未打完，本次先补全）、`"next"`（已翻到下一句）、
    /// `"end"`（最后一句已完成，由脚本决定 close/置旗标）、`"none"`（无对话）。
    fn dialogue_advance(&mut self) -> String {
        "none".to_string()
    }

    // ── 任务旗标（脚本状态；引擎不解释旗标含义） ──
    fn flag_set(&mut self, _key: &str, _value: f64) {}
    fn flag_get(&self, _key: &str) -> f64 {
        0.0
    }

    /// 脚本发射命名事件（引擎在帧末派发给同名 `on <name>` 绑定）。
    fn emit(&mut self, _name: &str, _args: &[Value]) {}

    // ── 音效请求（M1.3 无音频后端，仅记录） ──
    fn sfx_play(&mut self, _name: &str) {}

    // ── 物理：两个 6 分量 AABB（min3+max3）是否重叠 ──
    fn physics_overlap(&self, _a: [f32; 6], _b: [f32; 6]) -> bool {
        false
    }

    // ── 地形高度场查询（游戏层实现，脚本侧 `terrain_*`） ─────────────────────
    // 口径：引擎只暴露查询，地形数据与公式在游戏层（becf-engine::ground，逐行
    // `world/ground.js`）；地形**形状/草分布/色带**由 `.becf` 脚本决定。
    fn terrain_height(&self, _x: f32, _z: f32) -> f32 {
        0.0
    }
    fn terrain_base(&self, _x: f32, _z: f32) -> f32 {
        0.0
    }
    fn terrain_natural(&self, _x: f32, _z: f32) -> f32 {
        0.0
    }
    fn terrain_ground(&self, _x: f32, _z: f32, _y: f32, _step: f32) -> f32 {
        0.0
    }
    fn terrain_is_water(&self, _x: f32, _z: f32) -> bool {
        false
    }
    /// 按地形高度场铺一块网格地面。`step` 为采样间距（米）。
    #[allow(clippy::too_many_arguments)]
    fn node_terrain_patch(
        &mut self,
        _parent: u32,
        _x: f32,
        _z: f32,
        _w: f32,
        _d: f32,
        _step: f32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }
    /// 按可复现 `seed` 撒草/花/小石（数量 = density × 面积，位置按哈希抖动）。
    #[allow(clippy::too_many_arguments)]
    fn grass_scatter(
        &mut self,
        _parent: u32,
        _x: f32,
        _z: f32,
        _w: f32,
        _d: f32,
        _density: f32,
        _seed: u32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }

    /// 环形草毯（高密度草叶批）：原作 `world/flora/grass.js:564` RINGS 的宿主入口。
    /// 默认实现返回 parent（引擎侧无草叶能力时静默退化；becf-engine 内已实现）。
    #[allow(clippy::too_many_arguments)]
    fn grass_rings(
        &mut self,
        parent: u32,
        _cx: f32,
        _cz: f32,
        _r_in: f32,
        _r_out: f32,
        _s: f32,
        _b: f32,
        _segs: i32,
        _seed: u32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        parent
    }

    /// 远景地形环（静态分块低模）：地平线/远山用。参数 = (中心 x, 中心 z, rIn, rOut,
    /// 块边长, 每块四边形数, 材质, 选项)。召回 parent 表示引擎侧无该能力。
    #[allow(clippy::too_many_arguments)]
    fn terrain_ring(
        &mut self,
        parent: u32,
        _cx: f32,
        _cz: f32,
        _r_in: f32,
        _r_out: f32,
        _chunk: f32,
        _quads: i32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        parent
    }

    /// 一块平铺地面（可站立地板）。`y=0`/非有限值时取地形高度 `height_at(x,z)`。
    /// 宿主只生成 2×2 HeightField，不实现任何地形公式。
    #[allow(clippy::too_many_arguments)]
    fn node_ground(
        &mut self,
        _parent: u32,
        _x: f32,
        _z: f32,
        _w: f32,
        _d: f32,
        _y: f32,
        _mat: &Value,
        _opts: &Value,
    ) -> u32 {
        0
    }

    // ── 站点件：franSwing 秋千 / trialRocks 石板巨石（journey-rooms.js:727-801）──
    //
    // 它们和 node_* 原语的区别：原作里是 `Site`（builders/kit.js:150-200）——自带世界坐标原点、
    // 显式 `colCyl/colBox` 碰撞、并含地形高度采样（`heightAt`）。宿主把整套站点合成**一次**调用，
    // 内部自己取地形高度、自己出碰撞 dict，脚本侧只给站点锚点。
    // 默认实现返回 parent（引擎侧无该能力时静默退化；becf-engine 内已实现）。

    /// 秋千树（`journey-rooms.js:727-768`，站点 `franSwing` 世界 `(2030,-8)`）。
    /// 返回站点 group id。
    fn swing_tree(&mut self, parent: u32, _cx: f32, _cz: f32) -> u32 {
        parent
    }

    /// 岩石家族站点 `trialRocks`（`journey-rooms.js:774-801`，站点世界 `(2100,-84)`）。
    /// 每块石头走 `siteRock`（真读雕塑 GLB，`world/rock-family.js:144-162`），带 `colCyl`。
    fn trial_rocks(&mut self, parent: u32) -> u32 {
        parent
    }

    // ── 媒体（SF 媒体层；路径只在 SF 装载入口配置里） ──
    fn media_open(&mut self, _volume: &str) -> u64 {
        0
    }
    fn media_model(&mut self, _volume_handle: u64, _seg_index: u32) -> u64 {
        0
    }

    // ── 输入：返回 (move_x, move_y)，已按相机朝向归一化由游戏负责 ──
    fn input_axis(&self) -> (f32, f32) {
        (0.0, 0.0)
    }

    /// 脚本请求退出运行模式（可选）。
    fn request_exit(&mut self) {}

    // ── 黑板（docs/port/00 第 11 节）：BECF 写 world.*，Lua 写 ui.* ──
    fn bb_set_world(&mut self, _key: &str, _value: &Value) {}
    fn bb_get_world(&self, _key: &str) -> Value {
        Value::Nil
    }
    fn bb_set_ui(&mut self, _key: &str, _value: &Value) {}
    fn bb_get_ui(&self, _key: &str) -> Value {
        Value::Nil
    }
    /// 读 `ai.*` 引擎投影（self_x/target_x/dist/hp…）。Lua/Python 决策端只读。
    fn bb_get_ai(&self, _key: &str) -> Value {
        Value::Nil
    }

    /// 3D→2D 投影：返回 [screen_x, screen_y, visible]（像素坐标/是否在视锥内）。
    /// 仅 BECF（3D 玩法）可调用；Lua 不碰世界坐标。
    ///
    /// 实现走 [`crate::projection`] 的当前视图快照（渲染端每帧发布的那张 MVP），
    /// 所以 2D 正交与 3D 透视**同一份代码**；没有相机时返回全 0、`visible=0`。
    fn world_to_screen(&self, x: f32, y: f32, z: f32) -> [f64; 3] {
        crate::projection::world_to_screen_current([x, y, z])
    }

    /// 屏幕→世界（`world_to_screen` 的反函数）：返回 `[wx, wy, wz]`。
    ///
    /// * 2D（正交相机）：返回该像素对应的地平面点 `[x, y, 0]`，`depth` 被忽略；
    /// * 3D（透视相机）：沿该像素视线取 `depth` 处，`depth=None` → 相机近平面。
    ///
    /// 无相机/无快照时返回 `[0,0,0]`（与 `world_to_screen` 的 `visible=0` 对称，
    /// 不伪造坐标）。
    fn screen_to_world(&self, sx: f32, sy: f32, depth: Option<f32>) -> [f64; 3] {
        crate::projection::screen_to_world_current(sx, sy, depth)
    }

    // 玩法常用 world.* 快捷写入口（内部仍走黑板）。
    fn set_health(&mut self, _v: f64) {}
    fn set_score(&mut self, _v: f64) {}
    fn set_prompt(&mut self, _s: &str) {}

    // ── gameplay 宿主导出·批 A（docs/port/gameplay/spec-A.md，2026-12-12）────────
    // 口径：名字扁平 snake_case，语义逐行对原作 JS；缺参/`nil` 与 JS `undefined` 同义。
    // 默认体一律是“引擎无该能力”的诚实退化（0/false/空表），**不是**假实现：
    // becf-engine 内逐条覆写；哪个宿主没覆写，脚本侧能立刻看出返回值不对。

    /// `G.time.t`（core/game.js:20 / boot.js:407-412）：暂停冻结、受顿帧/慢动作缩放的
    /// 累计游戏秒。缺省 0（源码初值），不得返回 nil。
    fn time_now(&self) -> f64 {
        0.0
    }
    /// `G.time.real`（boot.js:412 `T.real += rdt`）：不缩放、暂停也走的真实秒。
    /// `report_error` 的时间戳用它，不是 `t`。
    fn real_now(&self) -> f64 {
        0.0
    }

    /// `G.world.groundAt(x, z, yHint)`（world/ground.js:489-500）：地形与可踏平台的
    /// 最高顶面；`y_hint` 之上超过 `step` 的平台忽略。`y_hint=None` = JS `undefined`
    /// → 内部默认 `Infinity`（取最高可站顶面）；`step` 默认 0.7。
    fn world_ground_at(&mut self, _x: f64, _z: f64, _y_hint: Option<f64>, _step: f64) -> f64 {
        0.0
    }

    /// `G.world.isWater(x, z)`（world/ground.js:622）：地形高度低于海面 0.9 m 才算深水。
    fn world_is_water(&mut self, _x: f64, _z: f64) -> bool {
        false
    }

    /// `G.world.anchor(id)`（world/ground.js:655-660 + data/world.js:84-126）：
    /// 返回锚点地面坐标 `[x, y, z]`（y 由锚点 xz 的地形/floor 解析）；未知 id
    /// 返回 `None`（JS 侧是零向量 + 告警，零向量回退由调用方决定并记日志）。
    fn world_anchor(&mut self, _id: &str) -> Option<[f64; 3]> {
        None
    }

    /// `G.player` 只读快照（player/player.js:61-73）：至少含
    /// `hp/maxHp/mana/maxMana/dead/pos:[x,y,z]/yaw/grounded/onBroom`。
    fn player_state(&mut self) -> Value {
        Value::Nil
    }

    /// `P.heal(n)`（player/player.js:188-199）：死亡或 `n<=0` 返回 0；否则夹到 maxHp，
    /// 返回实际回复量（并应触发 `player:healed` 事件与 `fx.burst('heal')`）。
    fn player_heal(&mut self, _n: f64) -> f64 {
        0.0
    }

    /// `P.addMana(n)`（player/player.js:201）：仅 `n>0` 加蓝并夹到 maxMana，返回当前蓝量。
    fn add_mana(&mut self, _n: f64) -> f64 {
        0.0
    }

    /// `P.spendMana(n)`（player/player.js:200）：`!(n>=0)` 或余额不足（1e-6 容差）→ false；
    /// 否则扣减并夹 0 返回 true。死亡不拦截（与 heal 不同）。
    fn spend_mana(&mut self, _n: f64) -> bool {
        false
    }

    /// `G.interact.add(spec)`（core/interact.js:29-33）：注册动态交互热点，返回可移除句柄
    /// （0 = 注册失败）。spec 为表：`{id?, x,y,z, r?, label?, priority?, broom?, enabled?}`。
    fn interact_add(&mut self, _spec: &Value) -> u32 {
        0
    }
    /// `interact.remove(handle)`（core/interact.js:29-33 的反向操作）：返回是否移除。
    fn interact_remove(&mut self, _handle: u32) -> bool {
        false
    }

    /// `G.ui.toast(text, opts)`（ui/ui.js:67 → ui/stage.js:165-180）：左上纸片提示，
    /// **存活 4 条、等待队列 12 条**，时长缺省 3 s（下限 0.8 s）。返回是否入队。
    fn ui_toast(&mut self, _text: &str, _opts: &Value) -> bool {
        false
    }

    /// `G.reportError(scope, err)`（core/game.js:60-66）：按 `where+message` 去重计数，
    /// 首条入 `G.errors` 并 `console.error`；返回去重后的当前计数。
    fn report_error(&mut self, _scope: &str, _err: &str) -> f64 {
        0.0
    }

    // ── AI 意图队列（00 第 11 节）：Lua/Python 决策写 ai.intent，
    // BECF/C# 执行器消费；消费后清除。 ──
    fn ai_consume_intent(&mut self) -> String {
        String::new()
    }
    /// 决策端（Lua/Python）把一条意图入队（下一帧对执行端可见）。
    /// `name` 如 move_to/attack/flee，`args` 为标量参数。
    fn ai_push_intent(&mut self, _name: &str, _args: &[Value]) {}
    fn ai_move_to(&mut self, _x: f32, _z: f32) {}
    fn ai_move_forward(&mut self, _dist: f32) {}
    fn ai_attack(&mut self, _target: &str) {}
    fn ai_flee(&mut self) {}

    // ── gameplay 宿主导出·批 B（docs/port/gameplay/spec-B.md，2026-12-12）────────
    // 口径：名字扁平 snake_case；坐标 [x,y,z] 米、时间秒；缺参/nil 与 JS undefined 同义。
    // 默认体是“引擎无该能力”的诚实退化（Nil/0/false/空），becf-engine 内逐条覆写。

    /// `G.fx.burst(name,pos,opts)`（fx/fx.js:302）：一次性粒子爆发，无返回值。
    fn fx_burst(&mut self, _name: &str, _pos: &Value, _opts: &Value) {}
    /// `G.fx.beam(spec)`（fx/fx.js:401）：返回句柄 Map `{id,removed}`；槽满时
    /// `removed=true` 且不入池。配套 `fx_beam_set/remove`。
    fn fx_beam(&mut self, _spec: &Value) -> Value {
        Value::Nil
    }
    /// 光束改端点（fx.js:267 `set(from,to)`；nil 端保留原值）。
    fn fx_beam_set(&mut self, _id: u64, _from: &Value, _to: &Value) -> bool {
        false
    }
    /// 光束开始淡出（fx.js:273 `remove()`；0.18s 后真正释放槽位）。
    fn fx_beam_remove(&mut self, _id: u64) -> bool {
        false
    }
    /// `G.fx.emitter(name,opts)`（fx/fx.js:321）：持续发射器句柄。
    fn fx_emitter(&mut self, _name: &str, _opts: &Value) -> Value {
        Value::Nil
    }
    fn fx_emitter_stop(&mut self, _id: u64) -> bool {
        false
    }
    fn fx_emitter_remove(&mut self, _id: u64) -> bool {
        false
    }
    /// `G.fx.trail(opts)`（fx/fx.js:333）：带状拖尾句柄；池满返回冻结空句柄。
    fn fx_trail(&mut self, _opts: &Value) -> Value {
        Value::Nil
    }
    fn fx_trail_push(&mut self, _id: u64, _pos: &Value) -> bool {
        false
    }
    fn fx_trail_stop(&mut self, _id: u64) -> bool {
        false
    }
    fn fx_trail_remove(&mut self, _id: u64) -> bool {
        false
    }

    /// `G.audio.sfx(name,opts)`（audio/audio.js:268）：opts 支持
    /// `vol/pos/pitch/delay/key/cd`；返回 voice 句柄 Map，被冷却/距离/抢占丢弃时 Nil。
    /// 注意源没有 `loop` 选项，循环音走独立的 `audio_loop`（本批未导出）。
    fn sfx(&mut self, _name: &str, _opts: &Value) -> Value {
        Value::Nil
    }

    /// `G.events.emit(name,payload)`（core/events.js:15）：单 payload 事件。
    /// Engine 实现为帧末延迟队列（与 `emit` 同一通道）。
    fn events_emit(&mut self, _name: &str, _payload: &Value) {}

    /// `G.life.spawn(kind,x,z,force)`（world/life.js:32）：第 4 参源名 `force`
    /// （强制落点/24 次尝试），不是持久化；返回组句柄 Map，未知 kind 为 Nil。
    fn life_spawn(&mut self, _kind: &str, _x: f64, _z: f64, _force: bool) -> Value {
        Value::Nil
    }

    /// `G.spells.shoot(ctx)`（spells/spells.js:425）：投射物句柄 Map；无 origin 返回 Nil。
    fn spells_shoot(&mut self, _ctx: &Value) -> Value {
        Value::Nil
    }
    /// `G.spells.cast(ctx)`（spells/spells.js:192）：施法句柄 Map；未知法术返回 Nil。
    /// `duration` 缺省/nil = JS undefined（玩家光束在 beams.js:50 为 Infinity）。
    fn spells_cast(&mut self, _ctx: &Value) -> Value {
        Value::Nil
    }

    /// 按敌人 id 读字段（源无 id→对象注册表，`G.combat.enemies` 是数组；
    /// 注册表由宿主自建）。未知 id/字段返回 Nil。
    fn enemy_get(&self, _id: u64, _field: &str) -> Value {
        Value::Nil
    }
    /// 按名调用敌人方法（源无动态分发；白名单：stun/stop_attack/face/empower/
    /// center_out 等）。未知 id/方法/参数返回 Nil。
    fn enemy_call(&mut self, _id: u64, _method: &str, _args: &[Value]) -> Value {
        Value::Nil
    }

    /// `G.hitstop(sec=0.06,scale=0.05)`（core/game.js:58）：剩余时间取 max，
    /// 缩放系数覆盖；帧循环按剩余时间乘 scale 并递减（boot.js:410）。
    fn hitstop(&mut self, _sec: f64, _scale: f64) {}

    /// `G.world.raycastGround(o,d,max,step=0.75)`（world/ground.js:613）：
    /// 步进射线，返回首个地面采样的回退距离（米）；未命中返回 max。
    fn world_raycast_ground(
        &self,
        _o: [f64; 3],
        _d: [f64; 3],
        _max: f64,
        _step: f64,
    ) -> f64 {
        _max
    }

    /// 消费库侧返回的 effects 描述符数组（`{"t":"fx_burst",...}`），
    /// 逐项执行；返回成功执行的条数。未知 `t` 跳过并计数（不静默吞掉）。
    fn consume_effects(&mut self, _effects: &Value) -> u32 {
        0
    }

    /// `G.ui.setMarkers(list, layer='main')`（src/ui/hud.js:581）：按层整体替换，
    /// 层内条目按 hud.js:576-608 归一后合并进黑板 `ui.markers`（HUD 投影读这条）。
    /// 返回该层替换后的条目数（无 pos 的条目被丢弃，不计入）。
    fn ui_set_markers(&mut self, _list: &Value, _layer: &str) -> u32 {
        0
    }

    /// tick 内 effects 的**临时**入队口（GAP-B-01 绕行）：脚本在 `on tick` 里显式
    /// 把描述符数组推进宿主队列，宿主在帧末统一 `consume_effects`。
    /// 之所以需要这一层：`dispatch_event → registry.run_event_args` 只回
    /// `Option<String>`，`on tick` 的返回值到不了宿主，无法自动取回（禁改文件）。
    /// 返回入队条数（0 表示非数组/被丢弃）。
    fn effects_queue(&mut self, _effects: &Value) -> u32 {
        0
    }
}

/// BECF 脚本宿主：把 `node_*` / `dialogue_*` / `sfx_play` / `physics_overlap` /
/// `media_*` / `log` / `input_axis` 等调用分派到 [`GameHost`]。
///
/// 未识别的函数返回 `Value::Nil`（与旧宿主一致），不报错中断 VM。
pub struct BecfHost<'a> {
    pub game: &'a mut dyn GameHost,
}

impl<'a> BecfHost<'a> {
    pub fn new(game: &'a mut dyn GameHost) -> Self {
        Self { game }
    }

    fn f32_arg(args: &[Value], i: usize) -> f32 {
        args.get(i).map(|v| v.num() as f32).unwrap_or(0.0)
    }

    fn str_arg(args: &[Value], i: usize) -> String {
        args.get(i).map(Value::as_str).unwrap_or_default()
    }

    /// 取 `[x,y,z]` 数组参数；非数组/长度不足返回 None。
    fn vec3_arg(args: &[Value], i: usize) -> Option<[f64; 3]> {
        let Value::Arr(a) = args.get(i)? else {
            return None;
        };
        let b = a.borrow();
        if b.len() < 3 {
            return None;
        }
        Some([b[0].num(), b[1].num(), b[2].num()])
    }
}

impl Host for BecfHost<'_> {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        match name {
            "node_move" => {
                let id = Self::f32_arg(args, 0) as u32;
                let code = self.game.node_move(
                    id,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                );
                Value::Num(code as f64)
            }
            "node_set" => {
                let id = Self::f32_arg(args, 0) as u32;
                let key = Self::str_arg(args, 1);
                let val = Self::str_arg(args, 2);
                Value::Num(self.game.node_set(id, &key, &val) as f64)
            }
            "node_get" => {
                let id = Self::f32_arg(args, 0) as u32;
                let key = Self::str_arg(args, 1);
                Value::Str(self.game.node_get(id, &key))
            }
            "node_find" => {
                let name = Self::str_arg(args, 0);
                Value::Num(self.game.node_find(&name) as f64)
            }
            // ── 地形高度场（world/ground.js；形状在脚本，数值在游戏层） ──
            "terrain_height" => Value::Num(
                self.game
                    .terrain_height(Self::f32_arg(args, 0), Self::f32_arg(args, 1)) as f64,
            ),
            "terrain_base" => Value::Num(
                self.game
                    .terrain_base(Self::f32_arg(args, 0), Self::f32_arg(args, 1)) as f64,
            ),
            "terrain_natural" => Value::Num(
                self.game
                    .terrain_natural(Self::f32_arg(args, 0), Self::f32_arg(args, 1)) as f64,
            ),
            "terrain_ground" => Value::Num(
                self.game.terrain_ground(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                ) as f64,
            ),
            "terrain_is_water" => Value::Bool(
                self.game
                    .terrain_is_water(Self::f32_arg(args, 0), Self::f32_arg(args, 1)),
            ),
            "node_terrain_patch" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(self.game.node_terrain_patch(
                    parent,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                    &args.get(6).cloned().unwrap_or(Value::Nil),
                    &args.get(7).cloned().unwrap_or(Value::Nil),
                ) as f64)
            }
            "grass_scatter" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(self.game.grass_scatter(
                    parent,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                    Self::f32_arg(args, 6) as u32,
                    &args.get(7).cloned().unwrap_or(Value::Nil),
                    &args.get(8).cloned().unwrap_or(Value::Nil),
                ) as f64)
            }
            "grass_rings" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(self.game.grass_rings(
                    parent,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                    Self::f32_arg(args, 6),
                    Self::f32_arg(args, 7) as i32,
                    Self::f32_arg(args, 8) as u32,
                    &args.get(9).cloned().unwrap_or(Value::Nil),
                    &args.get(10).cloned().unwrap_or(Value::Nil),
                ) as f64)
            }
            "terrain_ring" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(self.game.terrain_ring(
                    parent,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                    Self::f32_arg(args, 6) as i32,
                    &args.get(7).cloned().unwrap_or(Value::Nil),
                    &args.get(8).cloned().unwrap_or(Value::Nil),
                ) as f64)
            }
            "swing_tree" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(
                    self.game
                        .swing_tree(parent, Self::f32_arg(args, 1), Self::f32_arg(args, 2))
                        as f64,
                )
            }
            "trial_rocks" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(self.game.trial_rocks(parent) as f64)
            }
            "node_ground" => {
                let parent = Self::f32_arg(args, 0) as u32;
                Value::Num(self.game.node_ground(
                    parent,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                    &args.get(6).cloned().unwrap_or(Value::Nil),
                    &args.get(7).cloned().unwrap_or(Value::Nil),
                ) as f64)
            }
            // ── 脚本化世界几何（通用图元；家具常量全部在 BECF 侧） ──
            "world_clear" => {
                self.game.world_clear();
                Value::Bool(true)
            }
            "world_bounds" => {
                self.game.world_bounds(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                );
                Value::Bool(true)
            }
            "mat_define" => {
                let name = Self::str_arg(args, 0);
                let color = Self::f32_arg(args, 1) as u32;
                let surface = Self::str_arg(args, 2);
                let detail = Self::f32_arg(args, 3);
                Value::Str(self.game.mat_define(&name, color, &surface, detail))
            }
            "node_group" => Value::Num(self.game.node_group(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                args.get(5).unwrap_or(&Value::Nil),
            ) as f64),
            "node_box" => Value::Num(self.game.node_box(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5),
                Self::f32_arg(args, 6),
                args.get(7).unwrap_or(&Value::Nil),
                args.get(8).unwrap_or(&Value::Nil),
            ) as f64),
            "node_cyl" => Value::Num(self.game.node_cyl(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5),
                Self::f32_arg(args, 6),
                Self::f32_arg(args, 7) as i32,
                args.get(8).unwrap_or(&Value::Nil),
                args.get(9).unwrap_or(&Value::Nil),
            ) as f64),
            "node_sphere" => Value::Num(self.game.node_sphere(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5) as i32,
                Self::f32_arg(args, 6) as i32,
                args.get(7).unwrap_or(&Value::Nil),
                args.get(8).unwrap_or(&Value::Nil),
            ) as f64),
            "node_ico" => Value::Num(self.game.node_ico(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                args.get(5).unwrap_or(&Value::Nil),
                args.get(6).unwrap_or(&Value::Nil),
            ) as f64),
            "node_curtain" => {
                // A3：窗帘褶皱条+束带（journey-rooms.js:99-127/:421-435）。
                let kind = Self::str_arg(args, 6);
                Value::Num(self.game.node_curtain(
                    Self::f32_arg(args, 0) as u32,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                    &kind,
                    Self::f32_arg(args, 7),
                    args.get(8).unwrap_or(&Value::Nil),
                    args.get(9).unwrap_or(&Value::Nil),
                    args.get(10).unwrap_or(&Value::Nil),
                ) as f64)
            }
            "node_cone" => Value::Num(self.game.node_cone(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5),
                Self::f32_arg(args, 6) as i32,
                args.get(7).unwrap_or(&Value::Nil),
                args.get(8).unwrap_or(&Value::Nil),
            ) as f64),
            "node_torus" => Value::Num(self.game.node_torus(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5),
                Self::f32_arg(args, 6) as i32,
                Self::f32_arg(args, 7) as i32,
                args.get(8).unwrap_or(&Value::Nil),
                args.get(9).unwrap_or(&Value::Nil),
            ) as f64),
            "node_beam" => Value::Num(self.game.node_beam(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5),
                Self::f32_arg(args, 6),
                Self::f32_arg(args, 7),
                Self::f32_arg(args, 8),
                args.get(9).unwrap_or(&Value::Nil),
                args.get(10).unwrap_or(&Value::Nil),
            ) as f64),
            "node_arc" => Value::Num(self.game.node_arc(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                Self::f32_arg(args, 4),
                Self::f32_arg(args, 5),
                Self::f32_arg(args, 6),
                Self::f32_arg(args, 7),
                Self::f32_arg(args, 8),
                Self::f32_arg(args, 9) as i32,
                args.get(10).map(|v| v.truthy()).unwrap_or(true),
                args.get(11).unwrap_or(&Value::Nil),
                args.get(12).unwrap_or(&Value::Nil),
            ) as f64),
            "node_lathe" => Value::Num(self.game.node_lathe(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                args.get(4).unwrap_or(&Value::Nil),
                Self::f32_arg(args, 5) as i32,
                args.get(6).unwrap_or(&Value::Nil),
                args.get(7).unwrap_or(&Value::Nil),
            ) as f64),
            "node_extrude" => Value::Num(self.game.node_extrude(
                Self::f32_arg(args, 0) as u32,
                Self::f32_arg(args, 1),
                Self::f32_arg(args, 2),
                Self::f32_arg(args, 3),
                args.get(4).unwrap_or(&Value::Nil),
                Self::f32_arg(args, 5),
                args.get(6).unwrap_or(&Value::Nil),
                args.get(7).unwrap_or(&Value::Nil),
            ) as f64),
            "camera_set" => {
                self.game.camera_set(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                    Self::f32_arg(args, 4),
                    Self::f32_arg(args, 5),
                );
                // 相机眼位即听者位置：3D 音效衰减以此为准（sfx_play_3d）。
                crate::audio::set_listener(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                );
                Value::Bool(true)
            }
            "nearest_interact_id" => Value::Str(self.game.nearest_interact_id()),
            "node_distance" => {
                Value::Num(self.game.node_distance(&Self::str_arg(args, 0)))
            }
            "node_label" => Value::Str(self.game.node_label(&Self::str_arg(args, 0))),
            "node_dialogue_id" => {
                Value::Str(self.game.node_dialogue_id(&Self::str_arg(args, 0)))
            }
            "node_pos_json" => Value::Str(self.game.node_pos_json(&Self::str_arg(args, 0))),
            "dialogue_open" => {
                self.game.dialogue_open(&Self::str_arg(args, 0));
                Value::Bool(true)
            }
            "dialogue_close" => {
                self.game.dialogue_close();
                Value::Bool(true)
            }
            "dialogue_active" => Value::Bool(self.game.dialogue_active()),
            "dialogue_advance" => Value::Str(self.game.dialogue_advance()),
            "flag_set" => {
                self.game
                    .flag_set(&Self::str_arg(args, 0), Self::f32_arg(args, 1) as f64);
                Value::Bool(true)
            }
            "flag_get" => Value::Num(self.game.flag_get(&Self::str_arg(args, 0))),
            "emit" => {
                let name = Self::str_arg(args, 0);
                let rest: Vec<Value> = args.iter().skip(1).cloned().collect();
                self.game.emit(&name, &rest);
                Value::Bool(true)
            }
            "sfx_play" => {
                let name = Self::str_arg(args, 0);
                // ① 先交给游戏层（原有语义：engine 转发到 secondaryflow 记 last_sfx），
                // ② 再由引擎音频后端真正出声（2026-12-11 接通；设备/解码失败只记日志）。
                self.game.sfx_play(&name);
                crate::audio::play_sfx(&name);
                Value::Bool(true)
            }
            "sfx_play_3d" => {
                let name = Self::str_arg(args, 0);
                let ok = crate::audio::play_sfx_at(
                    &name,
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                    Self::f32_arg(args, 3),
                );
                Value::Bool(ok)
            }
            "audio_master" => {
                // 主音量（0..=2）：同时写混音器；越界夹紧由 set_master 负责。
                let v = Self::f32_arg(args, 0);
                let got = crate::audio::with_engine(|e| {
                    e.set_master(v);
                    e.master()
                })
                .unwrap_or(0.0);
                Value::Num(got as f64)
            }
            "audio_stop_all" => {
                let _ = crate::audio::with_engine(|e| e.stop_all());
                Value::Bool(true)
            }
            "audio_atten_ref" => {
                let v = crate::audio::set_atten_ref_dist(Self::f32_arg(args, 0));
                Value::Num(v as f64)
            }
            "physics_overlap" => {
                let mut a = [0.0f32; 6];
                let mut b = [0.0f32; 6];
                for i in 0..6 {
                    a[i] = Self::f32_arg(args, i);
                    b[i] = Self::f32_arg(args, i + 6);
                }
                Value::Bool(self.game.physics_overlap(a, b))
            }
            "media_open" => Value::Num(self.game.media_open(&Self::str_arg(args, 0)) as f64),
            "media_model" => {
                let h = Self::f32_arg(args, 0) as u64;
                let seg = Self::f32_arg(args, 1) as u32;
                Value::Num(self.game.media_model(h, seg) as f64)
            }
            "input_axis" => {
                let (x, _y) = self.game.input_axis();
                // 数组值在 BECF v0.2 可用；这里用两个 Num 不便表达，返回 x 并由脚本侧取 y。
                // 为保持简单，返回 x；需要二元组的脚本可改用 input_axis_x/y。
                Value::Num(x as f64)
            }
            "input_axis_x" => Value::Num(self.game.input_axis().0 as f64),
            "input_axis_y" => Value::Num(self.game.input_axis().1 as f64),
            // 2D 网格碰撞（2026-12-14 坠星之子移植）：像素 RPG 大地图的整格实心查询。
            // `grid_solid(x, y)`：世界坐标点是否实心（地图外算实心，走不出去）。
            // `grid_blocked(cx, cy, hw, hh)`：以 (cx,cy) 为中心、半尺寸 (hw,hh) 的
            // AABB 是否撞到实心格 —— 角色按轴分离调用它就能贴墙滑动。
            // 没有 `assets/world/collision.{json,bin}` 时两者都返回 false（退化为无碰撞）。
            "grid_solid" => Value::Bool(
                crate::grid_collision::load_for_project()
                    .map(|g| {
                        g.solid_at_units(Self::f32_arg(args, 0), Self::f32_arg(args, 1))
                    })
                    .unwrap_or(false),
            ),
            "grid_blocked" => Value::Bool(
                crate::grid_collision::load_for_project()
                    .map(|g| {
                        g.aabb_blocked_units(
                            Self::f32_arg(args, 0),
                            Self::f32_arg(args, 1),
                            Self::f32_arg(args, 2),
                            Self::f32_arg(args, 3),
                        )
                    })
                    .unwrap_or(false),
            ),
            "grid_size" => match crate::grid_collision::load_for_project() {
                Some(g) => {
                    let (w, h) = g.world_size_units();
                    Value::Str(format!("{w},{h}"))
                }
                None => Value::Str(String::new()),
            },
            "log" | "print" => {
                let msg = args
                    .iter()
                    .map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                self.game.host_log(0, &msg);
                Value::Bool(true)
            }
            "log_warn" => {
                let msg = args
                    .iter()
                    .map(|v| v.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                self.game.host_log(1, &msg);
                Value::Bool(true)
            }
            "request_exit" => {
                self.game.request_exit();
                Value::Bool(true)
            }
            "bb_set_world" => {
                let key = Self::str_arg(args, 0);
                if let Some(v) = args.get(1) {
                    self.game.bb_set_world(&key, v);
                }
                Value::Bool(true)
            }
            "bb_get_world" => {
                let key = Self::str_arg(args, 0);
                self.game.bb_get_world(&key)
            }
            "bb_set_ui" => {
                let key = Self::str_arg(args, 0);
                if let Some(v) = args.get(1) {
                    self.game.bb_set_ui(&key, v);
                }
                Value::Bool(true)
            }
            "bb_get_ui" => {
                let key = Self::str_arg(args, 0);
                self.game.bb_get_ui(&key)
            }
            "world_to_screen" => {
                let p = self.game.world_to_screen(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                    Self::f32_arg(args, 2),
                );
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(p[0]),
                    Value::Num(p[1]),
                    Value::Num(p[2]),
                ])))
            }
            // 屏幕→世界（`world_to_screen` 的反函数；2D 正交返回地平面点、
            // 3D 透视按 depth 取射线；depth 省略 = 相机近平面）。
            "screen_to_world" => {
                // 第 3 个参数可选：缺省（None/非数字）→ 近平面。
                let depth = args.get(2).and_then(|v| match v {
                    Value::Num(n) => Some(*n as f32),
                    _ => None,
                });
                let p = self.game.screen_to_world(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                    depth,
                );
                Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                    Value::Num(p[0]),
                    Value::Num(p[1]),
                    Value::Num(p[2]),
                ])))
            }
            "set_health" => {
                self.game.set_health(Self::f32_arg(args, 0) as f64);
                Value::Bool(true)
            }
            "set_score" => {
                self.game.set_score(Self::f32_arg(args, 0) as f64);
                Value::Bool(true)
            }
            "set_prompt" => {
                self.game.set_prompt(&Self::str_arg(args, 0));
                Value::Bool(true)
            }
            "ai_consume_intent" | "intent_next" => {
                Value::Str(self.game.ai_consume_intent())
            }
            "ai_move_to" => {
                self.game.ai_move_to(
                    Self::f32_arg(args, 0),
                    Self::f32_arg(args, 1),
                );
                Value::Bool(true)
            }
            "ai_move_forward" => {
                self.game.ai_move_forward(Self::f32_arg(args, 0));
                Value::Bool(true)
            }
            "ai_attack" => {
                self.game.ai_attack(&Self::str_arg(args, 0));
                Value::Bool(true)
            }
            "ai_flee" => {
                self.game.ai_flee();
                Value::Bool(true)
            }
            // ── gameplay 宿主导出·批 A（spec-A.md）────────────────────────────
            "time_now" => Value::Num(self.game.time_now()),
            "real_now" => Value::Num(self.game.real_now()),
            "world_ground_at" => {
                // 缺参 / nil = JS undefined → yHint 默认 Infinity；step 默认 0.7。
                let y_hint = match args.get(2) {
                    Some(Value::Num(v)) => Some(*v),
                    _ => None,
                };
                let step = match args.get(3) {
                    Some(Value::Num(v)) if v.is_finite() => *v,
                    _ => 0.7,
                };
                Value::Num(self.game.world_ground_at(
                    Self::f32_arg(args, 0) as f64,
                    Self::f32_arg(args, 1) as f64,
                    y_hint,
                    step,
                ))
            }
            "world_is_water" => Value::Bool(self.game.world_is_water(
                Self::f32_arg(args, 0) as f64,
                Self::f32_arg(args, 1) as f64,
            )),
            "world_anchor" => {
                let id = Self::str_arg(args, 0);
                match self.game.world_anchor(&id) {
                    Some(p) => Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                        Value::Num(p[0]),
                        Value::Num(p[1]),
                        Value::Num(p[2]),
                    ]))),
                    // JS 侧未知锚点返回 (0,0,0) 并告警；调用方按需零向量回退。
                    None => Value::Arr(std::rc::Rc::new(std::cell::RefCell::new(vec![
                        Value::Num(0.0),
                        Value::Num(0.0),
                        Value::Num(0.0),
                    ]))),
                }
            }
            "player_state" => self.game.player_state(),
            "player_heal" => Value::Num(self.game.player_heal(args.get(0).map(|v| v.num()).unwrap_or(0.0))),
            "add_mana" | "player_add_mana" => {
                Value::Num(self.game.add_mana(args.get(0).map(|v| v.num()).unwrap_or(0.0)))
            }
            "spend_mana" => {
                Value::Bool(self.game.spend_mana(args.get(0).map(|v| v.num()).unwrap_or(0.0)))
            }
            "interact_add" => Value::Num(
                self.game
                    .interact_add(&args.get(0).cloned().unwrap_or(Value::Nil)) as f64,
            ),
            "interact_remove" => {
                Value::Bool(self.game.interact_remove(Self::f32_arg(args, 0) as u32))
            }
            "ui_toast" => Value::Bool(self.game.ui_toast(
                &Self::str_arg(args, 0),
                &args.get(1).cloned().unwrap_or(Value::Nil),
            )),
            "report_error" => Value::Num(self.game.report_error(
                &Self::str_arg(args, 0),
                &Self::str_arg(args, 1),
            )),
            // ── gameplay 宿主导出·批 B（spec-B.md）────────────────────────────
            "fx_burst" => {
                let name = Self::str_arg(args, 0);
                let pos = args.get(1).cloned().unwrap_or(Value::Nil);
                let opts = args.get(2).cloned().unwrap_or(Value::Nil);
                self.game.fx_burst(&name, &pos, &opts);
                Value::Bool(true)
            }
            "fx_beam" => self
                .game
                .fx_beam(&args.get(0).cloned().unwrap_or(Value::Nil)),
            "fx_beam_set" => Value::Bool(self.game.fx_beam_set(
                Self::f32_arg(args, 0) as u64,
                &args.get(1).cloned().unwrap_or(Value::Nil),
                &args.get(2).cloned().unwrap_or(Value::Nil),
            )),
            "fx_beam_remove" => Value::Bool(
                self.game
                    .fx_beam_remove(Self::f32_arg(args, 0) as u64),
            ),
            "fx_emitter" => self.game.fx_emitter(
                &Self::str_arg(args, 0),
                &args.get(1).cloned().unwrap_or(Value::Nil),
            ),
            "fx_emitter_stop" => Value::Bool(
                self.game
                    .fx_emitter_stop(Self::f32_arg(args, 0) as u64),
            ),
            "fx_emitter_remove" => Value::Bool(
                self.game
                    .fx_emitter_remove(Self::f32_arg(args, 0) as u64),
            ),
            "fx_trail" => self
                .game
                .fx_trail(&args.get(0).cloned().unwrap_or(Value::Nil)),
            "fx_trail_push" => Value::Bool(self.game.fx_trail_push(
                Self::f32_arg(args, 0) as u64,
                &args.get(1).cloned().unwrap_or(Value::Nil),
            )),
            "fx_trail_stop" => Value::Bool(
                self.game
                    .fx_trail_stop(Self::f32_arg(args, 0) as u64),
            ),
            "fx_trail_remove" => Value::Bool(
                self.game
                    .fx_trail_remove(Self::f32_arg(args, 0) as u64),
            ),
            "sfx" => self.game.sfx(
                &Self::str_arg(args, 0),
                &args.get(1).cloned().unwrap_or(Value::Nil),
            ),
            "events_emit" => {
                let name = Self::str_arg(args, 0);
                let payload = args.get(1).cloned().unwrap_or(Value::Nil);
                self.game.events_emit(&name, &payload);
                Value::Bool(true)
            }
            "life_spawn" => {
                let force = args
                    .get(3)
                    .map(|v| v.truthy())
                    .unwrap_or(false);
                self.game.life_spawn(
                    &Self::str_arg(args, 0),
                    Self::f32_arg(args, 1) as f64,
                    Self::f32_arg(args, 2) as f64,
                    force,
                )
            }
            "spells_shoot" => self
                .game
                .spells_shoot(&args.get(0).cloned().unwrap_or(Value::Nil)),
            "spells_cast" => self
                .game
                .spells_cast(&args.get(0).cloned().unwrap_or(Value::Nil)),
            "enemy_get" => self.game.enemy_get(
                Self::f32_arg(args, 0) as u64,
                &Self::str_arg(args, 1),
            ),
            "enemy_call" => {
                let id = Self::f32_arg(args, 0) as u64;
                let method = Self::str_arg(args, 1);
                let call_args: Vec<Value> = match args.get(2) {
                    Some(Value::Arr(a)) => a.borrow().iter().cloned().collect(),
                    _ => Vec::new(),
                };
                self.game.enemy_call(id, &method, &call_args)
            }
            "hitstop" => {
                // 缺省 sec=0.06、scale=0.05（core/game.js:58）；显式 nil 同缺省。
                let sec = args
                    .get(0)
                    .map(|v| v.num())
                    .filter(|n| n.is_finite())
                    .unwrap_or(0.06);
                let scale = args
                    .get(1)
                    .map(|v| v.num())
                    .filter(|n| n.is_finite())
                    .unwrap_or(0.05);
                self.game.hitstop(sec, scale);
                Value::Bool(true)
            }
            "world_raycast_ground" => {
                let o = Self::vec3_arg(args, 0).unwrap_or([0.0; 3]);
                let d = Self::vec3_arg(args, 1).unwrap_or([0.0, -1.0, 0.0]);
                let max = args
                    .get(2)
                    .map(|v| v.num())
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .unwrap_or(100.0);
                let step = args
                    .get(3)
                    .map(|v| v.num())
                    .filter(|n| n.is_finite() && *n > 0.0)
                    .unwrap_or(0.75);
                Value::Num(self.game.world_raycast_ground(o, d, max, step))
            }
            "consume_effects" => Value::Num(
                self.game
                    .consume_effects(&args.get(0).cloned().unwrap_or(Value::Nil))
                    as f64,
            ),
            "ui_set_markers" => Value::Num(
                self.game
                    .ui_set_markers(
                        &args.get(0).cloned().unwrap_or(Value::Nil),
                        &Self::str_arg(args, 1),
                    ) as f64,
            ),
            "effects_queue" | "effects_push" => Value::Num(
                self.game
                    .effects_queue(&args.get(0).cloned().unwrap_or(Value::Nil))
                    as f64,
            ),
            _ => Value::Nil,
        }
    }
}

// ============================================================================
// 脚本热重载（R-脚本热重载）
// ----------------------------------------------------------------------------
// 引擎侧能力：对已加载脚本（.becf 及同机制下的 .lua/.py/.cs/.js）记录
// path + mtime（+size），每 200ms 轮询一次；mtime 变化即重新编译并执行
// `on start`。编译/执行失败时保留上一版源码与节点计数，只打失败日志，
// 不清世界、不覆盖成功版本。
//
// 幂等：重跑前若脚本源码自身含 `world_clear(`（如房间脚本 on start →
// build_* 内调 world_clear），则不重复清；否则引擎先调一次
// [`GameHost::world_clear`]，避免节点叠加。
//
// 配置（环境变量）：
//   BECF_SCRIPT_RELOAD=0|false|off|no  关闭热重载（默认开）
//   BECF_SCRIPT_RELOAD_INTERVAL_MS=<n> 轮询间隔（默认 200，下限 50）
//   BECF_SCRIPT_RELOAD_DIRS=<d1;d2>    额外监视目录（Windows 用 `;` 分隔）
//
// 真实游戏世界接线：becf-engine 侧在脚本加载时调用
// [`ScriptReloader::watch`] 注册逻辑路径，并在每帧用真实 `&mut dyn GameHost`
// 调 [`ScriptReloader::tick_reload`]；app.rs 里的全局入口
// [`tick_global_reload`] 使用空宿主做编译/VM 重执行与节点计数，供无 engine
// 接线时的目录轮询与机检日志使用。
// ============================================================================

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// 默认 mtime 轮询间隔（毫秒）。
pub const DEFAULT_RELOAD_INTERVAL_MS: u64 = 200;

/// 单个被监视脚本的状态。
#[derive(Debug, Clone, Default)]
pub struct WatchedScript {
    /// 最近一次观测到的文件 mtime（Unix 毫秒）。
    pub mtime_ms: u64,
    /// 最近一次观测到的文件大小（字节）；与 mtime 一起做变更判定。
    pub size: u64,
    /// 上一版成功源码（失败时保留，不被坏文件覆盖）。
    pub last_good_source: String,
    /// 上一版成功执行时的 node_* 调用数。
    pub last_good_nodes: u64,
    /// 成功重载次数。
    pub reloads: u64,
    /// 失败次数（编译失败 / 执行失败 / 读取失败均计数）。
    pub failures: u64,
    /// 最近一次失败摘要；成功后清空。
    pub last_error: Option<String>,
    /// 最近一次失败行号；取不到为 0。
    pub last_error_line: u32,
    /// 源码是否静态包含 `world_clear(` 调用（启发式：脚本自清理则引擎不重复清）。
    pub self_clears_world: bool,
}

/// 脚本热重载器。一个实例对应一个游戏/会话；`tick_reload` 每帧调用。
pub struct ScriptReloader {
    enabled: bool,
    interval_ms: u64,
    last_poll_ms: u64,
    /// path → 监视状态。
    entries: HashMap<PathBuf, WatchedScript>,
    /// 目录轮询监视的目录（新文件自动纳入）。
    dirs: Vec<PathBuf>,
    dirs_initialized: bool,
    /// 非 BECF 后端（.lua/.py/.cs 等）的外部执行器；入参为 (path, source, host)，
    /// 成功返回本次执行的 node_* 调用数。
    custom_exec: Option<Box<dyn FnMut(&Path, &str, &mut dyn GameHost) -> Result<u64, String>>>,
    /// 跨文件累计成功重载次数。
    pub total_reloads: u64,
    /// 跨文件累计失败次数。
    pub total_failures: u64,
    /// 最近一次成功重载的文件显示名。
    pub last_reloaded: Option<String>,
    /// 最近一次成功重载的节点数。
    pub last_nodes: u64,
}

impl ScriptReloader {
    /// 按环境变量构造（默认启用、200ms；目录在首次 tick 时自动发现）。
    pub fn from_env() -> Self {
        let enabled = match std::env::var("BECF_SCRIPT_RELOAD") {
            Ok(v) => !matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            ),
            Err(_) => true,
        };
        let interval_ms = std::env::var("BECF_SCRIPT_RELOAD_INTERVAL_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|n| *n >= 50)
            .unwrap_or(DEFAULT_RELOAD_INTERVAL_MS);
        let mut dirs = Vec::new();
        if let Ok(v) = std::env::var("BECF_SCRIPT_RELOAD_DIRS") {
            let sep = if cfg!(windows) { ';' } else { ':' };
            for d in v.split(sep) {
                let d = d.trim();
                if !d.is_empty() {
                    dirs.push(PathBuf::from(d));
                }
            }
        }
        Self {
            enabled,
            interval_ms,
            last_poll_ms: 0,
            entries: HashMap::new(),
            dirs,
            dirs_initialized: false,
            custom_exec: None,
            total_reloads: 0,
            total_failures: 0,
            last_reloaded: None,
            last_nodes: 0,
        }
    }

    /// 不读环境变量的默认实例（测试用）。
    pub fn new() -> Self {
        Self::from_env()
    }

    /// 显式注册一个“已加载脚本”：记录 path + mtime + 当前源码（作为上一版）。
    pub fn watch(&mut self, path: impl Into<PathBuf>) {
        let path = path.into();
        let (mtime_ms, size) = stat_file(&path);
        let source = std::fs::read_to_string(&path).unwrap_or_default();
        let self_clears_world = source.contains("world_clear(");
        self.entries.insert(
            path,
            WatchedScript {
                mtime_ms,
                size,
                last_good_source: source,
                last_good_nodes: 0,
                reloads: 0,
                failures: 0,
                last_error: None,
                last_error_line: 0,
                self_clears_world,
            },
        );
    }

    /// 监视一个目录（非递归）：目录下所有脚本扩展名文件自动注册；
    /// 后续新增的脚本文件在轮询时也会被纳入。
    pub fn watch_dir(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        if !self.dirs.contains(&dir) {
            self.dirs.push(dir.clone());
        }
        if let Ok(rd) = std::fs::read_dir(&dir) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file()
                    && is_script_ext(&p)
                    && !self.entries.contains_key(&p)
                {
                    self.watch(p);
                }
            }
        }
    }

    /// 注册非 BECF 后端（Lua/Python/C#）的重载执行器。
    pub fn set_executor(
        &mut self,
        exec: Box<dyn FnMut(&Path, &str, &mut dyn GameHost) -> Result<u64, String>>,
    ) {
        self.custom_exec = Some(exec);
    }

    /// 每帧入口：`now_ms` 为单调/墙钟毫秒时间戳；距上次检查不足间隔则跳过。
    pub fn tick_reload(&mut self, now_ms: u64, host: &mut dyn GameHost) {
        if !self.enabled {
            return;
        }
        if self.last_poll_ms != 0
            && now_ms.saturating_sub(self.last_poll_ms) < self.interval_ms
        {
            return;
        }
        self.last_poll_ms = now_ms;
        self.ensure_default_dirs();

        let paths: Vec<PathBuf> = self.entries.keys().cloned().collect();
        for path in paths {
            let changed = {
                let Some(e) = self.entries.get(&path) else {
                    continue;
                };
                let (mt, sz) = stat_file(&path);
                mt != e.mtime_ms || sz != e.size
            };
            if changed {
                self.reload_one(&path, host);
            }
        }
    }

    /// 累计成功重载次数。
    pub fn reload_count(&self) -> u64 {
        self.total_reloads
    }

    /// 累计失败次数（编译/执行/读取）。
    pub fn failure_count(&self) -> u64 {
        self.total_failures
    }

    /// 最近一次成功重载的文件显示名。
    pub fn last_reloaded_file(&self) -> Option<&str> {
        self.last_reloaded.as_deref()
    }

    /// 最近一次成功重载的节点数。
    pub fn last_reload_nodes(&self) -> u64 {
        self.last_nodes
    }

    /// 取单个脚本的监视状态（测试/诊断）。
    pub fn entry(&self, path: &Path) -> Option<&WatchedScript> {
        self.entries.get(path)
    }

    /// 是否启用（BECF_SCRIPT_RELOAD=0 时为 false）。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn ensure_default_dirs(&mut self) {
        if self.dirs_initialized {
            return;
        }
        self.dirs_initialized = true;
        if self.dirs.is_empty() {
            self.dirs = default_script_dirs();
        }
        let dirs = self.dirs.clone();
        for d in dirs {
            self.watch_dir(d);
        }
    }

    fn reload_one(&mut self, path: &Path, host: &mut dyn GameHost) {
        let started = std::time::Instant::now();
        let display = path.display().to_string();
        let (mtime_ms, size) = stat_file(path);

        let source = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                // 读取失败：计数 + 日志，推进观测 mtime 避免文件被占用时每轮刷屏；
                // 上一版源码/节点数保持不变。
                self.record_failure(path, 0, &format!("读取失败: {e}"));
                if let Some(en) = self.entries.get_mut(path) {
                    en.mtime_ms = mtime_ms;
                    en.size = size;
                }
                return;
            }
        };

        let ext = path
            .extension()
            .and_then(|x| x.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        // 非 BECF 扩展名：交给外部后端执行器；未注册时只推进 mtime，不谎报成功。
        if ext != "becf" {
            if let Some(exec) = self.custom_exec.as_mut() {
                match exec(path, &source, host) {
                    Ok(nodes) => {
                        self.record_success(path, source, mtime_ms, size, nodes, started)
                    }
                    Err(msg) => self.record_failure(path, 0, &msg),
                }
            } else if let Some(en) = self.entries.get_mut(path) {
                en.mtime_ms = mtime_ms;
                en.size = size;
            }
            return;
        }

        // 1) 先编译：编译失败时绝不清世界、绝不覆盖上一版。
        let prog = match becf_script::compile_named(&source, &display) {
            Ok(p) => p,
            Err(errs) => {
                let line = errs.first().map(|e| e.line).unwrap_or(0);
                let summary = errs
                    .iter()
                    .map(|e| e.to_string())
                    .collect::<Vec<_>>()
                    .join("; ");
                self.record_failure(path, line, &summary);
                if let Some(en) = self.entries.get_mut(path) {
                    en.mtime_ms = mtime_ms;
                    en.size = size;
                }
                return;
            }
        };

        // 2) 编译通过后再清世界：脚本自身 on start 已调 world_clear 则不重复清。
        let self_clears = source.contains("world_clear(");
        if !self_clears {
            host.world_clear();
        }

        // 3) 重执行 init + on start；NodeCountingHost 统计 node_* 调用数。
        let mut vm = becf_script::Vm::new(&prog);
        let mut counting = NodeCountingHost::new(host);
        let outcome: Result<u64, (u32, String)> = (|| {
            vm.run_init(&prog, &mut counting)
                .map_err(|e| (e.line.unwrap_or(0), e.to_string()))?;
            vm.call_event(&prog, "start", &[], &mut counting)
                .map_err(|e| (e.line.unwrap_or(0), e.to_string()))?;
            Ok(counting.node_calls)
        })();

        match outcome {
            Ok(nodes) => {
                self.record_success(path, source, mtime_ms, size, nodes, started);
            }
            Err((line, summary)) => {
                // 运行期失败：世界可能已被部分重建；保留上一版源码与节点计数，
                // 不覆盖成功版本。
                self.record_failure(path, line, &summary);
                if let Some(en) = self.entries.get_mut(path) {
                    en.mtime_ms = mtime_ms;
                    en.size = size;
                }
            }
        }
    }

    fn record_success(
        &mut self,
        path: &Path,
        source: String,
        mtime_ms: u64,
        size: u64,
        nodes: u64,
        started: std::time::Instant,
    ) {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        let display = path.display().to_string();
        let self_clears = source.contains("world_clear(");
        let e = self
            .entries
            .entry(path.to_path_buf())
            .or_insert_with(WatchedScript::default);
        e.mtime_ms = mtime_ms;
        e.size = size;
        e.last_good_source = source;
        e.last_good_nodes = nodes;
        e.reloads += 1;
        e.last_error = None;
        e.last_error_line = 0;
        e.self_clears_world = self_clears;
        self.total_reloads += 1;
        self.last_reloaded = Some(display.clone());
        self.last_nodes = nodes;
        eprintln!("[script] reloaded {display} ({elapsed_ms}ms) nodes={nodes}");
    }

    fn record_failure(&mut self, path: &Path, line: u32, summary: &str) {
        let display = path.display().to_string();
        let e = self
            .entries
            .entry(path.to_path_buf())
            .or_insert_with(WatchedScript::default);
        e.failures += 1;
        e.last_error = Some(summary.to_string());
        e.last_error_line = line;
        self.total_failures += 1;
        eprintln!("[script] reload failed {display}:{line} {summary}");
    }
}

/// 统计一次重执行期间的 `node_*` 宿主调用数（包装 [`BecfHost`]）。
struct NodeCountingHost<'a> {
    inner: BecfHost<'a>,
    node_calls: u64,
}

impl<'a> NodeCountingHost<'a> {
    fn new(game: &'a mut dyn GameHost) -> Self {
        Self {
            inner: BecfHost::new(game),
            node_calls: 0,
        }
    }
}

impl becf_script::Host for NodeCountingHost<'_> {
    fn call(&mut self, name: &str, args: &[Value]) -> Value {
        if name.starts_with("node_") {
            self.node_calls += 1;
        }
        self.inner.call(name, args)
    }
}

/// 空宿主：全局目录轮询在没有真实游戏宿主时使用；所有方法走 trait 默认值。
struct NullGameHost;
impl GameHost for NullGameHost {}

thread_local! {
    /// 引擎级全局重载器（app.rs 每帧调用 [`tick_global_reload`]）。
    static GLOBAL_SCRIPT_RELOADER: RefCell<ScriptReloader> =
        RefCell::new(ScriptReloader::from_env());
}

/// 引擎每帧入口（无宿主版本）：自动发现 `games/*/scripts` 并以空宿主做
/// 编译/VM 重执行与节点计数。真实游戏世界重建请在 engine 侧用
/// [`ScriptReloader::watch`] + [`ScriptReloader::tick_reload`] 接入真实 host。
pub fn tick_global_reload() {
    let now = now_ms();
    GLOBAL_SCRIPT_RELOADER.with(|cell| {
        let mut reloader = cell.borrow_mut();
        let mut null_host = NullGameHost;
        reloader.tick_reload(now, &mut null_host);
    });
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn stat_file(path: &Path) -> (u64, u64) {
    match std::fs::metadata(path) {
        Ok(meta) => {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            (mtime, meta.len())
        }
        Err(_) => (0, 0),
    }
}

fn is_script_ext(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "becf" | "lua" | "py" | "cs" | "js"
            )
        })
        .unwrap_or(false)
}

/// 自动发现项目脚本目录：`<base>/projects/<name>/scripts`，base 依次取
/// CWD、exe 目录及其上两级（兼容 `target/debug/becf.exe` 布局）。
/// 同一物理目录（如 CWD 与 `target/debug/../..`）按 canonical 键去重，
/// 避免同一脚本被两个等价路径重复监视/重复 reload；显示路径保留原始形式。
fn default_script_dirs() -> Vec<PathBuf> {
    let mut bases: Vec<PathBuf> = Vec::new();
    // 项目根目录：环境变量 BECF_GAMES_ROOT > CWD/projects > CWD/exe 布局。
    if let Ok(root) = std::env::var("BECF_GAMES_ROOT") {
        if !root.is_empty() {
            bases.push(PathBuf::from(root));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        bases.push(cwd.join("projects"));
        bases.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            bases.push(dir.to_path_buf());
            bases.push(dir.join(".."));
            bases.push(dir.join("../.."));
        }
    }
    let mut seen_bases: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let mut out = Vec::new();
    let mut seen_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for base in bases {
        let base_key = std::fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
        if !seen_bases.insert(base_key) {
            continue;
        }
        let games = base.join("games");
        if !games.is_dir() {
            continue;
        }
        if let Ok(rd) = std::fs::read_dir(&games) {
            for entry in rd.flatten() {
                let scripts = entry.path().join("scripts");
                if scripts.is_dir() {
                    let dir_key =
                        std::fs::canonicalize(&scripts).unwrap_or_else(|_| scripts.clone());
                    if seen_dirs.insert(dir_key) {
                        out.push(scripts);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod script_reload_tests {
    use super::*;
    use becf_script::Value;
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    fn temp_script_dir(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        dir.push(format!("becf_hotreload_{tag}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 记录 world_clear 与 node_box 调用的测试宿主。
    #[derive(Default)]
    struct MockHost {
        clears: u64,
        boxes: u64,
    }

    impl GameHost for MockHost {
        fn world_clear(&mut self) {
            self.clears += 1;
        }
        fn node_box(
            &mut self,
            _parent: u32,
            _x: f32,
            _y: f32,
            _z: f32,
            _w: f32,
            _h: f32,
            _d: f32,
            _mat: &Value,
            _opts: &Value,
        ) -> u32 {
            self.boxes += 1;
            1
        }
    }

    const SCRIPT_ONE_BOX: &str = r#"
on start() {
  node_box(0, 0, 0, 0, 1, 1, 1, nil, {});
}
"#;

    const SCRIPT_TWO_BOXES: &str = r#"
on start() {
  node_box(0, 0, 0, 0, 1, 1, 1, nil, {});
  node_box(0, 2, 0, 0, 1, 1, 1, nil, {});
}
"#;

    const SCRIPT_SYNTAX_ERROR: &str = "on start() { node_box( }";

    #[test]
    fn reload_detects_change_reexecutes_and_clears_world() {
        let dir = temp_script_dir("ok");
        let path = dir.join("room.becf");
        fs::write(&path, SCRIPT_ONE_BOX).unwrap();

        let mut reloader = ScriptReloader::new();
        reloader.watch(path.clone());
        let mut host = MockHost::default();

        // 首次 tick：mtime 未变，不重载。
        reloader.tick_reload(1000, &mut host);
        assert_eq!(reloader.reload_count(), 0);

        // 改内容（sleep 保证 Windows mtime 前进）。
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&path, SCRIPT_TWO_BOXES).unwrap();
        reloader.tick_reload(2000, &mut host);

        assert_eq!(reloader.reload_count(), 1, "内容变更后应成功重载一次");
        let entry = reloader.entry(&path).expect("已注册脚本");
        assert_eq!(entry.reloads, 1);
        assert_eq!(entry.last_good_nodes, 2, "两个 node_box 应被计数");
        assert_eq!(host.boxes, 2);
        assert_eq!(host.clears, 1, "脚本未自调 world_clear，引擎应在重跑前清一次");
        assert!(!entry.self_clears_world);

        // 再次改回单盒：重载计数与节点数随之变化。
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&path, SCRIPT_ONE_BOX).unwrap();
        reloader.tick_reload(3000, &mut host);
        assert_eq!(reloader.reload_count(), 2);
        assert_eq!(reloader.entry(&path).unwrap().last_good_nodes, 1);
        assert_eq!(host.clears, 2);
    }

    #[test]
    fn reload_compile_failure_keeps_previous_version_and_counts() {
        let dir = temp_script_dir("bad");
        let path = dir.join("room.becf");
        fs::write(&path, SCRIPT_ONE_BOX).unwrap();

        let mut reloader = ScriptReloader::new();
        reloader.watch(path.clone());
        let mut host = MockHost::default();

        // touch 一次（同内容、新 mtime）触发首次成功重载，建立“上一版”。
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&path, SCRIPT_ONE_BOX).unwrap();
        reloader.tick_reload(1000, &mut host);
        assert_eq!(reloader.reload_count(), 1);
        assert_eq!(reloader.failure_count(), 0);
        let good_source = reloader.entry(&path).unwrap().last_good_source.clone();
        let clears_before = host.clears;

        // 写入语法错误内容。
        std::thread::sleep(Duration::from_millis(30));
        fs::write(&path, SCRIPT_SYNTAX_ERROR).unwrap();
        reloader.tick_reload(2000, &mut host);

        assert_eq!(reloader.failure_count(), 1, "失败计数应 +1");
        assert_eq!(reloader.reload_count(), 1, "编译失败不得增加成功重载计数");
        let entry = reloader.entry(&path).unwrap();
        assert_eq!(entry.failures, 1);
        assert!(entry.last_error.is_some(), "应记录错误摘要状态字段");
        assert_eq!(entry.last_good_source, good_source, "上一版源码必须保留");
        assert_eq!(entry.last_good_nodes, 1, "上一版节点数必须保留");
        assert_eq!(host.clears, clears_before, "编译失败不得触发 world_clear");

        // mtime 未再变化时重复 tick 不重复计数（不刷屏）。
        reloader.tick_reload(2100, &mut host);
        assert_eq!(reloader.failure_count(), 1);
    }
}
