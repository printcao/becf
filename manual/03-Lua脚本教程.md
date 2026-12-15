# Lua 脚本教程

becf 引擎支持 BECF、Lua、Python、C# 四种脚本后端。本文讲 Lua 5.4：脚本怎么写、能调用什么、怎么打包、边界在哪。

> 同步日期：2026-12-13。状态标记：**已验证** / **待验证** / **GAP**。

Lua 适合复用已有 Lua 逻辑、写 HUD 与 2D UI、配置，以及用统一的组件 API 操作物理与音频。3D 几何创建（`node_box` 这类建节点原语）仍属 BECF；Lua 拿到的是**实体 + 组件**，不是节点树构建器。

## 1. 脚本放在哪

```text
<项目>/scripts/<名字>.lua
```

在编辑器中给实体添加 **Script** 组件，脚本路径填 `scripts/<名字>.lua`，再选择事件。也可以在 Project 面板空白处右键 `Create ▸ Lua Script` 新建（内置编辑器，见《02-编辑器使用教程》§8）。

编辑器运行时直接读取 `.lua` 并支持热重载；独立发布包只加载编译后的 `.luabe` 容器。

## 2. 最小脚本

```lua
-- 每帧调用一次，dt 是距上一帧的秒数
function on_tick(dt)
    local t = bb_get("time") or 0
    bb_set("anim_phase", t + dt)
end

-- 进入场景时调用一次
function on_start()
    print("hello from lua")
end
```

约定：

- 事件用全局函数 `on_<事件名>` 声明，脚本加载时扫描 `on_*` 自动注册；
- 事件名与 BECF 一致：`on_start`、`on_tick(dt)`、`on_key(code)`、`on_interact(id)`；
- 引擎调用是单线程同步的；脚本里发出的事件和意图在**下一帧**投递，不会立即回调进 Lua。

## 3. 实体与组件 API

### 3.1 拿当前实体

```lua
local me = Entity.self()   -- 当前 Script 组件所在实体
```

`me` 是一个 Entity 对象，组件与物理/音频都用冒号方法调用（`self` 由对象自带）。

### 3.2 组件四件套

| 方法 | 返回 | 说明 |
|---|---|---|
| `me:add_component(kind)` | 实例下标，失败抛错 | 唯一组件重复加返回已有下标 |
| `me:get_component(kind, index, field)` | 字段值 | 读字段 |
| `me:set_component(kind, index, field, value)` | 1 / 0 | 写字段 |
| `me:remove_component(kind[, index])` | 1 / 0 | 移除实例，index 默认 0 |
| `me:component_get(kind, field)` | 字段值 | `index=0` 简写 |
| `me:component_set(kind, field, value)` | 1 / 0 | `index=0` 简写 |

`kind` 用**引擎名**：`Rigidbody`、`Collider`、`Audio`、`Mesh`、`AudioListener`。Unity 名（`BoxCollider`、`AudioSource`）目前只在无头 op 层可用，脚本里会抛“未知组件”（GAP-1，2026-12-13 实测）。

未知组件会**抛 Lua 错误**（不是静默失败），需要自己 `pcall` 捕获：

```lua
local ok, err = pcall(function()
    me:add_component("NoSuchComponent")
end)
if not ok then
    log("[lua] 未知组件已安全拒绝:", tostring(err))
end
```

### 3.3 物理

| 写法 | 说明 |
|---|---|
| `me:add_component("Rigidbody")` | 加刚体（唯一组件） |
| `me:set_component("Rigidbody", rb, "useGravity", true)` | 重力开关 |
| `me:set_component("Rigidbody", rb, "mass", 1.0)` | 质量 |
| `Physics.gravity = {0, -18, 0}` | 世界重力（Unity 同名），读取 `Physics.gravity` |
| `me:velocity()` | 读速度，返回 `x, y, z` |
| `me:set_velocity({x, y, z})` | 写速度 |
| `me:is_grounded()` | 是否接地 |
| `me:jump(speed)` | 接地才起跳，返回是否成功 |

`Physics.gravity` 是实时读写，不缓存；每次读都会打宿主。

### 3.4 音频

| 写法 | 说明 |
|---|---|
| `me:add_component("Audio")` | 加音源（可多实例） |
| `me:set_component("Audio", a, "clip", "audio/bgm.ogg")` | 音频文件（项目相对路径） |
| `volume` / `pitch` / `loop` / `mute` / `play_on_awake` / `spatial_blend` / `min_distance` / `max_distance` | Unity 同名字段 |
| `me:play()` / `me:stop()` / `me:pause()` / `me:resume()` | 播放控制 |
| `me:play_one_shot(clip[, volume])` | 一次性音效 |
| `me:audio_state()` | 播放状态 |
| `AudioListener.volume` | 全局监听器音量（可读可写，0..1） |

## 4. 完整示例：运行时加刚体并起跳

`scripts/jump.lua`（与 `jump.becf`、`jump.py` 同语义，可直接复制）：

