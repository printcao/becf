//! 节点体系：场景图容器、变换、键值属性、遍历 / 查询 / 增删改。
//!
//! 设计口径（docs/port/00 第 1、4 节）：
//! - 节点是纯运行时数据，不含任何资产顶点 / 纹理字节；
//! - 跨 dll 只传 POD（[`SfTransform`] / 数值 / 字符串缓冲），不跨边界传 Rust 结构；
//! - 本模块只提供通用场景图能力，**不写任何 engine 玩法**（玩法在 mainstream.dll）。
//!
//! 节点 id 从 1 开始，0 表示无效 / 未找到。

use std::collections::HashMap;

/// 节点类型。数值即 C ABI 上的 kind 编码，新增类型只能追加，不能改已有编号。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum NodeKind {
    Root = 0,
    Group = 1,
    Mesh = 2,
    Sprite = 3,
    Light = 4,
    Camera = 5,
    Trigger = 6,
    Dialogue = 7,
    Interact = 8,
}

impl NodeKind {
    pub fn from_u32(v: u32) -> Option<Self> {
        Some(match v {
            0 => NodeKind::Root,
            1 => NodeKind::Group,
            2 => NodeKind::Mesh,
            3 => NodeKind::Sprite,
            4 => NodeKind::Light,
            5 => NodeKind::Camera,
            6 => NodeKind::Trigger,
            7 => NodeKind::Dialogue,
            8 => NodeKind::Interact,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            NodeKind::Root => "Root",
            NodeKind::Group => "Group",
            NodeKind::Mesh => "Mesh",
            NodeKind::Sprite => "Sprite",
            NodeKind::Light => "Light",
            NodeKind::Camera => "Camera",
            NodeKind::Trigger => "Trigger",
            NodeKind::Dialogue => "Dialogue",
            NodeKind::Interact => "Interact",
        }
    }
}

/// 变换 POD：位置 + 绕 Y 轴朝向（弧度）。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[repr(C)]
pub struct SfTransform {
    pub x: f32,
    pub y: f32,
    pub z: f32,
    pub yaw: f32,
}

impl SfTransform {
    pub fn new(x: f32, y: f32, z: f32, yaw: f32) -> Self {
        Self { x, y, z, yaw }
    }
}

/// 场景图节点。属性为字符串键值（跨 dll 最稳），数值由游戏层自行解析。
#[derive(Clone, Debug)]
pub struct Node {
    pub id: u32,
    pub kind: NodeKind,
    pub name: String,
    pub parent: Option<u32>,
    pub transform: SfTransform,
    pub props: Vec<(String, String)>,
    pub children: Vec<u32>,
}

impl Node {
    pub fn get_prop(&self, key: &str) -> Option<&str> {
        self.props
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    pub fn set_prop(&mut self, key: &str, value: &str) {
        if let Some(slot) = self.props.iter_mut().find(|(k, _)| k == key) {
            slot.1.clear();
            slot.1.push_str(value);
        } else {
            self.props
                .push((key.to_string(), value.to_string()));
        }
    }
}

/// 场景图：id → 节点，另存根节点顺序与名字索引。
#[derive(Debug, Default)]
pub struct SceneGraph {
    nodes: HashMap<u32, Node>,
    roots: Vec<u32>,
    next_id: u32,
}

impl SceneGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.nodes.clear();
        self.roots.clear();
        self.next_id = 0;
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// 创建节点。parent 为 0 表示挂到根；父节点不存在时返回 0。
    pub fn create(
        &mut self,
        kind: NodeKind,
        name: &str,
        parent: u32,
        transform: SfTransform,
    ) -> u32 {
        if parent != 0 && !self.nodes.contains_key(&parent) {
            return 0;
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        let parent_opt = if parent == 0 { None } else { Some(parent) };
        let node = Node {
            id,
            kind,
            name: name.to_string(),
            parent: parent_opt,
            transform,
            props: Vec::new(),
            children: Vec::new(),
        };
        self.nodes.insert(id, node);
        if let Some(p) = parent_opt {
            if let Some(pn) = self.nodes.get_mut(&p) {
                pn.children.push(id);
            }
        } else {
            self.roots.push(id);
        }
        id
    }

    /// 删除节点及其全部后代；返回是否删除成功。
    pub fn destroy(&mut self, id: u32) -> bool {
        let Some(node) = self.nodes.get(&id) else {
            return false;
        };
        let parent = node.parent;
        let mut stack = vec![id];
        let mut doomed = Vec::new();
        while let Some(cur) = stack.pop() {
            if let Some(n) = self.nodes.get(&cur) {
                doomed.push(cur);
                stack.extend(n.children.iter().copied());
            }
        }
        for d in doomed {
            self.nodes.remove(&d);
        }
        if let Some(p) = parent {
            if let Some(pn) = self.nodes.get_mut(&p) {
                pn.children.retain(|c| *c != id);
            }
        } else {
            self.roots.retain(|r| *r != id);
        }
        true
    }

    pub fn exists(&self, id: u32) -> bool {
        self.nodes.contains_key(&id)
    }

    pub fn kind(&self, id: u32) -> Option<NodeKind> {
        self.nodes.get(&id).map(|n| n.kind)
    }

    pub fn name(&self, id: u32) -> Option<&str> {
        self.nodes.get(&id).map(|n| n.name.as_str())
    }

    pub fn parent(&self, id: u32) -> Option<u32> {
        self.nodes.get(&id).and_then(|n| n.parent)
    }

    pub fn transform(&self, id: u32) -> Option<SfTransform> {
        self.nodes.get(&id).map(|n| n.transform)
    }

    pub fn set_transform(&mut self, id: u32, t: SfTransform) -> bool {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.transform = t;
            true
        } else {
            false
        }
    }

