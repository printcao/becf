"""pyflow.node：仅 2D 节点操作。

3D 节点类型和 3D 宿主函数不会注册到 vtable；若脚本尝试操作 3D 节点，
这里会抛出明确的 Python RuntimeError，而不是静默返回 None。
"""

import _pyflow_native as _native

__all__ = [
    "create",
    "destroy",
    "set_visible",
    "set_position",
    "set_layer",
    "is_3d_kind",
]

# 与 becf-script backend 的 3D 节点清单保持同一口径的运行期第二道闸。
_3D_KINDS = frozenset(
    {
        "Mesh",
        "Model",
        "SkinnedMesh",
        "Camera3D",
        "Light3D",
        "DirectionalLight",
        "PointLight",
        "SpotLight",
        "RigidBody3D",
        "Collider3D",
        "CharacterController3D",
        "Terrain",
        "Skybox",
        "ParticleSystem3D",
    }
)


def is_3d_kind(kind):
    return str(kind) in _3D_KINDS


def create(node_id, kind, x=0.0, y=0.0):
    """创建 2D 节点；3D 类型直接抛异常。"""
    kind = str(kind)
    if is_3d_kind(kind):
        raise RuntimeError(f"pyflow.node 拒绝创建 3D 节点: {kind}")
    return _native.node_create(str(node_id), kind, float(x), float(y))


def destroy(node_id):
    """销毁 2D 节点。"""
    return _native.node_destroy(str(node_id))


def set_visible(node_id, visible):
    """设置 2D 节点显隐。"""
    return _native.node_set_visible(str(node_id), bool(visible))


def set_position(node_id, x, y):
    """设置 2D 节点位置。"""
    return _native.node_set_position(str(node_id), float(x), float(y))


def set_layer(node_id, layer):
    """设置 2D 节点层级。"""
    return _native.node_set_layer(str(node_id), int(layer))
