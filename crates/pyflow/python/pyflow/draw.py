"""pyflow.draw：仅 2D 绘制 API。

所有函数都转调宿主注册的 C vtable。宿主未注册时抛出 RuntimeError，
不会静默成功，也不会回退到外部 Python 运行时。
"""

import _pyflow_native as _native

__all__ = [
    "rect",
    "text",
    "sprite",
    "texture",
    "hud_create",
    "hud_set_text",
    "hud_set_visible",
    "log",
]


def _color(value):
    if isinstance(value, int):
        return value & 0xFFFFFFFF
    raise TypeError("color 必须是 0xAARRGGBB 整数")


def rect(x, y, width, height, color=0xFFFFFFFF):
    """绘制一个 2D 矩形。坐标单位为宿主逻辑像素。"""
    return _native.draw_rect(float(x), float(y), float(width), float(height), _color(color))


def text(x, y, content, size=16.0, color=0xFFFFFFFF):
    """绘制一段 2D 文本。"""
    return _native.draw_text(
        float(x), float(y), str(content), float(size), _color(color)
    )


def sprite(sprite_id, x, y, width, height, rotation=0.0, alpha=1.0):
    """绘制一个已加载的 2D 精灵。"""
    return _native.draw_sprite(
        str(sprite_id),
        float(x),
        float(y),
        float(width),
        float(height),
        float(rotation),
        float(alpha),
    )


def texture(texture_id, path):
    """加载或登记一个 2D 贴图资源。"""
    return _native.load_texture(str(texture_id), str(path))


def hud_create(hud_id, kind, x, y, width, height):
    """创建一个 2D HUD 节点。kind 仅允许文本/图片/面板等 2D 类型。"""
    return _native.hud_create(
        str(hud_id), str(kind), float(x), float(y), float(width), float(height)
    )


def hud_set_text(hud_id, content):
    """更新 2D HUD 文本。"""
    return _native.hud_set_text(str(hud_id), str(content))


def hud_set_visible(hud_id, visible):
    """显示/隐藏 2D HUD 节点。"""
    return _native.hud_set_visible(str(hud_id), bool(visible))


def log(message):
    """输出一条脚本日志。"""
    return _native.log(str(message))