    pub fn move_to(&mut self, id: u32, x: f32, y: f32, z: f32, yaw: f32) -> bool {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.transform = SfTransform::new(x, y, z, yaw);
            true
        } else {
            false
        }
    }

    pub fn set_prop(&mut self, id: u32, key: &str, value: &str) -> bool {
        if let Some(n) = self.nodes.get_mut(&id) {
            n.set_prop(key, value);
            true
        } else {
            false
        }
    }

    pub fn get_prop(&self, id: u32, key: &str) -> Option<&str> {
        self.nodes.get(&id).and_then(|n| n.get_prop(key))
    }

    pub fn children(&self, id: u32) -> &[u32] {
        self.nodes
            .get(&id)
            .map(|n| n.children.as_slice())
            .unwrap_or(&[])
    }

    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    /// 深度优先遍历，返回 (id, depth)。
    pub fn traverse(&self) -> Vec<(u32, i32)> {
        let mut out = Vec::new();
        let mut stack: Vec<(u32, i32)> = self.roots.iter().rev().map(|r| (*r, 0)).collect();
        while let Some((id, depth)) = stack.pop() {
            if !self.nodes.contains_key(&id) {
                continue;
            }
            out.push((id, depth));
            if let Some(n) = self.nodes.get(&id) {
                for c in n.children.iter().rev() {
                    stack.push((*c, depth + 1));
                }
            }
        }
        out
    }

    /// 按名字查找第一个节点（DFS 顺序）。
    pub fn find_by_name(&self, name: &str) -> Option<u32> {
        for (id, _) in self.traverse() {
            if self.nodes.get(&id).map(|n| n.name == name).unwrap_or(false) {
                return Some(id);
            }
        }
        None
    }

    /// 按类型收集全部节点 id。
    pub fn find_by_kind(&self, kind: NodeKind) -> Vec<u32> {
        self.traverse()
            .into_iter()
            .filter(|(id, _)| self.kind(*id) == Some(kind))
            .map(|(id, _)| id)
            .collect()
    }
}

// ───────────────────────── C ABI ─────────────────────────

use std::ffi::c_void;
use std::sync::{Mutex, OnceLock};

static GRAPH: OnceLock<Mutex<SceneGraph>> = OnceLock::new();

fn graph() -> &'static Mutex<SceneGraph> {
    GRAPH.get_or_init(|| Mutex::new(SceneGraph::new()))
}

/// 锁中毒时取回内部数据，绝不因 panic 跨 FFI 中止进程（release panic=abort）。
pub(crate) fn lock_graph() -> std::sync::MutexGuard<'static, SceneGraph> {
    graph().lock().unwrap_or_else(|e| e.into_inner())
}

fn read_cstr(ptr: *const u8, len: usize) -> String {
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}

/// 把字符串写入调用方缓冲。返回不含 NUL 的字节长度；
/// 缓冲不足时返回所需长度（正数）且不写入；成功写入时返回字节数并补 NUL。
fn write_str(out: *mut u8, cap: usize, s: &str) -> i32 {
    let bytes = s.as_bytes();
    if out.is_null() || cap <= bytes.len() {
        return bytes.len() as i32;
    }
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), out, bytes.len());
        *out.add(bytes.len()) = 0;
    }
    bytes.len() as i32
}

#[no_mangle]
pub extern "C" fn sf_node_clear() {
    lock_graph().clear();
}

#[no_mangle]
pub extern "C" fn sf_node_count() -> u32 {
    lock_graph().len() as u32
}

