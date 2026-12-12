"""pyflow：BECF 2D 脚本运行时的 Python 包。

只暴露 2D 绘制与节点能力；3D 调用由原生层和 Python 层双重拒绝。
"""

import json as _json

import _pyflow_native as _native

__version__ = "1.0.0"


def emit(name, payload=None):
    """把脚本事件以 JSON 文本转发给宿主 vtable。

    宿主未注册或回调失败时抛出 RuntimeError；不静默吞掉事件。
    """
    if not isinstance(name, str):
        raise TypeError("pyflow.emit 的事件名必须是字符串")
    return _native.emit(name, _json.dumps(payload, ensure_ascii=False, default=str))
