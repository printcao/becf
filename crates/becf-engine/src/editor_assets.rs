//! 编辑器数据层：Outliner 层级行与 Assets 资源引用聚合。
//!
//! 本模块只接收普通结构体和切片，不访问 [`crate::entity::EntityWorld`]，
//! 也不负责绘制、磁盘读取或 UI 状态管理；实体到 [`EntityNode`] 的适配由集成方完成。

use std::collections::{HashMap, HashSet};

/// 集成方从 `EntityWorld` 逐实体填充的 Outliner 输入数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EntityNode {
    /// 实体 ID。
    pub id: u64,
    /// 父实体 ID；`None` 表示根节点。
    pub parent: Option<u64>,
    /// 实体显示名。
    pub name: String,
    /// 实体主类型，例如 `"Mesh"`、`"Camera"`、`"Light"`、`"Group"`。
    pub kind: String,
    /// 已挂载组件名，例如 `["Mesh", "Light", "Collider"]`。
    pub components: Vec<String>,
    /// 是否可见。
    pub visible: bool,
    /// 是否锁定编辑。
    pub locked: bool,
    /// 是否处于激活状态。
    pub active: bool,
}

/// Outliner 中一行可直接用于绘制的数据。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlinerRow {
    /// 实体 ID。
    pub id: u64,
    /// 层级深度，根节点为 0。
    pub depth: usize,
    /// 实体显示名。
    pub name: String,
    /// 实体主类型。
    pub kind: String,
    /// 按固定顺序整理后的类型/组件徽标。
    pub badges: Vec<String>,
    /// 是否可见。
    pub visible: bool,
    /// 是否锁定。
    pub locked: bool,
    /// 是否存在子节点。
    pub has_children: bool,
    /// 当前是否展开；未展开的节点不会输出子级。
    pub expanded: bool,
}

/// 徽标的固定显示顺序；只保留实体实际拥有的组件。
///
/// P0-ICON：名单与 [`crate::icon_registry::IconKind`] 一一对应（常用 `ComponentKind`
/// 全覆盖），新增组件只要进注册表就在这里补一行，避免「树里看不出是什么」。
const BADGE_ORDER: &[&str] = &[
    "Mesh",
    "Camera",
    "Light",
    "Ui",
    "Collider",
    "Rigidbody",
    "Script",
    "Audio",
    "Terrain",
    "Particle",
    "Sprite",
    "VolumeCloud",
    "Sky",
    "Water",
    "ProceduralMesh",
    "Animator",
    "AudioListener",
    "Dialogue",
    "Trigger",
];

/// 按固定顺序返回实体拥有的徽标。
///
/// 未出现在 [`BADGE_ORDER`] 中的组件名会被忽略；输出顺序不依赖输入 `components` 的顺序。
pub fn badges(components: &[String]) -> Vec<String> {
    BADGE_ORDER
        .iter()
        .filter(|badge| components.iter().any(|component| component == *badge))
        .map(|badge| (*badge).to_owned())
        .collect()
}

/// 生成完整层级的 Outliner 行。
///
/// 根节点按输入顺序选取：`parent` 为 `None`，或父 ID 不存在于 `nodes` 中。
/// 随后对展开节点做深度优先遍历，同一层保持输入顺序。
/// `expanded` 中不存在的节点只输出自身，不展开其子级（Unity 折叠语义）。
pub fn outliner_rows(nodes: &[EntityNode], expanded: &[u64]) -> Vec<OutlinerRow> {
    let ids: HashSet<u64> = nodes.iter().map(|node| node.id).collect();
    let expanded: HashSet<u64> = expanded.iter().copied().collect();

    // parent -> 直接子节点在 nodes 中的下标；子级保持输入顺序。
    let mut children: HashMap<u64, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();

    for (index, node) in nodes.iter().enumerate() {
        match node.parent {
            Some(parent_id) if ids.contains(&parent_id) => {
                children.entry(parent_id).or_default().push(index);
            }
            _ => roots.push(index),
        }
    }

    let mut rows = Vec::with_capacity(nodes.len());
    // 栈中保存 (节点下标, 深度)。逆序压入以保证弹出时仍是输入顺序。
    let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|index| (*index, 0)).collect();

    while let Some((index, depth)) = stack.pop() {
        let node = &nodes[index];
        let child_indices = children.get(&node.id).map(Vec::as_slice).unwrap_or(&[]);
        let is_expanded = expanded.contains(&node.id);

        rows.push(OutlinerRow {
            id: node.id,
            depth,
            name: node.name.clone(),
            kind: node.kind.clone(),
            badges: badges(&node.components),
            visible: node.visible,
            locked: node.locked,
            has_children: !child_indices.is_empty(),
            expanded: is_expanded,
        });

        if is_expanded {
            for child_index in child_indices.iter().rev() {
                stack.push((*child_index, depth + 1));
            }
        }
    }

    rows
}

