"""BECF 脚本宿主桥。

Python 侧只做 JSON 序列化；实际 2D/3D 策略和 Host 调用由 Rust 宿主执行。
"""

import json as _json

import _pyflow_native as _native


def call(name, *args):
    """调用宿主函数并把 JSON 返回值还原为 Python 对象。"""
    args_json = _json.dumps(list(args), ensure_ascii=False, default=str)
    result_json = _native.host_call(name, args_json)
    return _json.loads(result_json)


def json_call(name, args_json):
    """直接传递 JSON 参数文本，返回宿主 JSON 结果文本。"""
    if not isinstance(args_json, str):
        raise TypeError("json_call 的 args_json 必须是字符串")
    return _native.host_call(name, args_json)


def log(*args):
    """把任意 Python 值格式化后写入宿主日志。"""
    message = " ".join(str(x) for x in args)
    return _native.log(message)
