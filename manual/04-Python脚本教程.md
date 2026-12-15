# Python 脚本教程

becf 的 Python 由 **pyflow 后端**执行：`pyflow.dll` 内嵌 CPython 3.11.9，Python 解释器、冻结标准库、绘制库与节点 API 都在这个 DLL 里。正式包固定带 `pyflow.dll`，不单独带 `python*.dll` / `runtime\python`。

> 同步日期：2026-12-13。状态标记：**已验证** / **待验证** / **GAP**。
> 本文按“Python 运行期已接（pyflow）”的口径写；唯一还没打通的是**编辑器/无头 Play 的 `.py` 派发链**，单独标在 §7。

## 1. 脚本放在哪

```text
<项目>/scripts/<名字>.py
```

在编辑器中给实体添加 **Script** 组件，脚本路径填 `scripts/<名字>.py`，再选择事件。也可以在 Project 面板空白处右键 `Create ▸ Python Script` 新建（内置编辑器，配置 `optimize=2`）。

编辑器运行时读取 `.py` 源文件；独立发布包只加载编译后的 `.pybe` 容器。

## 2. 事件约定

事件函数名是 `on_<事件名>`，加载时扫描注册并把前缀去掉（`on_tick` → 宿主事件 `tick`）：

| 函数 | 参数 | 触发时机 |
|---|---|---|
| `on_start()` | 无 | 场景开始运行前一次 |
| `on_tick(dt)` | `dt` 秒 | 每帧 |
| `on_key(code)` | 键名 | 检测到按键 |
| `on_interact(id)` | 交互节点 id | 交互命中 |

```python
# scripts/hello.py
def on_start():
    log("hello from python")

def on_tick(dt):
    pass
```

要点：

- 引擎按事件参数表传参：`start` **不带参数**，所以写 `def on_start():`。
- 仓库里的示例 `projects/script_comp/scripts/jump.py` 写的是 `on_start(dt)`；那是脚本层契约测试的调用口径（测试显式传 `0.016`）。直接进 Play 时用无参写法更稳（**待验证**：真实 Play 派发 `.py` 的链路见 §7）。
- 事件不存在时不会报错，只是不会被调用。

## 3. 实体与组件 API

### 3.1 拿当前实体

```python
me = Entity.self()      # 当前 Script 组件所在实体
```

`Entity` 由 Rust prelude 注入，`Entity.self()` 内部走 `becf.call("entity_id")`。

### 3.2 组件四件套

| 方法 | 返回 | 说明 |
|---|---|---|
| `me.add_component(kind)` | 实例下标，失败抛 `RuntimeError` | 唯一组件重复加返回已有下标 |
| `me.get_component(kind, index, field)` | 字段值 | 读字段 |
| `me.set_component(kind, index, field, value)` | 1 / 0 | 写字段 |
| `me.remove_component(kind, index=0)` | 1 / 0 | 移除实例 |
| `me.component_get(kind, field)` | 字段值 | `index=0` 简写 |
| `me.component_set(kind, field, value)` | 1 / 0 | `index=0` 简写 |

`kind` 用**引擎名**：`Rigidbody`、`Collider`、`Audio`、`Mesh`、`AudioListener`。Unity 名（`BoxCollider`、`AudioSource`）目前只在无头 op 层可用，脚本里会抛“未知组件”（GAP-1）。

未知组件抛 `RuntimeError`，用 `try/except` 捕获（不要用 `assert`，见 §6）：

```python
try:
    me.add_component("NoSuchComponent")
except RuntimeError as err:
    log("[py] 未知组件已安全拒绝:", str(err))
```

### 3.3 物理

| 写法 | 说明 |
|---|---|
| `me.add_component("Rigidbody")` | 加刚体（唯一组件） |
| `me.set_component("Rigidbody", rb, "useGravity", True)` | 重力开关 |
| `me.set_component("Rigidbody", rb, "mass", 1.0)` | 质量 |
| `Physics.gravity = [0, -18, 0]` | 世界重力（Unity 同名），读取 `Physics.gravity` |
| `me.velocity()` | 读速度 `[x, y, z]` |
| `me.set_velocity([x, y, z])` | 写速度 |
| `me.is_grounded()` | 是否接地 |
| `me.jump(speed)` | 接地才起跳 |

### 3.4 音频

| 写法 | 说明 |
|---|---|
| `me.add_component("Audio")` | 加音源 |
| `me.set_component("Audio", a, "clip", "audio/bgm.ogg")` | 音频文件（项目相对路径） |
| `volume` / `pitch` / `loop` / `mute` / `play_on_awake` / `spatial_blend` / `min_distance` / `max_distance` | Unity 同名字段 |
| `me.play()` / `me.stop()` / `me.pause()` / `me.resume()` | 播放控制 |
| `me.play_one_shot(clip, vol=1.0)` | 一次性音效 |
| `AudioListener.volume` | 全局监听器音量（0..1） |

## 4. 完整示例：运行时加刚体并起跳

`scripts/jump.py`（与 `jump.becf`、`jump.lua` 同语义）：