```lua
local JUMP_V = 7.4
local GRAVITY = -18.0
local BOX_SIZE = {0.8, 1.8, 0.8}

function on_start()
    local me = Entity.self()

    local rb = me:add_component("Rigidbody")
    me:set_component("Rigidbody", rb, "useGravity", true)
    me:set_component("Rigidbody", rb, "mass", 1.0)

    local box = me:add_component("Collider")
    me:set_component("Collider", box, "shape", 0)        -- 0 = box
    me:set_component("Collider", box, "size", BOX_SIZE)

    Physics.gravity = {0, GRAVITY, 0}
    local g = Physics.gravity
    log("[lua] gravity =", g[1], g[2], g[3])
end

function on_key(code)
    if code == "Space" or code == "W" or code == "ArrowUp" then
        local me = Entity.self()
        if me:is_grounded() and me:jump(JUMP_V) then
            local v = me:velocity()
            log("[lua] jumped, v =", v[1], v[2], v[3])
        end
    end
end

function on_tick(dt)
    local me = Entity.self()
    local v = me:velocity()
    log("[lua] tick v =", v[1], v[2], v[3])
end
```

音频示例（`scripts/audio.lua` 同构）：

```lua
function on_start()
    local me = Entity.self()
    local a = me:add_component("Audio")
    me:set_component("Audio", a, "clip", "audio/bgm_home.ogg")
    me:set_component("Audio", a, "volume", 0.8)
    me:set_component("Audio", a, "loop", true)

    AudioListener.volume = 0.7
    log("[lua] play =", me:play())
    log("[lua] one_shot =", me:play_one_shot("audio/sfx/hit.ogg", 0.9))
    log("[lua] stop =", me:stop())
end
```

## 5. 黑板、事件与意图

### 5.1 黑板

黑板用于跨脚本共享状态。

| 函数 | 说明 |
|---|---|
| `bb_get(key)` | 读一个值，不存在返回 `nil` |
| `bb_set(key, value)` | 写一个值 |
| `bb_has(key)` | 是否存在 |
| `bb_dump()` | 导出全部键值，调试用 |
| `bb_set_world(key, value)` | 写世界级黑板 |
| `bb_error(msg)` | 往黑板写一条错误，控制台可见 |

> 注意：`bb_*` 是**游戏宿主**的口袋 API。引擎的无头编辑器宿主不提供这些函数，在无头 Play 里会得到 `nil`；跨语言测试请看宿主注入了什么。

### 5.2 事件与意图

| 函数 | 说明 |
|---|---|
| `emit(name, payload)` | 发一个事件，下一帧派发 |
| `intent_push(intent)` | 提交一个 AI 意图 |
| `intent_next()` | 取出下一个意图 |
| `intent_count()` | 队列长度 |
| `intent_clear()` | 清空队列 |
| `intent_denied(reason)` | 记录一条被拒绝的意图 |

### 5.3 玩家状态与提示

| 函数 | 说明 |
|---|---|
| `health()` / `score()` | 当前生命值 / 分数 |
| `prompt(text)` | 屏幕提示 |
| `world_to_screen(x, y, z)` | 世界坐标转屏幕坐标，返回 `x, y, z, visible` |
| `ui_set_text(target, text)` | 改 HUD 文本，返回 1/0（与 BECF 共用宿主 API） |
| `log(...)` / `print(...)` | 打印到控制台 |

跨语言只传 `number`、`string`、`boolean`、数组、字典；实体用 `Entity` 对象。

## 6. 完整例子：靠近提示与计数

```lua
local near = false

function on_start()
    bb_set("visits", 0)
end

function on_tick(dt)
    local d = bb_get("player_dist") or 999
    if d < 2.0 and not near then
        near = true
        bb_set("visits", (bb_get("visits") or 0) + 1)
        prompt("欢迎回来（第 " .. tostring(bb_get("visits")) .. " 次）")
        emit("npc_greet", { name = "elaina" })
    elseif d >= 2.5 then
        near = false
    end
end
```

`near` 是脚本内的局部状态，随脚本实例存活；需要跨脚本共享时用黑板。

## 7. 打包与发布

在编辑器中直接运行 `.lua`。构建项目时，引擎会把 Lua 脚本编译成 `.luabe` 容器，放进发布包。

- 容器损坏时会给出可读错误，不会崩溃。
- 发布包里出现明文 `.lua` 会被构建检查判为失败。
- 当前发布容器不提供强代码保护；客户端脚本不应包含密钥等敏感信息。

## 8. 边界与注意事项

