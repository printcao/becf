# Python 脚本教程

becf 引擎支持 Python 脚本，但目前处于「容器与校验可用、运行期执行未接入」的阶段。

这意味着：

- `.py` 的语法、维度和节点绑定静态检查可用；
- `.pybe` 打包可用；
- 加载期 ABI 校验可用；
- 运行期调用会明确返回「CPython 未接入」，不会假装执行。

需要立即生效的游戏逻辑，请使用 BECF 或 Lua。

## 1. 脚本放在哪

```text
<项目>/scripts/<名字>.py
```

在编辑器中给实体添加 **Script** 组件，脚本路径填 `scripts/<名字>.py`，再选择事件。

编辑器运行时读取 `.py` 文件；独立发布包只加载 `.pybe`。

## 2. 当前能力

| 能力 | 状态 |
|---|---|
| 脚本静态检查（维度约束、3D 绑定校验） | 可用 |
| `.pybe` 打包 | 可用 |
| 加载期 ABI 校验 | 可用 |
| 运行期执行 | 未接入，明确报错 |

加载期会校验：

- 脚本声明的维度（2D / 3D）必须与所在场景一致；
- 节点绑定的脚本必须存在且通过静态检查；
- `.pybe` 的 ABI 标签必须与运行环境一致，例如 `cp310-x64` 不能用 `cp312-x64` 的包。

ABI 不符时的报错形如：

```text
PYBE ABI 不符：<文件> 期望 cp310-x64 实际 cp312-x64（请用匹配的 CPython 重新打包）
```

## 3. 脚本写法

事件约定与 Lua、BECF 一致，用 `on_<事件名>` 作为入口函数：

```python
# 每帧一次；dt 为秒
def on_tick(dt):
    t = bb_get("time") or 0.0
    bb_set("anim_phase", t + dt)

def on_start():
    print("hello from python")

def on_interact(target):
    emit("talk", {"who": target})
```

引擎接口与 Lua 侧同名同义：

```text
bb_get / bb_set / bb_has / bb_dump / bb_set_world / bb_error
emit / intent_push / intent_next / intent_count / intent_clear / intent_denied
health / score / prompt / world_to_screen / print
```

跨语言只传 `number`、`string`、`bool`、`list`、`dict`，不传引擎对象句柄。

## 4. 打包

构建项目时，Python 脚本会编译成 `.pybe` 容器。

- `--abi` 必须与实际运行的解释器一致；
- 发布容器会校验 ABI 和源文件哈希，不匹配时拒绝加载。

## 5. 网络与写盘限制

| 约束 | 说明 |
|---|---|
| 域名白名单 | 只允许配置里 `net.allow_hosts` 列出的域名；未配置时默认拒绝所有外网 |
| 超时 | 网络调用默认 5 秒超时，可取消；结果回到帧循环，不阻塞主线程 |
| 写盘范围 | 只能写用户数据目录（exe 同目录 `userdata/`、`%LOCALAPPDATA%\becf\`） |
| 包内只读 | 往发布包目录写会直接被拒绝 |

越界时报错形如 `net_denied: <host>`、`write_denied: 禁止写入包内/只读路径 ...`。

## 6. 当前限制

- Python 逻辑不能在运行期生效；
- 需要立即生效的逻辑，请改用 BECF 或 Lua；
- 已有 Python 代码可以继续按本文规范维护，静态检查与打包仍然有效。

## 7. 常见问题

**启动报「CPython 未接入」**

这是当前预期行为，不是配置错误。改用 BECF 或 Lua。

**打包后运行报 ABI 不符**

用与运行环境一致的 Python 版本重新打包，`--abi` 要与解释器标签完全一致。

**静态检查不通过**

先看报错里的维度（2D / 3D）与节点绑定：脚本声明的维度必须与场景一致，绑定节点必须存在。