/// 场景引用资源的大类。枚举顺序即 Assets 面板中的分组与排序顺序。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetKind {
    /// 网格。
    Mesh,
    /// 材质。
    Material,
    /// 贴图。
    Texture,
    /// 脚本。
    Script,
    /// 预制体。
    Prefab,
}

impl AssetKind {
    /// 英文类型名，用于稳定的数据标识。
    pub fn as_str(self) -> &'static str {
        match self {
            AssetKind::Mesh => "Mesh",
            AssetKind::Material => "Material",
            AssetKind::Texture => "Texture",
            AssetKind::Script => "Script",
            AssetKind::Prefab => "Prefab",
        }
    }

    /// Assets 分组标题的中文名。
    pub fn group_title(self) -> &'static str {
        match self {
            AssetKind::Mesh => "网格",
            AssetKind::Material => "材质",
            AssetKind::Texture => "贴图",
            AssetKind::Script => "脚本",
            AssetKind::Prefab => "预制体",
        }
    }
}

/// 一次资源引用；集成方从场景资源表逐行填入。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetRef {
    /// 资源大类。
    pub kind: AssetKind,
    /// 资源显示名。
    pub name: String,
    /// 资源路径；聚合时以路径为唯一键。
    pub path: String,
    /// 本次引用对应资源的字节数。
    pub bytes: u64,
}

/// 按路径聚合后的资源条目。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetEntry {
    /// 资源大类。
    pub kind: AssetKind,
    /// 资源显示名。
    pub name: String,
    /// 资源路径。
    pub path: String,
    /// 引用次数：同一 `path` 在输入中出现的次数。
    pub used_by: usize,
    /// 单份资源大小；同一 `path` 取第一次出现的值，`0` 表示未知。
    pub bytes: u64,
}

/// 按 `path` 去重聚合并排序资源引用。
///
/// 同名但路径不同的资源不会合并。排序规则为：
/// `kind` 升序 → `used_by` 降序 → `name` 升序。
pub fn asset_table(refs: &[AssetRef]) -> Vec<AssetEntry> {
    let mut path_index: HashMap<String, usize> = HashMap::new();
    let mut entries: Vec<AssetEntry> = Vec::new();

    for asset_ref in refs {
        if let Some(&index) = path_index.get(&asset_ref.path) {
            entries[index].used_by += 1;
            // 字节数和名称均保留第一次出现时的值。
        } else {
            path_index.insert(asset_ref.path.clone(), entries.len());
            entries.push(AssetEntry {
                kind: asset_ref.kind,
                name: asset_ref.name.clone(),
                path: asset_ref.path.clone(),
                used_by: 1,
                bytes: asset_ref.bytes,
            });
        }
    }

    entries.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| b.used_by.cmp(&a.used_by))
            .then_with(|| a.name.cmp(&b.name))
    });

    entries
}

/// 返回实际出现过的资源分组及其条目数，按 [`AssetKind`] 升序排列。
pub fn asset_groups(entries: &[AssetEntry]) -> Vec<(AssetKind, usize)> {
    const KINDS: [AssetKind; 5] = [
        AssetKind::Mesh,
        AssetKind::Material,
        AssetKind::Texture,
        AssetKind::Script,
        AssetKind::Prefab,
    ];

    let mut counts = [0usize; 5];
    for entry in entries {
        counts[entry.kind as usize] += 1;
    }

    KINDS
        .iter()
        .copied()
        .enumerate()
        .filter_map(|(index, kind)| {
            let count = counts[index];
            (count > 0).then_some((kind, count))
        })
        .collect()
}

/// 统计去重后的资源条目总数与单份字节数总和。
pub fn asset_totals(entries: &[AssetEntry]) -> (usize, u64) {
    (
        entries.len(),
        entries.iter().map(|entry| entry.bytes).sum(),
    )
}

