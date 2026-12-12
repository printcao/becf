# Lua 脚本教程

becf 引擎支持 BECF、Lua、Python 三种脚本后端。本文介绍 Lua 5.4：脚本怎么写、能调用什么、怎么打包、有哪些边界。

Lua 适合复用已有 Lua 逻辑、编写 2D UI、配置和网络相关脚本。3D 场景节点操作请使用 BECF。

## 1. 脚本放在哪

把 `.lua` 文件放在项目脚本目录：

```text
<项目>/scripts/<名字>.lua
```

在编辑器中给实体添加 **Script** 组件，脚本路径填 `scripts/<名字>.lua`，再选择事件。

在编辑器中运行时直接读取 `.lua` 并支持热重载；独立发布包只加载编译后的 `.luabe` 容器。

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

## 3. 引擎接口

### 3.1 黑板

黑板用于跨脚本共享状态。

| 函数 | 说明 |
|---|---|
| `bb_get(key)` | 读一个值，不存在返回 `nil` |
| `bb_set(key, value)` | 写一个值 |
| `bb_has(key)` | 是否存在 |
| `bb_dump()` | 导出全部键值，调试用 |
| `bb_set_world(key, value)` | 写世界级黑板 |
| `bb_error(msg)` | 往黑板写一条错误，控制台可见 |

### 3.2 事件与意图

| 函数 | 说明 |
|---|---|
| `emit(name, payload)` | 发一个事件，下一帧派发 |
| `intent_push(intent)` | 提交一个 AI 意图 |
| `intent_next()` | 取出下一个意图 |
| `intent_count()` | 队列长度 |
| `intent_clear()` | 清空队列 |
| `intent_denied(reason)` | 记录一条被拒绝的意图 |

### 3.3 玩家状态与提示

| 函数 | 说明 |
|---|---|
| `health()` | 当前生命值 |
| `score()` | 当前分数 |
| `prompt(text)` | 屏幕提示 |
| `world_to_screen(x, y, z)` | 世界坐标转屏幕坐标，返回 `x, y, visible` |
| `print(...)` | 打印到控制台 |

跨语言只传 `number`、`string`、`boolean`、数组、字典。Lua 侧拿不到引擎内部对象句柄；需要操作场景时，通过黑板和事件中转。

## 4. 完整例子：靠近提示与计数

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

## 5. 打包与发布

在编辑器中直接运行 `.lua`。构建项目时，引擎会把 Lua 脚本编译成 `.luabe` 容器，放进发布包。

- 容器损坏时会给出可读错误，不会崩溃。
- 发布包里出现明文 `.lua` 会被构建检查判为失败。
- 当前发布容器不提供强代码保护；客户端脚本不应包含密钥等敏感信息。

## 6. 边界与注意事项

- **无对象引用**：不能 `obj:method()` 直接操作场景节点，一切经黑板/事件。
- **无协程调度**：不要用 `coroutine` 做长时间等待，用 `on_tick` 累计时间。
- **不要阻塞**：脚本运行在帧循环里，`os.execute`、长循环会直接掉帧。
- **热重载**：在编辑器中修改文件即重载；重载后脚本内局部变量会重置，持久状态请写黑板。
- **3D 节点**：Lua 当前不提供 3D 节点创建接口；3D 场景请用 BECF。

## 7. 与 BECF 怎么选

| 需求 | 建议 |
|---|---|
| 操作 3D 场景节点、几何、材质 | 用 BECF |
| 已有 Lua 逻辑要复用 | 用 Lua，通过黑板/事件与引擎交互 |
| 2D UI、配置、网络 | 用 Lua |
| 需要 Python 生态 | 先看《Python 脚本教程》的当前能力说明 |

两种脚本可以在同一场景里共存，通过黑板与事件通信。
