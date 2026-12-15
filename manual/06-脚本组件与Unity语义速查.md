# 脚本组件与 Unity 语义速查

一页纸对照：四种语言怎么拿实体、怎么加组件、物理与音频怎么写、Unity 名字怎么映射、哪些坑会踩。

> 同步日期：2026-12-13。状态：**已验证** / **待验证** / **GAP**。示例都标了语言与文件扩展名，可直接复制。

## 1. 入口对照

| 项 | BECF | Lua 5.4 | Python（pyflow） | C# 5 |
|---|---|---|---|---|
| 文件扩展名 | `.becf` | `.lua` | `.py` | `.cs` |
| 拿当前实体 | `entity_id()` | `Entity.self()` | `Entity.self()` | `gameObject`（harness 注入） |
| 加组件 | `add_component(me, "Rigidbody")` | `me:add_component("Rigidbody")` | `me.add_component("Rigidbody")` | `go.AddComponent<Rigidbody>()` |
| 启动事件 | `on start()` | `on_start()` | `on_start()` | `void OnStart()` / `Start()`（harness 约定） |
| 帧事件 | `on tick(dt)` | `on_tick(dt)` | `on_tick(dt)` | `Update(dt)`（harness 约定） |
| 按键事件 | `on key(code)` | `on_key(code)` | `on_key(code)` | `KeyPressed("space")` |
| 未知组件 | 返回 `-1` | 抛错，`pcall` 捕获 | 抛 `RuntimeError`，`try/except` | `AddComponent` 返回 `null` |
| 执行状态 | 已验证（无头 Play） | 已验证（无头 Play） | pyflow 可执行；Play 派发待验证 | 编译/打包/运行已验证；物理音频宿主未接线 |

### 1.1 四语言联跑实测（2026-12-13，`four_lang_v3.json`）

| 结果 | 事实 |
|---|---|
| 进程 | `exit 0`，但 `started=2 failed=2` |
| BECF | `add_component("BoxCollider")` 报未知组件（别名未落地） |
| Lua | `set_component` 在真机宿主失败，`start` 中止 |
| Python | 仍 Stub，未启动 |
| C# | 全部 `E_UNKNOWN_FN`（宿主函数未接线） |

结论：**“四语言组件都已打通”不成立**。能确定可用的只有“命令层 op 通用 + BECF 的 `Rigidbody`/`Collider` 引擎名”。

## 2. 组件 API

| 能力 | BECF | Lua | Python | C# |
|---|---|---|---|---|
| 加 | `add_component(e, k)` | `e:add_component(k)` | `e.add_component(k)` | `go.AddComponent<T>()` / `AddComponent(string)` |
| 读字段 | `get_component(e, k, i, f)` | `e:get_component(k, i, f)` | `e.get_component(k, i, f)` | `ref.Get(f)` / `ComponentRef` |
| 写字段 | `set_component(e, k, i, f, v)` | `e:set_component(k, i, f, v)` | `e.set_component(k, i, f, v)` | `ref.Set(f, v)` |
| 删 | `remove_component(e, k, i)` | `e:remove_component(k[, i])` | `e.remove_component(k, i=0)` | `go.RemoveComponent<T>()` |
| 列 | `components(e)` | 无（用无头 `components` op） | 无（用无头 `components` op） | `go.GetComponents<T>()` |
| 简写（index=0） | 无 | `e:component_get(k, f)` / `e:component_set(k, f, v)` | `e.component_get(k, f)` / `e.component_set(k, f, v)` | 无 |

返回值：`add_component` 成功=实例下标（唯一组件重复加=已有下标），失败=`-1`（BECF）/抛错（Lua/Python）。

> C# 的组件反射能力已实现并通过 csc 编译测试，但 `SceneRuntime::EntityHost` 的运行期接线未完成：`GetComponent/Set` 在运行期可能返回 `E_UNKNOWN_FN`。标 **GAP**。

## 3. 物理

| 能力 | BECF | Lua | Python | C# |
|---|---|---|---|---|
| 世界重力 | `set_gravity(x,y,z)` / `get_gravity()` | `Physics.gravity = {0,-9.81,0}` / `Physics.gravity` | `Physics.gravity = [0,-9.81,0]` / `Physics.gravity` | `Physics.gravity`（`Vec3`） |
| 重力开关 | `set_component(me,"Rigidbody",i,"useGravity",true)` | `me:set_component("Rigidbody",i,"useGravity",true)` | `me.set_component("Rigidbody",i,"useGravity",True)` | `rb.useGravity = true` |
| 读速度 | `rigidbody_velocity(e)` | `e:velocity()` | `e.velocity()` | `rb.velocity` |
| 写速度 | `set_rigidbody_velocity(e,x,y,z)` | `e:set_velocity({x,y,z})` | `e.set_velocity([x,y,z])` | `rb.velocity = v` |
| 接地 | `is_grounded(e)` | `e:is_grounded()` | `e.is_grounded()` | `Physics.IsGrounded(go)` |
| 跳 | `try_jump(e, v)` | `e:jump(v)` | `e.jump(v)` | `rb.velocity.y = 6.5`（demo） |
| 力/冲量 | `add_force(e,x,y,z)` / `add_impulse(e,x,y,z)` | `e:add_force({..})` / `e:add_impulse({..})` | `e.add_force([..])` / `e.add_impulse([..])` | 由宿主 `add_force` op 提供 |