- **3D 几何创建**：Lua 不提供 `node_box`/`node_cyl` 这类建节点原语；3D 场景搭建用 BECF。Lua 的组件/物理/音频 API 不受此限。
- **3D 显式 API 被编译期拦截**：`set_position3`、`get_position3`、`set_rotation3`、`get_rotation3`、`set_scale3`、`model_load`、`view3d`、`camera3d_set`、`light3d_set`、`terrain3d_set`、`physics3d_apply_force`、`node3d_set_position`、`node3d_get_position`、`audio3d_play` 一律拒绝（`DIM3_HOST_FNS`，`becf-script/src/backend.rs:158`）。
- **无协程调度**：不要用 `coroutine` 做长时间等待，用 `on_tick` 累计时间。
- **不要阻塞**：脚本运行在帧循环里，`os.execute`、长循环会直接掉帧。
- **热重载**：在编辑器中修改文件即重载；重载后脚本内局部变量会重置，持久状态请写黑板。
- **错误处理**：未知组件、字段名/类型不对都会抛错；需要容错就 `pcall`，不要依赖返回值骗自己。

## 9. 已验证 / 未验证 / GAP

**已验证**

- Lua 组件契约 13 项（`g_script_components_lua`）全部通过；音频契约 5 项。
- 无头 Play 真机：`add_component("Rigidbody")`、`add_component("Collider")` 进入 `EntityWorld`。
- HUD：`ui_set_text` 在 `pipelines/p0h.json` 实测改文本（`[script] HUD: ui_text … -> "SCORE 20"`），`language=lua exec=ok`。

**未验证 / GAP**

- **四语言联跑（`four_lang_v3.json`，2026-12-13）：`exit 0` 但 `started=2 failed=2`**；其中 Lua 的 `set_component` 在真机宿主失败，脚本 `start` 中止。契约测试 13 项全绿只证明脚本层翻译正确，不代表宿主已接线。
- 无头 Play 里 `set_component("Rigidbody", 0, "useGravity")` 报“组件不存在或字段名/类型不对”（`EntityHost` 未实现 set/get）。
- 运行期刚体是否真正参与物理步进与画面位移未验证（60 帧位置未变）。
- 音频真实出声未验证（离线混音有证据，设备播放未验）。
- `.lua` 里的 3D 节点类型（`Mesh`、`Camera3D` 等）按 `DIM3_NODE_KINDS` 拒绝。

## 10. 与 BECF 怎么选

| 需求 | 建议 |
|---|---|
| 搭 3D 场景节点、几何、材质 | 用 BECF |
| 已有 Lua 逻辑要复用 | 用 Lua，通过组件/黑板/事件与引擎交互 |
| HUD、2D UI、配置 | 用 Lua |
| 需要 Python 生态 | 看《04-Python脚本教程》 |

两种脚本可以在同一场景里共存，通过黑板与事件通信。

## 11. 2026-12-13 管道小鸟3D 实测补充

管道小鸟把 Lua 脚本绑定到 `Bird` 实体的 `update` 事件；`SceneRuntime` 会把更新事件别名到 Lua 的 `on_tick(dt)`。无头 Play 中 BECF、Lua、Python 三个脚本同时 `started=3 failed=0`，300 帧对应 `update_calls=900`，900 帧对应 `2700`。

Lua 只负责分数 HUD，核心状态由 BECF 写入隐藏文本桥：

```lua
local last_score = -1

function on_start()
    last_score = -1
    ui_set_text("ScoreHUD", "SCORE 0")
end

function on_tick(dt)
    local raw = ui_get_text("ScoreBridge")
    if raw == nil then
        raw = "0"
    end

    local value = tonumber(raw)
    if value == nil then
        value = 0
    end

    if value ~= last_score then
        last_score = value
        ui_set_text("ScoreHUD", "SCORE " .. tostring(value))
    end
end
```

本次实测成功的调用：

- `on_start()`、`on_tick(dt)`；
- `ui_get_text("ScoreBridge")`；
- `ui_set_text("ScoreHUD", "SCORE " .. tostring(value))`；
- `log("[lua] score HUD -> " .. tostring(value))`；
- `tonumber`、`tostring`、字符串 `..` 拼接。

运行日志中可看到 BECF 写入 `ScoreBridge` 后，Lua 同帧更新 `ScoreHUD`，例如 `SCORE 1`、`SCORE 2`、900 帧时 `SCORE 9`。

---

## 本文依据

- 源码与样例：`E:\becf\projects\script_comp\scripts\jump.lua`、`audio.lua`；`E:\becf\crates\becf-script\src\backend.rs:158`（`DIM3_HOST_FNS`）、`lua_exec.rs:171-230`。
- 文档：`E:\becf\docs\port\脚本组件引用-三语言-20261213.md`（API 矩阵 §2、日志 §5）、`E:\becf\docs\port\物理脚本-20261213.md`、`E:\becf\docs\port\音频脚本-20261213.md`、`E:\becf\docs\port\无头全链与运行日志-20261213.md`（§12 HUD 实测）。
- 测试：`cargo test -p becf-script --test g_script_components_lua`（13 passed）、`g_script_components_audio`（5 passed）；独立 target 日志 `E:\becf\logs\script_comp_build_target_audio.log`。
- 真机日志：`E:\becf\projects\script_comp\logs\play_lua.log`。