```python
JUMP_V = 7.4
GRAVITY = -18.0
BOX_SIZE = [0.8, 1.8, 0.8]


def on_start():
    me = Entity.self()

    rb = me.add_component("Rigidbody")
    me.set_component("Rigidbody", rb, "useGravity", True)
    me.set_component("Rigidbody", rb, "mass", 1.0)

    box = me.add_component("Collider")
    me.set_component("Collider", box, "shape", 0)         # 0 = box
    me.set_component("Collider", box, "size", BOX_SIZE)

    Physics.gravity = [0, GRAVITY, 0]
    g = Physics.gravity
    log("[py] gravity =", g[0], g[1], g[2])


def on_key(code):
    if code in ("Space", "W", "ArrowUp"):
        me = Entity.self()
        if me.is_grounded() and me.jump(JUMP_V):
            v = me.velocity()
            log("[py] jumped, v =", v[0], v[1], v[2])


def on_tick(dt):
    me = Entity.self()
    v = me.velocity()
    log("[py] tick v =", v[0], v[1], v[2])
```

> 若你的构建仍要求 `on_start(dt)` 形参，参考 `projects/script_comp/scripts/jump.py`；两种写法的差异来自“契约测试传参”和“Play 派发不传参”，属于已知口径问题（待验证）。

音频示例：

```python
def on_start():
    me = Entity.self()
    a = me.add_component("Audio")
    me.set_component("Audio", a, "clip", "audio/bgm_home.ogg")
    me.set_component("Audio", a, "volume", 0.8)
    me.set_component("Audio", a, "loop", True)

    AudioListener.volume = 0.7
    log("[py] play =", me.play())
    log("[py] one_shot =", me.play_one_shot("audio/sfx/hit.ogg", 0.9))
```

## 5. 打包 `.pybe`

```powershell
pybec <in.py> -o <out.pybe> [--abi cp311-x64] [--optimize 0|1|2] [--strip]
```

- body 是 CPython 3.11 `compile(..., optimize=N)` + marshal 的 code object 字节。
- **`--optimize 2` 是默认值**：去掉 `assert` 与 docstring；`--strip` 额外把 `co_filename` 换成 `<pybe>`、清空行号表，体积更小但报错不再带源码行。
- `--abi` 必须与运行环境的解释器标签一致（如 `cp311-x64`）。
- 加载期校验：ABI 不符会报

```text
PYBE ABI 不符：<文件> 期望 cp310-x64 实际 cp312-x64（请用匹配的 CPython 重新打包）
```

- 发布容器还会校验源文件哈希；不匹配拒绝加载。
- 容器损坏给可读错误，不崩进程。

## 6. 写 Python 的硬约束

1. **不要用 `assert` 做参数校验。** 默认 `optimize=2` 会把 `assert` 整段剥掉，线上等于没写。用显式抛错：

```python
if speed <= 0:
    raise ValueError("speed 必须 > 0")
```

2. **异常对象不能直接进 `log`**（会变成 `nil`），先 `str(err)`。
3. **跨语言只传** `number`、`string`、`bool`、`list`、`dict`；不传引擎内部对象。
4. **不要阻塞**：脚本跑在帧循环里，长循环、`time.sleep` 会掉帧。
5. **3D 显式 API 被拦截**：`set_position3`、`model_load`、`view3d`、`camera3d_set`、`node3d_set_position` 等（`DIM3_HOST_FNS`）在 Python 侧同样拒绝；3D 场景搭建用 BECF，Python 操作组件/物理/音频。

## 7. 当前边界：`.py` 的派发链

- **已具备**：pyflow 内嵌 CPython 3.11.9、真实执行（`becf-script` 的 `e_py_runtime` / `f_embed_python` 端到端测试，缺 `pyflow.dll` 时返回明确 `Unsupported` 而不是崩）。
- **已验证**：Python 组件契约 13 项、音频契约 5 项（`g_script_components_py`，替身宿主）；`pybec` 打包与 ABI 校验。
- **四语言联跑（`four_lang_v3.json`，2026-12-13）：`exit 0` 但 `started=2 failed=2`**——本次 `.py` 仍是 Stub，Python 这一路没有启动。
- **GAP/待验证**：引擎 `scene_runtime` 的 `ScriptBody` 目前只到 BECF/Lua/C#，`.py` 进编辑器 Play / 无头 Play 的分支仍未接。也就是说：**pyflow 能执行 Python，但“编辑器 Play 里挂 `.py`”这一跳要等派发链补齐**。
- **未验证**：热重载（改 `.py` 后是否需要重开 Play）；真实设备出声；三维位置衰减。

## 8. 网络与写盘限制（设计约束）