/// 将字节数格式化为人类可读字符串。
///
/// 小于 1 KiB 显示为整数 B；小于 1 MiB 显示一位小数 KB；其余显示一位小数 MB。
pub fn format_bytes(n: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;

    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / KIB)
    } else {
        format!("{:.1} MB", n as f64 / MIB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(
        id: u64,
        parent: Option<u64>,
        name: &str,
        kind: &str,
        components: &[&str],
    ) -> EntityNode {
        EntityNode {
            id,
            parent,
            name: name.to_owned(),
            kind: kind.to_owned(),
            components: components.iter().map(|value| (*value).to_owned()).collect(),
            visible: true,
            locked: false,
            active: true,
        }
    }

    fn asset_ref(kind: AssetKind, name: &str, path: &str, bytes: u64) -> AssetRef {
        AssetRef {
            kind,
            name: name.to_owned(),
            path: path.to_owned(),
            bytes,
        }
    }

    #[test]
    fn outliner_orders_roots_and_depths_depth_first() {
        let nodes = vec![
            node(0, None, "RootA", "Group", &[]),
            node(1, Some(0), "A1", "Mesh", &["Mesh"]),
            node(2, None, "RootB", "Group", &[]),
            node(3, Some(2), "B1", "Camera", &["Camera"]),
            node(4, Some(1), "A1Child", "Light", &["Light"]),
        ];

        let rows = outliner_rows(&nodes, &[0, 1, 2]);

        assert_eq!(
            rows.iter().map(|row| (row.id, row.depth)).collect::<Vec<_>>(),
            vec![(0, 0), (1, 1), (4, 2), (2, 0), (3, 1)]
        );
        assert_eq!(rows[0].name, "RootA");
        assert_eq!(rows[2].kind, "Light");
        assert!(rows[0].has_children);
        assert!(rows[1].has_children);
        assert!(!rows[4].has_children);
    }

    #[test]
    fn outliner_collapses_unexpanded_children() {
        let nodes = vec![
            node(0, None, "Root", "Group", &[]),
            node(1, Some(0), "Child", "Mesh", &["Mesh"]),
            node(2, Some(1), "Grandchild", "Light", &["Light"]),
        ];

        let rows = outliner_rows(&nodes, &[0]);

        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].depth, 1);
        assert!(rows[0].expanded);
        assert!(!rows[1].expanded);
        assert!(rows[1].has_children);
    }

    #[test]
    fn outliner_orphan_parent_is_treated_as_root() {
        let nodes = vec![
            node(1, Some(999), "Orphan", "Group", &[]),
            node(2, Some(1), "OrphanChild", "Mesh", &["Mesh"]),
            node(3, None, "Root", "Group", &[]),
        ];

        let rows = outliner_rows(&nodes, &[1]);

        assert_eq!(
            rows.iter().map(|row| (row.id, row.depth)).collect::<Vec<_>>(),
            vec![(1, 0), (2, 1), (3, 0)]
        );
    }

    #[test]
    fn badges_follow_fixed_order_and_filter_unknown() {
        let components = vec![
            "Particle".to_owned(),
            "Mesh".to_owned(),
            "Unknown".to_owned(),
            "Light".to_owned(),
            "Collider".to_owned(),
            "Camera".to_owned(),
        ];

        assert_eq!(
            badges(&components),
            vec![
                "Mesh".to_owned(),
                "Camera".to_owned(),
                "Light".to_owned(),
                "Collider".to_owned(),
                "Particle".to_owned(),
            ]
        );
    }

    #[test]
    fn asset_table_aggregates_by_path_and_keeps_first_metadata() {
        let refs = vec![
            asset_ref(AssetKind::Mesh, "First", "a.mesh", 100),
            asset_ref(AssetKind::Mesh, "Second", "a.mesh", 200),
            asset_ref(AssetKind::Material, "Mat", "m.mat", 50),
            asset_ref(AssetKind::Script, "Script", "s.lua", 10),
        ];

        let entries = asset_table(&refs);

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0], AssetEntry {
            kind: AssetKind::Mesh,
            name: "First".to_owned(),
            path: "a.mesh".to_owned(),
            used_by: 2,
            bytes: 100,
        });
        assert_eq!(entries[1].kind, AssetKind::Material);
        assert_eq!(entries[1].used_by, 1);
        assert_eq!(entries[2].kind, AssetKind::Script);
        assert_eq!(entries[2].bytes, 10);
    }

    #[test]
    fn asset_table_does_not_merge_same_name_different_paths() {
        let refs = vec![
            asset_ref(AssetKind::Mesh, "Same", "p1.mesh", 10),
            asset_ref(AssetKind::Mesh, "Same", "p2.mesh", 20),
        ];

        let entries = asset_table(&refs);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, "p1.mesh");
        assert_eq!(entries[1].path, "p2.mesh");
        assert_eq!(entries[0].used_by, 1);
        assert_eq!(entries[1].used_by, 1);
    }

    #[test]
    fn asset_table_sorts_kind_usage_desc_then_name_asc() {
        let refs = vec![
            asset_ref(AssetKind::Mesh, "LowUsage", "low.mesh", 1),
            asset_ref(AssetKind::Mesh, "HighUsage", "high.mesh", 1),
            asset_ref(AssetKind::Mesh, "HighUsage", "high.mesh", 1),
            asset_ref(AssetKind::Material, "Mat", "m.mat", 1),
            asset_ref(AssetKind::Script, "Script", "s.lua", 1),
        ];

        let entries = asset_table(&refs);
        let names: Vec<&str> = entries.iter().map(|entry| entry.name.as_str()).collect();

        assert_eq!(names, vec!["HighUsage", "LowUsage", "Mat", "Script"]);
        assert_eq!(entries[0].used_by, 2);
        assert_eq!(entries[1].used_by, 1);
    }

    #[test]
    fn asset_groups_returns_only_present_kinds_in_enum_order() {
        let entries = vec![
            AssetEntry {
                kind: AssetKind::Script,
                name: "s".to_owned(),
                path: "s.lua".to_owned(),
                used_by: 1,
                bytes: 1,
            },
            AssetEntry {
                kind: AssetKind::Mesh,
                name: "a".to_owned(),
                path: "a.mesh".to_owned(),
                used_by: 1,
                bytes: 1,
            },
            AssetEntry {
                kind: AssetKind::Mesh,
                name: "b".to_owned(),
                path: "b.mesh".to_owned(),
                used_by: 1,
                bytes: 1,
            },
            AssetEntry {
                kind: AssetKind::Material,
                name: "m".to_owned(),
                path: "m.mat".to_owned(),
                used_by: 1,
                bytes: 1,
            },
        ];

        assert_eq!(
            asset_groups(&entries),
            vec![
                (AssetKind::Mesh, 2),
                (AssetKind::Material, 1),
                (AssetKind::Script, 1),
            ]
        );
    }

    #[test]
    fn asset_totals_sums_unique_entries_and_bytes() {
        let entries = vec![
            AssetEntry {
                kind: AssetKind::Mesh,
                name: "a".to_owned(),
                path: "a.mesh".to_owned(),
                used_by: 3,
                bytes: 100,
            },
            AssetEntry {
                kind: AssetKind::Texture,
                name: "b".to_owned(),
                path: "b.png".to_owned(),
                used_by: 1,
                bytes: 200,
            },
        ];

        assert_eq!(asset_totals(&entries), (2, 300));
    }

    #[test]
    fn format_bytes_uses_b_kb_and_mb() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(12_697), "12.4 KB");
        assert_eq!(format_bytes(1_258_291), "1.2 MB");
    }

    #[test]
    fn asset_kind_strings_and_chinese_titles() {
        assert_eq!(AssetKind::Mesh.as_str(), "Mesh");
        assert_eq!(AssetKind::Material.as_str(), "Material");
        assert_eq!(AssetKind::Texture.as_str(), "Texture");
        assert_eq!(AssetKind::Script.as_str(), "Script");
        assert_eq!(AssetKind::Prefab.as_str(), "Prefab");

        assert_eq!(AssetKind::Mesh.group_title(), "网格");
        assert_eq!(AssetKind::Material.group_title(), "材质");
        assert_eq!(AssetKind::Texture.group_title(), "贴图");
        assert_eq!(AssetKind::Script.group_title(), "脚本");
        assert_eq!(AssetKind::Prefab.group_title(), "预制体");
    }

    #[test]
    fn empty_world_and_asset_table_return_empty() {
        assert!(outliner_rows(&[], &[]).is_empty());
        assert!(badges(&[]).is_empty());
        assert!(asset_table(&[]).is_empty());
        assert!(asset_groups(&[]).is_empty());
        assert_eq!(asset_totals(&[]), (0, 0));
    }
}