默认重力 `(0,-9.81,0)`；示例里常用 `-18` 只是为了跳得利落，不是默认值。

## 4. 音频

| 能力 | BECF | Lua | Python | C# |
|---|---|---|---|---|
| 加音源 | `add_component(me,"Audio")` | `me:add_component("Audio")` | `me.add_component("Audio")` | `go.AddComponent<AudioSource>()` |
| 设 clip | `set_component(me,"Audio",a,"clip","a.ogg")` | `me:set_component("Audio",a,"clip","a.ogg")` | 同 Lua | `src.clip = "a.ogg"` |
| 播 / 停 / 暂停 / 继续 | `audio_play(e)` 等 | `e:play()` / `stop()` / `pause()` / `resume()` | 同 Lua | `src.Play()` / `Stop()` / `Pause()` / `Resume()` |
| 一次性 | `audio_play_one_shot(e, clip, vol)` | `e:play_one_shot(clip[, vol])` | `e.play_one_shot(clip, vol=1.0)` | `src.PlayOneShot(clip[, vol])` |
| 监听器音量 | `audio_listener_volume()` / `set_audio_listener_volume(v)` | `AudioListener.volume` | `AudioListener.volume` | `AudioListener.volume` |
| 状态 | `audio_state(e)` | `e:audio_state()` | `e:audio_state()` | 无（用 `audio_state` op） |

AudioSource 字段：`clip` `volume` `pitch` `loop`(=`looping`) `mute` `play_on_awake` `spatial_blend` `min_distance`(=`min_dist`) `max_distance`(=`max_dist`)。
`AudioListener` 每实体唯一；`AudioSource` 可多实例。

## 5. 组件名与别名

| Unity 名 | 脚本里写 | 无头 op 是否认 Unity 名 |
|---|---|---|
| `AudioSource` | `Audio` | 认 |
| `BoxCollider` / `SphereCollider` / `CapsuleCollider` | `Collider`（`shape=0/1/2`） | 认 |
| `MeshRenderer` / `MeshFilter` | `Mesh` | 认 |
| `AudioListener` | `AudioListener`（或 `listener` / `监听器`） | 认 |
| `Transform` | `Transform`（固有） | 认 |

字段别名：`useGravity→gravity`、`isKinematic→kinematic`、`loop↔looping`、`minDistance↔min_dist`、`maxDistance↔max_dist`、`isTrigger→is_trigger`。camelCase 统一转 snake_case。

> 脚本层注意：`ComponentKind::parse` 目前**不认** `BoxCollider` / `AudioSource` 这类 Unity 名（2026-12-13 实测），脚本里请写 `Collider` / `Audio`；Unity 名只在无头命令 op 层可用（GAP-1）。

## 6. 唯一组件、多实例与写回

| 规则 | 说明 |
|---|---|
| 唯一组件 | `Rigidbody / Camera / Light / Particle / Terrain / Ui / Physics`、`AudioListener`；重复加返回已有下标 |
| 可多实例 | `Collider`、`Script`、`Audio`（AudioSource）；按 `index` 区分 |
| 一行一实例 | `.bscene` 里一个 `component` 行 = 一个实例，按行序读回；不要写 `Script[1]` |
| 运行期创建 | 标 `runtime`；`save_scene()` 默认不写回，`Stop` 回滚到 Play 前快照 |
| 当前缺口 | 脚本 `add_component` 绕过 `RuntimeApi.created`，Play 中手动保存仍可能写进 `.bscene`（部分 GAP） |
| 需要留档 | 用 `save_runtime` / `save_runtime_scene()`，不是普通保存 |
| 新增 Script | 运行期加的 Script 组件不会获得当前 Play 的 `on_start` |

## 7. 常见错误速查

| 现象 | 原因 | 处理 |
|---|---|---|
| `add_component 未知组件 "X"` | 名字不在 `ComponentKind::parse` | 用表里的 Unity 名或引擎名；BECF 检查返回值 `-1` |
| `组件不存在或字段名/类型不对` | 旧构建 `EntityHost` 未实现 `set/get`，或字段名/类型错 | 换新构建；字段按 schema；布尔用 `true`/`True` |
| 加了 Rigidbody 但物体不动 | `SceneRuntime::update` 不推进物理（旧构建 GAP） | 用 `physics_step` 或无头 `pipeline` 验证；以最新 `docs/port` 为准 |
| 未知组件让整个 `start` 中止 | Lua/Python 抛错未捕获 | `pcall` / `try-except` |
| `assert` 线上不生效 | Python 默认 `optimize=2` 剥断言 | 用 `raise` |
| Play 后场景多了组件 | 运行期组件保存泄漏 | 不手动保存运行时场景；用 `save_runtime` 留档 |
| 音频无声音 | 无输出设备 / clip 路径错 / 解码失败 | 看 `[audio]` 日志；失败会返回 0 并带原因，不静默 |
| C# 报 `CS0246 AudioSource` | 复用了旧宿主 dll | 重建 `art/host` 后再打包（`HOST_STALE` 闸） |
| 包在 `dist` 里越长越大 | C# 运行期缓存写进包 | `$env:BECF_CSHARP_CACHE=<包外目录>` |
| 正式包 `scripts/` 只有 `.dll`、找不到 `plane.cs` | C# 已在打包期预编译，源码只留在项目根 | 改 `E:\becf\projects\飞机大战\scripts\plane.cs`，重跑 `tools\pack-plane.ps1` |
| `--capture` 退出 0 却没图 | 包不完整 / staging 交换中 | 看 PNG + 日志非空 + `started=1` |