| 约束 | 说明 |
|---|---|
| 域名白名单 | 只允许配置里 `net.allow_hosts` 列出的域名；未配置时默认拒绝所有外网 |
| 超时 | 网络调用默认 5 秒超时，可取消；结果回到帧循环，不阻塞主线程 |
| 写盘范围 | 只能写用户数据目录（exe 同目录 `userdata/`、`%LOCALAPPDATA%\becf\`） |
| 包内只读 | 往发布包目录写会直接被拒绝 |

> 这四条是脚本规范里的既有设计约束；本轮没有在 pyflow 后端上逐条复验，按**未验证**对待。

越界时报错形如 `net_denied: <host>`、`write_denied: 禁止写入包内/只读路径 ...`。

## 9. 常见问题

**启动报 `[py] Unsupported` / 缺 pyflow**

正式包没带 `pyflow.dll`，或版本不匹配（版本不符属启动致命错误）。检查 DLL 是否与 exe 同目录。

**打包后运行报 ABI 不符**

用与运行环境一致的 Python 版本重新打包，`--abi` 要与解释器标签完全一致。

**`assert` 没生效**

`optimize=2` 会剥掉断言，改用 `raise`。

**脚本能编译但 Play 不跑**

看日志 `[script-lang] language=py exec=…`；若是 `unsupported`，属于 §7 的派发链 GAP，改用 BECF 或 Lua 过渡。

## 10. 2026-12-13 管道小鸟3D 实测补充

当前 release 无头链路已能加载 `pyflow.dll`（日志：`backend=pyflow path=pyflow.dll version=1.0.0 abi3.11-becf1`），并在 `Bird` 实体上与 BECF、Lua 同时运行。300/900 帧 Play 均为 `started=3 failed=0`。

Python 脚本绑定 `update` 事件，使用 `on_start()` 与 `on_update(dt)`。它读取 BECF 写入的 `StateBridge`，渲染 Ready/GameOver 提示，并按真实帧间隔统计 FPS：

```python
import becf

frame_count = 0
fps = 60.0
fps_accum = 0.0
last_state = ""

def on_start():
    global frame_count, fps, fps_accum, last_state
    frame_count = 0
    fps = 60.0
    fps_accum = 0.0
    last_state = ""
    becf.call("ui_set_text", "FpsHUD", "FPS 60")

def on_update(dt):
    global frame_count, fps, fps_accum, last_state

    frame_count = frame_count + 1
    try:
        delta = float(dt)
    except (TypeError, ValueError):
        delta = 1.0 / 60.0

    if delta > 0.0001:
        fps = fps * 0.9 + (1.0 / delta) * 0.1

    fps_accum = fps_accum + delta
    if fps_accum >= 0.25:
        fps_accum = 0.0
        becf.call("ui_set_text", "FpsHUD", "FPS %d" % int(round(fps)))

    state = becf.call("ui_get_text", "StateBridge")
    if state is None:
        state = "READY"

    if state == last_state:
        return
    last_state = state

    if state == "READY":
        becf.call("ui_set_text", "ReadyHUD", "READY  点击按钮或按空格扇翅")
        becf.call("ui_visible", "ReadyHUD", True)
    elif state == "PLAY":
        becf.call("ui_set_text", "ReadyHUD", "")
        becf.call("ui_visible", "ReadyHUD", False)
    elif state == "OVER":
        score = becf.call("ui_get_text", "ScoreBridge") or "0"
        becf.call("ui_set_text", "ReadyHUD", "游戏结束  得分 " + str(score))
        becf.call("ui_visible", "ReadyHUD", True)
```

本次实测中，`\n` 可以在当前帧 UI 文本里显示，但运行期场景保存后再用 `--ui-capture` 加载时，未转义换行曾导致 `.bscene` 解析失败（`未知指令`）。因此管道小鸟的运行期 HUD 暂时使用空格分隔的单行文本；若要保留多行文本，需要引擎组修复运行期场景文本转义。

本次实测成功的调用：

- `becf.call("ui_set_text", name, text)`；
- `becf.call("ui_get_text", name)`，返回字符串或 `None`；
- `becf.call("ui_visible", name, True/False)`；
- `log(...)`；
- Python 全局变量在同一脚本 VM 的帧间保留。

无头日志中可看到 `[py] Ready HUD shown`、`[py] Ready HUD hidden`、`[py] GameOver HUD shown score=0`，FPS 文本由 `FPS --` 更新为 `FPS 60`。

---

## 本文依据

- 源码：`E:\becf\crates\becf-script\src\pyhost\mod.rs`（事件扫描 898-1033、`optimize` 1138-1210）、`pyhost\bridge.rs:51`（3D 拦截）、`src\bin\pybec.rs`（`--optimize` 默认 2）、`crates\pyflow\build.rs`（内嵌 CPython 3.11.9 + 冻结模块）。
- 样例：`E:\becf\projects\script_comp\scripts\jump.py`、`audio.py`。
- 文档：`E:\becf\docs\port\脚本组件引用-三语言-20261213.md`（§2 API、§5 日志、§7 GAP-5）、`E:\becf\docs\port\完成-无头-20261213.md:267`（Python Stub 现状）、`E:\becf\docs\打包瘦身\report.md:64-73`（optimize=2 与 `--strip` 实测）。
- 测试：`cargo test -p becf-script --test g_script_components_py -- --test-threads=1`（13 passed）；`e_py_runtime` / `f_embed_python` / `e_py_missing`（pyflow 真实执行与缺失路径）。