/// 创建节点。kind 见 [`NodeKind`]；parent=0 挂根。成功返回 id，失败返回 0。
#[no_mangle]
pub extern "C" fn sf_node_create(
    kind: u32,
    name: *const u8,
    name_len: usize,
    parent: u32,
    x: f32,
    y: f32,
    z: f32,
    yaw: f32,
) -> u32 {
    let Some(k) = NodeKind::from_u32(kind) else {
        return 0;
    };
    let name = read_cstr(name, name_len);
    lock_graph()
        .create(k, &name, parent, SfTransform::new(x, y, z, yaw))
}

#[no_mangle]
pub extern "C" fn sf_node_destroy(id: u32) -> i32 {
    if lock_graph().destroy(id) {
        0
    } else {
        -1
    }
}

#[no_mangle]
pub extern "C" fn sf_node_move(id: u32, x: f32, y: f32, z: f32, yaw: f32) -> i32 {
    if lock_graph().move_to(id, x, y, z, yaw) {
        0
    } else {
        -1
    }
}

/// 读取变换到 out（非空）。成功 0，节点不存在 -1。
#[no_mangle]
pub extern "C" fn sf_node_get_transform(id: u32, out: *mut SfTransform) -> i32 {
    if out.is_null() {
        return -2;
    }
    let g = lock_graph();
    match g.transform(id) {
        Some(t) => {
            unsafe { *out = t };
            0
        }
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn sf_node_set_prop(
    id: u32,
    key: *const u8,
    key_len: usize,
    value: *const u8,
    value_len: usize,
) -> i32 {
    let key = read_cstr(key, key_len);
    let value = read_cstr(value, value_len);
    if lock_graph().set_prop(id, &key, &value) {
        0
    } else {
        -1
    }
}

/// 读属性。返回值约定见 [`write_str`]；节点/键不存在返回 -1。
#[no_mangle]
pub extern "C" fn sf_node_get_prop(
    id: u32,
    key: *const u8,
    key_len: usize,
    out: *mut u8,
    cap: usize,
) -> i32 {
    let key = read_cstr(key, key_len);
    let g = lock_graph();
    match g.get_prop(id, &key) {
        Some(v) => write_str(out, cap, v),
        None => -1,
    }
}

#[no_mangle]
pub extern "C" fn sf_node_find_name(name: *const u8, name_len: usize) -> u32 {
    let name = read_cstr(name, name_len);
    lock_graph().find_by_name(&name).unwrap_or(0)
}

/// 按 kind 收集 id 到 out（容量 cap），返回总数（可能大于 cap）。
#[no_mangle]
pub extern "C" fn sf_node_find_kind(kind: u32, out: *mut u32, cap: u32) -> u32 {
    let Some(k) = NodeKind::from_u32(kind) else {
        return 0;
    };
    let ids = lock_graph().find_by_kind(k);
    if !out.is_null() && cap > 0 {
        let n = ids.len().min(cap as usize);
        unsafe {
            std::ptr::copy_nonoverlapping(ids.as_ptr(), out, n);
        }
    }
    ids.len() as u32
}

#[no_mangle]
pub extern "C" fn sf_node_parent(id: u32) -> u32 {
    lock_graph().parent(id).unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn sf_node_kind(id: u32) -> u32 {
    lock_graph().kind(id).map(|k| k as u32).unwrap_or(u32::MAX)
}

#[no_mangle]
pub extern "C" fn sf_node_child_count(id: u32) -> u32 {
    lock_graph().children(id).len() as u32
}

#[no_mangle]
pub extern "C" fn sf_node_child(id: u32, index: u32) -> u32 {
    lock_graph()
        .children(id)
        .get(index as usize)
        .copied()
        .unwrap_or(0)
}

#[no_mangle]
pub extern "C" fn sf_node_name(id: u32, out: *mut u8, cap: usize) -> i32 {
    let g = lock_graph();
    match g.name(id) {
        Some(n) => write_str(out, cap, n),
        None => -1,
    }
}

/// DFS 枚举全部节点：ids 与 depths 可分别为 null。返回节点总数。
#[no_mangle]
pub extern "C" fn sf_node_enum(ids: *mut u32, depths: *mut i32, cap: u32) -> u32 {
    let trav = lock_graph().traverse();
    let n = trav.len().min(cap as usize);
    if !ids.is_null() {
        unsafe {
            for (i, (id, _)) in trav.iter().take(n).enumerate() {
                *ids.add(i) = *id;
            }
        }
    }
    if !depths.is_null() {
        unsafe {
            for (i, (_, d)) in trav.iter().take(n).enumerate() {
                *depths.add(i) = *d;
            }
        }
    }
    trav.len() as u32
}

/// 仅供同 crate 测试 / 内部使用的句柄类型占位（C ABI 不暴露 Rust 结构）。
#[allow(dead_code)]
pub type NodeHandle = *mut c_void;