## 7.5 2026-12-13 管道小鸟3D 无头实测

项目 `E:\becf\projects\管道小鸟3D` 在 `Bird` 实体上同时绑定 BECF、Lua、Python 三个 `update` 脚本。无头 Play 日志确认：

- `started=3 failed=0`；
- 300 帧：`update_calls=900`；
- 900 帧：`update_calls=2700`；
- BECF 负责重力、碰撞、计分、重开、相机；Lua 负责分数 HUD；Python 负责 Ready/GameOver/FPS。

本次实测可用的 SceneRuntime 宿主调用：

| 类别 | 调用 | 实测结果 |
|---|---|---|
| 变换 | `set_pos_of(id, x, y, z)` | 鸟、管道、相机位置随帧变化；最终位置写入 Play 报告 |
| 旋转 | `set_yaw_of(id, yaw)` | 相机保持侧视朝向 |
| UI 文本 | `ui_set_text(name, text)` / `ui_get_text(name)` | 分数桥、状态桥、HUD 文本更新 |
| UI 显隐 | `ui_visible(name, bool)` | Ready、FlapButton、RestartButton 按状态切换 |
| UI 点击 | `ui_clicked(name)` | `--ui-capture` 合成点击 FlapButton 后进入 PLAY |
| 键盘 | `key_pressed("space"/"r"/"p")` | `--play-script` 帧注入后触发扇翅、重开、相机切换；`c` 尚未进入无头键名表，脚本用 `c or p` 兼容 |
| 日志 | `log(text)` | 输出为 `[script] Bird: ...` |

注意：

1. `set_pos_of` / `set_yaw_of` 本次使用无头编辑日志中的数字实体 ID；UI 函数可直接使用节点名称。
2. `--play-script` 只验证键盘注入；`--ui-capture` 验证合成鼠标点击。真实窗口鼠标事件是否已从 winit 输入接到 `SceneRuntime::ui_pointer_input`，仍需打包后的窗口冒烟确认。
3. 管道小鸟的碰撞是 BECF 内 AABB 判定，不依赖 Rigidbody/Collider 物理步进；这是当前无头链路下已验证的玩法实现方式。
4. 三个脚本共享 UI 文本桥，而不是共享脚本全局变量：BECF 写 `ScoreBridge`/`StateBridge`，Lua/Python 读取后渲染各自 HUD。

## 7.6 骨骼蒙皮与动画（2026-12-13 已接入）

| Unity 概念 | BECF 实现 | 说明 |
|---|---|---|
| SkinnedMeshRenderer | `.level` 的 `model/<id>` + `skin/<id>`（SKN1） | 每顶点 4 权重/4 关节，bind 局部 TRS + IBM |
| AnimationClip | `anim/<id>/<clip>`（ANM1） | 每个 FBX AnimationStack 一条；T/R/S 通道，四元数 slerp |
| Animator | `SkinRuntime` | 每实体独立播放状态；`update(dt)`、`select_clip(name)`、`pose_matrices()` |
| Play / Edit | `set_skin_playing` | Edit 冻结 bind；Play 每帧推进；Game 共用同一结果 |

无头/截图辅助：

```text
BECF_SKIN_CLIP=Cecilia_Idle
BECF_SKIN_TIME=0.5
```

实测：Cecilia 244 骨骼、219,474 带权顶点、73,158 三角；`t=0/0.5/1.0s` 最大顶点位移 `0/0.505307/0.227139`，像素变化 `12,721/5,901`。Aria 445 骨骼、128,565 顶点、42,855 三角，bind 回读 `0.000431`。引擎全量 lib 测试 `379 passed / 0 failed / 1 ignored`。证据：`docs/验收/model-skin-anim-20261213/报告.md`。

## 8. 本文依据

- `docs/port/脚本组件引用-三语言-20261213.md`（API 矩阵、别名、GAP-1~6）
- `docs/port/物理脚本-20261213.md`、`docs/port/音频脚本-20261213.md`（C# 侧与宿主契约）
- `docs/port/引擎规则变更-移植影响-20261213.md`（`stop()` 回滚、`save_scene` 默认、一行一实例）
- `docs/port/Unity组件矩阵-20261213.md`、`docs/port/音频组件-20261213.md`（字段表与已验证单测）
- 样例：`projects/script_comp/scripts/{jump,audio}.{becf,lua,py}`
