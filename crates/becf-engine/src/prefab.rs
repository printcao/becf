//! Prefab（实体 + 组件树模板）。
//!
//! 一份 `.prefab` = 一个子树：节点身份/层级 + 每个节点的全部组件（schema 序值）。
//! 组件数据直接复用 [`ComponentData`]，所以 `.prefab` 与 `.scene` 的字段规则、
//! 注册表默认值、`set_field` 校验完全同源；新增组件类型时本文件**不用改**。
//!
//! 文本格式（行式，`#` 注释）：
//!
//! ```text
//! prefab 路灯组
//! node 0 "根" kind Group parent -
//! node 1 "路灯" kind Group parent 0
//! component 0 Transform pos 3,4,-2 yaw 0.5 scale 1,1,1
//! component 1 Light kind spot intensity 2.5 range 18
//! ```
//!
//! - `node <local_id> "<显示名>" kind <EntityKind> parent <local_id|->`
//! - `component <local_id> <Kind> <field> <value> ...`，只写非默认值。
//! - 角度用弧度、向量用 `x,y,z`（与 `.scene` 内部单位一致）。
//!
//! 实例化时 local_id 只在模板内有效，落进世界后转成唯一 `scene_id`
//! （`<模板名>_<n>`，冲突自动加序号）。

use std::collections::BTreeMap;

use crate::component::{self, ComponentData, ComponentKind};
use crate::entity::{EntityId, EntityKind, EntityWorld};

/// 模板里的一个节点。
#[derive(Clone, Debug, PartialEq)]
pub struct PrefabNode {
    /// 模板内局部 id（只在模板内有效，实例化后换成世界 scene_id）。
    pub local_id: String,
    pub name: String,
    pub kind: EntityKind,
    /// 父节点局部 id；根为 None。
    pub parent: Option<String>,
    /// 全部组件（含 Transform），schema 序值快照。
    pub components: Vec<ComponentData>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Prefab {
    pub name: String,
    /// 节点顺序：父在前、子在后（解析与实例化都依赖这个顺序）。
    pub nodes: Vec<PrefabNode>,
}

impl Prefab {
    /// 把 `world` 里 `root` 的子树存成模板。子节点按世界数组顺序展开（稳定）。
    ///
    /// 默认**不含**运行时对象（`Entity::runtime_only`）及其子树，见
    /// [`Prefab::from_world_opts`]。
    pub fn from_world(world: &EntityWorld, root: EntityId) -> Result<Self, String> {
        Self::from_world_opts(world, root, false)
    }

    /// 带选项：`include_runtime=true` 时连运行时对象一起存（编辑器"显式保存"）。
    pub fn from_world_opts(
        world: &EntityWorld,
        root: EntityId,
        include_runtime: bool,
    ) -> Result<Self, String> {
        let root_e = world.get(root).ok_or("根实体不存在")?;
        // 子树集合（含自身）。
        let mut subtree: Vec<EntityId> = vec![root];
        let mut i = 0;
        while i < subtree.len() {
            let cur = subtree[i];
            for e in &world.entities {
                if e.parent == Some(cur) && (include_runtime || !e.runtime_only) {
                    subtree.push(e.id);
                }
            }
            i += 1;
        }
        // 世界数组顺序更稳定（插入顺序），但要保证父在子前。
        let mut ordered: Vec<EntityId> = Vec::new();
        for e in &world.entities {
            if subtree.contains(&e.id) {
                ordered.push(e.id);
            }
        }
        // 拓扑兜底：把父尚未入列的子往后挪。
        let mut changed = true;
        while changed {
            changed = false;
            for idx in 0..ordered.len() {
                let id = ordered[idx];
                let parent = world.get(id).and_then(|e| e.parent);
                if let Some(p) = parent {
                    if subtree.contains(&p) && !ordered[..idx].contains(&p) {
                        ordered.remove(idx);
                        ordered.insert(0, id);
                        changed = true;
                        break;
                    }
                }
            }
        }
        let local_of = |id: EntityId| -> Option<String> {
            ordered
                .iter()
                .position(|x| *x == id)
                .map(|i| i.to_string())
        };

        let mut nodes = Vec::with_capacity(ordered.len());
        for &id in &ordered {
            let e = world.get(id).ok_or("子树实体消失")?;
            let parent = match e.parent {
                Some(p) if subtree.contains(&p) => Some(local_of(p).ok_or("父节点不在子树内?")?),
                _ => None,
            };
            let mut comps: Vec<ComponentData> = Vec::new();
            for cd in component::list(e) {
                comps.push(cd);
            }
            nodes.push(PrefabNode {
                local_id: local_of(id).unwrap(),
                name: e.name.clone(),
                kind: e.kind,
                parent,
                components: comps,
            });
        }
        let name = if root_e.name.trim().is_empty() {
            "prefab".to_string()
        } else {
            root_e.name.clone()
        };
        Ok(Self { name, nodes })
    }

    /// 在 `world` 里实例化整棵模板，返回根 `EntityId`。
    ///
    /// 要求 `nodes` 父先于子；父 id 必须在本模板内。
    pub fn instantiate(
        &self,
        world: &mut EntityWorld,
        parent: Option<EntityId>,
    ) -> Result<EntityId, String> {
        if self.nodes.is_empty() {
            return Err("模板没有节点".into());
        }
        if let Some(p) = parent {
            if world.get(p).is_none() {
                return Err(format!("父实体 #{} 不存在", p.as_u64()));
            }
        }
        let base = slug(&self.name);
        let mut created: BTreeMap<String, EntityId> = BTreeMap::new();
        let mut root_id = None;

        for node in &self.nodes {
            let parent_id = match &node.parent {
                None => parent,
                Some(pl) => Some(
                    *created
                        .get(pl)
                        .ok_or_else(|| format!("节点 {} 的父 {} 尚未实例化", node.local_id, pl))?,
                ),
            };
            let scene_id = unique_scene_id(world, &base);
            let id = world.insert(&scene_id, &node.name, node.kind);
            {
                let e = world.get_mut(id).ok_or("插入失败")?;
                // 同 kind 的第几个快照：0 = 复用已存在实例（Mesh/Collider），1+ = 追加实例。
                let mut seq: std::collections::BTreeMap<&'static str, usize> =
                    std::collections::BTreeMap::new();
                for cd in &node.components {
                    // Transform 写既有实例；其余按出现顺序逐条还原（多实例保序）。
                    let nth = *seq.get(cd.kind.as_str()).unwrap_or(&0);
                    cd.apply_to_seq(e, nth)
                        .map_err(|err| format!("节点 {} 组件还原失败: {err}", node.local_id))?;
                    seq.insert(cd.kind.as_str(), nth + 1);
                }
            }
            world.set_parent(id, parent_id);
            created.insert(node.local_id.clone(), id);
            if root_id.is_none() {
                root_id = Some(id);
            }
        }
        root_id.ok_or_else(|| "模板实例化失败".to_string())
    }

    // ── 文本 ────────────────────────────────────────────────────────────────

    pub fn from_text(text: &str) -> Result<Self, String> {
        let mut name = String::new();
        let mut order: Vec<String> = Vec::new();
        let mut nodes: BTreeMap<String, PrefabNode> = BTreeMap::new();
        let mut comps: BTreeMap<String, Vec<ComponentData>> = BTreeMap::new();

        for (line_no, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let toks = tokenize(line);
            let ln = line_no + 1;
            match toks.first().map(|s| s.as_str()) {
                Some("prefab") => {
                    name = toks.get(1).cloned().unwrap_or_else(|| "prefab".into());
                }
                Some("node") => {
                    let local = toks.get(1).cloned().ok_or_else(|| format!("{ln}: node 缺 local_id"))?;
                    let display = toks.get(2).cloned().unwrap_or_else(|| local.clone());
                    let mut kind = EntityKind::Group;
                    let mut parent = None;
                    let mut i = 3;
                    while i + 1 < toks.len() {
                        match toks[i].as_str() {
                            "kind" => {
                                kind = EntityKind::parse(&toks[i + 1])
                                    .ok_or_else(|| format!("{ln}: 未知 EntityKind {}", toks[i + 1]))?;
                            }
                            "parent" => {
                                let v = &toks[i + 1];
                                if v != "-" && !v.eq_ignore_ascii_case("none") {
                                    parent = Some(v.clone());
                                }
                            }
                            other => return Err(format!("{ln}: node 未知字段 {other}")),
                        }
                        i += 2;
                    }
                    if nodes.contains_key(&local) {
                        return Err(format!("{ln}: node {local} 重复"));
                    }
                    order.push(local.clone());
                    nodes.insert(
                        local.clone(),
                        PrefabNode {
                            local_id: local,
                            name: display,
                            kind,
                            parent,
                            components: Vec::new(),
                        },
                    );
                }
                Some("component") => {
                    let local = toks.get(1).cloned().ok_or_else(|| format!("{ln}: component 缺 local_id"))?;
                    let kind = toks
                        .get(2)
                        .and_then(|s| ComponentKind::parse(s))
                        .ok_or_else(|| format!("{ln}: 未知组件种类 {:?}", toks.get(2)))?;
                    let sch = component::schema(kind);
                    let slot = comps.entry(local).or_default();
                    // 多实例（Script/Collider/Camera/Light/Cloud…）：**一行一个实例**，
                    // 按出现顺序追加。Transform 是固有组件，多行只覆盖同一实例（不会出现第二个）。
                    let idx = match kind {
                        ComponentKind::Transform => match slot.iter().position(|c| c.kind == kind) {
                            Some(i) => i,
                            None => {
                                let values = sch.fields.iter().map(|f| f.default_value()).collect();
                                slot.push(ComponentData { kind, values });
                                slot.len() - 1
                            }
                        },
                        _ => {
                            let values = sch.fields.iter().map(|f| f.default_value()).collect();
                            slot.push(ComponentData { kind, values });
                            slot.len() - 1
                        }
                    };
                    let mut i = 3;
                    while i < toks.len() {
                        let (key, inline) = match toks[i].split_once('=') {
                            Some((k, v)) => (k.to_string(), Some(v.to_string())),
                            None => (toks[i].clone(), None),
                        };
                        let Some(fi) = sch.field_index(&key) else {
                            i += 1;
                            continue;
                        };
                        let (val_text, adv) = match inline {
                            Some(v) => (v, 1),
                            None => (
                                toks.get(i + 1).cloned().ok_or_else(|| format!("{ln}: 字段 {key} 缺值"))?,
                                2,
                            ),
                        };
                        let def = &sch.fields[fi];
                        if let Some(v) = component::parse_field_value(def.ty, &val_text) {
                            if let Ok(v) = def.sanitize(v) {
                                slot[idx].values[fi] = v;
                            }
                        }
                        i += adv;
                    }
                }
                Some(other) => return Err(format!("{ln}: 未知指令 {other}")),
                None => {}
            }
        }

        let mut out = Vec::with_capacity(order.len());
        for local in order {
            let mut node = nodes.remove(&local).ok_or("节点丢失")?;
            if let Some(mut list) = comps.remove(&local) {
                // 按注册表顺序归一化（写盘顺序稳定）。
                list.sort_by_key(|c| {
                    ComponentKind::all()
                        .iter()
                        .position(|k| *k == c.kind)
                        .unwrap_or(usize::MAX)
                });
                node.components = list;
            }
            out.push(node);
        }
        if out.is_empty() {
            return Err("模板没有节点".into());
        }
        if name.is_empty() {
            name = "prefab".into();
        }
        let p = Self { name, nodes: out };
        p.validate()?;
        Ok(p)
    }

    /// 结构自检：父先于子、父引用存在。
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = Vec::new();
        for n in &self.nodes {
            if let Some(p) = &n.parent {
                if !seen.contains(p) {
                    return Err(format!(
                        "节点 {} 的父 {} 不存在或出现在其后（要求父先于子）",
                        n.local_id, p
                    ));
                }
            }
            seen.push(n.local_id.clone());
        }
        Ok(())
    }

    pub fn to_text(&self) -> String {
        let mut out = String::new();
        out.push_str("# becf prefab v1\n");
        out.push_str(&format!("prefab {}\n", component::quote_if_needed(&self.name)));
        for n in &self.nodes {
            out.push_str(&format!(
                "node {} {} kind {} parent {}\n",
                n.local_id,
                component::quote_if_needed(&n.name),
                n.kind.as_str(),
                n.parent.clone().unwrap_or_else(|| "-".into())
            ));
            for cd in &n.components {
                let sch = component::schema(cd.kind);
                let mut line = format!("component {} {}", n.local_id, cd.kind.as_str());
                for (def, v) in sch.fields.iter().zip(cd.values.iter()) {
                    if *v == def.default_value() {
                        continue;
                    }
                    line.push(' ');
                    line.push_str(def.name);
                    line.push(' ');
                    line.push_str(&component::field_value_text(def.ty, v));
                }
                out.push_str(&line);
                out.push('\n');
            }
        }
        out
    }

    /// 组件字段的逐项摘要（跨进程比对用）。
    pub fn digest(&self) -> String {
        let mut out = String::new();
        for n in &self.nodes {
            out.push_str(&format!(
                "node {} name={} kind={} parent={}\n",
                n.local_id,
                n.name,
                n.kind.as_str(),
                n.parent.clone().unwrap_or_else(|| "-".into())
            ));
            for cd in &n.components {
                let sch = component::schema(cd.kind);
                for (def, v) in sch.fields.iter().zip(cd.values.iter()) {
                    out.push_str(&format!(
                        "  {} {} = {}\n",
                        cd.kind.as_str(),
                        def.name,
                        component::field_value_text(def.ty, v)
                    ));
                }
            }
        }
        out
    }
}

fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else if ch.is_whitespace() || ch == '-' {
            out.push('_');
        }
    }
    if out.is_empty() {
        "prefab".to_string()
    } else {
        out
    }
}

fn unique_scene_id(world: &EntityWorld, base: &str) -> String {
    if !world.entities.iter().any(|e| e.scene_id == base) {
        return base.to_string();
    }
    let mut n = 2;
    loop {
        let cand = format!("{base}_{n}");
        if !world.entities.iter().any(|e| e.scene_id == cand) {
            return cand;
        }
        n += 1;
    }
}

/// 引号感知的分词（与 `.scene` 的 tokenize 同规则：双引号内保留空白）。
fn tokenize(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for ch in line.chars() {
        match ch {
            '"' => {
                in_quotes_toggle(&mut in_quote, &mut cur, &mut out);
            }
            c if c.is_whitespace() && !in_quote => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn in_quotes_toggle(in_quote: &mut bool, cur: &mut String, out: &mut Vec<String>) {
    if *in_quote {
        out.push(std::mem::take(cur));
        *in_quote = false;
    } else {
        *in_quote = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::component::{ComponentKind, FieldValue};
    use crate::entity::{EntityKind, EntityWorld};

    fn scene_with_tree() -> (EntityWorld, EntityId, EntityId) {
        let mut w = EntityWorld::new("t");
        let root = w.insert("root", "根", EntityKind::Group);
        let lamp = w.insert("lamp", "路灯", EntityKind::Group);
        w.set_parent(lamp, Some(root));
        {
            let r = w.get_mut(root).unwrap();
            r.transform.pos = [3.0, 4.0, -2.0];
            r.transform.yaw = 0.5;
            let l = w.get_mut(lamp).unwrap();
            l.transform.pos = [0.0, 1.0, 0.0];
            component::add_default(l, ComponentKind::Light).unwrap();
            component::set_field(l, ComponentKind::Light, 0, "kind", FieldValue::Choice(2)).unwrap();
            component::set_field(
                l,
                ComponentKind::Light,
                0,
                "intensity",
                FieldValue::F32(2.5),
            )
            .unwrap();
        }
        (w, root, lamp)
    }

    #[test]
    fn prefab_text_roundtrip_is_field_identical_and_byte_stable() {
        let (w, root, _) = scene_with_tree();
        let prefab = Prefab::from_world(&w, root).unwrap();
        assert_eq!(prefab.nodes.len(), 2);
        assert_eq!(prefab.nodes[1].parent.as_deref(), Some("0"));

        let text = prefab.to_text();
        assert!(text.starts_with("# becf prefab v1\nprefab "));
        assert!(text.contains("node 0 根 kind Group parent -"));
        assert!(text.contains("node 1 路灯 kind Group parent 0"));
        assert!(text.contains("component 0 Transform pos 3,4,-2 yaw 0.5"));

        let back = Prefab::from_text(&text).unwrap();
        assert_eq!(back, prefab, "文本往返不一致:\n{text}");
        assert_eq!(back.to_text(), text, "二次写文本不稳定");
        assert_eq!(back.digest(), prefab.digest());
    }

    #[test]
    fn instantiate_rebuilds_tree_with_unique_scene_ids() {
        let mut w = EntityWorld::new("t");
        let prefab = Prefab {
            name: "路灯组".into(),
            nodes: {
                let (src, root, _) = scene_with_tree();
                Prefab::from_world(&src, root).unwrap().nodes
            },
        };
        let a = prefab.instantiate(&mut w, None).unwrap();
        let b = prefab.instantiate(&mut w, None).unwrap();
        assert_ne!(
            w.get(a).unwrap().scene_id,
            w.get(b).unwrap().scene_id,
            "两次实例化 scene_id 必须不同"
        );
        assert_eq!(w.entities.len(), 4);
        let children_a: Vec<_> = w.entities.iter().filter(|e| e.parent == Some(a)).collect();
        assert_eq!(children_a.len(), 1);
        assert_eq!(children_a[0].lights.len(), 1);
        assert_eq!(children_a[0].lights[0].intensity, 2.5);
        assert_eq!(
            children_a[0].lights[0].kind,
            crate::entity::LightKind::Spot
        );
        // 实例化后组件摘要与模板一致（忽略 local/scene id 差异）。
        let again = Prefab::from_world(&w, b).unwrap();
        assert_eq!(again.digest(), prefab.digest());
    }

    #[test]
    fn instantiate_into_parent_and_reject_bad_templates() {
        let mut w = EntityWorld::new("t");
        let host = w.insert("host", "主对象", EntityKind::Group);
        let (src, root, _) = scene_with_tree();
        let prefab = Prefab::from_world(&src, root).unwrap();
        let inst = prefab.instantiate(&mut w, Some(host)).unwrap();
        assert_eq!(w.get(inst).unwrap().parent, Some(host));

        let bad = Prefab {
            name: "坏模板".into(),
            nodes: vec![PrefabNode {
                local_id: "0".into(),
                name: "子".into(),
                kind: EntityKind::Group,
                parent: Some("9".into()),
                components: vec![],
            }],
        };
        assert!(bad.instantiate(&mut w, None).is_err());
        assert!(Prefab::from_text("prefab x\nnode 1 a kind Group parent 9\n").is_err());
        assert!(Prefab::from_text("").is_err());
    }

    #[test]
    fn prefab_carries_every_registered_component_kind() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("all", "全组件", EntityKind::Group);
        {
            let e = w.get_mut(id).unwrap();
            for &k in ComponentKind::all() {
                if k != ComponentKind::Transform {
                    component::add_default(e, k).unwrap();
                }
            }
            component::set_field(e, ComponentKind::Ui, 0, "text", FieldValue::Text("开始 游戏".into()))
                .unwrap();
        }
        let p = Prefab::from_world(&w, id).unwrap();
        let text = p.to_text();
        let back = Prefab::from_text(&text).unwrap();
        assert_eq!(back, p);
        assert_eq!(back.nodes[0].components.len(), ComponentKind::all().len());
        // 含空格文本重新加引号后仍能读回。
        assert!(text.contains("\"开始 游戏\""));
    }

    #[test]
    fn camera_pitch_is_written_only_when_nonzero_and_roundtrips() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("cam", "相机", EntityKind::Camera);
        {
            let e = w.get_mut(id).unwrap();
            component::add_default(e, ComponentKind::Camera).unwrap();
        }
        // 默认 0° 不写 token：老场景逐字节不变（M-B 兼容性护栏）。
        let flat = Prefab::from_world(&w, id).unwrap().to_text();
        assert!(
            !flat.contains("pitch"),
            "默认 0° 不应写出 pitch token：\n{flat}"
        );

        {
            let e = w.get_mut(id).unwrap();
            component::set_field(e, ComponentKind::Camera, 0, "pitch", FieldValue::F32(30.0))
                .unwrap();
        }
        let p = Prefab::from_world(&w, id).unwrap();
        let text = p.to_text();
        assert!(text.contains("pitch 30"), "非零 pitch 必须落盘：\n{text}");
        assert_eq!(Prefab::from_text(&text).unwrap(), p, "pitch 读写不闭环");

        // 超限写入钳到 ±89°（schema 之外的值也不能落库）。
        {
            let e = w.get_mut(id).unwrap();
            component::set_field(e, ComponentKind::Camera, 0, "pitch", FieldValue::F32(120.0))
                .unwrap();
            match component::get_field(e, ComponentKind::Camera, 0, "pitch").unwrap() {
                FieldValue::F32(v) => assert!((v - 89.0).abs() < 1e-4, "钳制失败：{v}"),
                other => panic!("pitch 应为 F32，得到 {other:?}"),
            }
        }
    }

    #[test]
    fn animator_and_animation_fields_roundtrip() {
        let mut w = EntityWorld::new("t");
        let id = w.insert("char", "角色", EntityKind::Group);
        {
            let e = w.get_mut(id).unwrap();
            component::add_default(e, ComponentKind::Animator).unwrap();
            component::set_field(
                e,
                ComponentKind::Animator,
                0,
                "controller",
                FieldValue::Text("anim/elaina.controller".into()),
            )
            .unwrap();
            component::set_field(e, ComponentKind::Animator, 0, "avatar", FieldValue::Text("elaina".into()))
                .unwrap();
            component::set_field(e, ComponentKind::Animator, 0, "speed", FieldValue::F32(0.5))
                .unwrap();
            component::set_field(e, ComponentKind::Animator, 0, "apply_root_motion", FieldValue::Bool(true))
                .unwrap();
            component::set_field(e, ComponentKind::Animator, 0, "update_mode", FieldValue::Choice(1))
                .unwrap();
            component::set_field(e, ComponentKind::Animator, 0, "culling_mode", FieldValue::Choice(2))
                .unwrap();
            component::set_field(e, ComponentKind::Animator, 0, "enabled", FieldValue::Bool(false))
                .unwrap();

            component::add_default(e, ComponentKind::Animation).unwrap();
            component::set_field(e, ComponentKind::Animation, 0, "clip", FieldValue::Text("Idle_Loop".into()))
                .unwrap();
            component::set_field(
                e,
                ComponentKind::Animation,
                0,
                "clips",
                FieldValue::Text("Idle_Loop,Walk_Loop".into()),
            )
            .unwrap();
            component::set_field(e, ComponentKind::Animation, 0, "play_on_awake", FieldValue::Bool(false))
                .unwrap();
            component::set_field(e, ComponentKind::Animation, 0, "wrap_mode", FieldValue::Choice(1))
                .unwrap();
            component::set_field(e, ComponentKind::Animation, 0, "speed", FieldValue::F32(1.25))
                .unwrap();
        }

        let p = Prefab::from_world(&w, id).unwrap();
        let text = p.to_text();
        assert!(text.contains("component 0 Animator"));
        assert!(text.contains("controller anim/elaina.controller"));
        // Choice 以选项名落盘（cull_completely / animate_physics），读回时名称与下标都接受。
        assert!(text.contains("update_mode animate_physics"));
        assert!(text.contains("culling_mode cull_completely"));
        assert!(text.contains("component 0 Animation"));
        assert!(text.contains("clip Idle_Loop"));
        // 逗号不是分词符，无需引号；读回仍是完整字符串。
        assert!(text.contains("clips Idle_Loop,Walk_Loop"));
        assert!(text.contains("wrap_mode loop"));

        // 文本 → 模板 → 实例化到新世界，逐字段核对。
        let parsed = Prefab::from_text(&text).unwrap();
        let mut w2 = EntityWorld::new("t2");
        let new_id = parsed.instantiate(&mut w2, None).unwrap();
        let e = w2.get(new_id).unwrap();
        assert_eq!(e.animators.len(), 1);
        let a = &e.animators[0];
        assert_eq!(a.controller, "anim/elaina.controller");
        assert_eq!(a.avatar, "elaina");
        assert!((a.speed - 0.5).abs() < 1e-6);
        assert!(a.apply_root_motion);
        assert_eq!(a.update_mode, 1);
        assert_eq!(a.culling_mode, 2);
        assert!(!a.enabled);

        assert_eq!(e.animations.len(), 1);
        let an = &e.animations[0];
        assert_eq!(an.clip, "Idle_Loop");
        assert_eq!(an.clips, "Idle_Loop,Walk_Loop");
        assert!(!an.play_on_awake);
        assert_eq!(an.wrap_mode, 1);
        assert!((an.speed - 1.25).abs() < 1e-6);
    }

    #[test]
    fn old_scene_without_animation_components_loads_with_defaults() {
        // 旧场景：只有 Transform/Mesh，没有 Animator/Animation 行。
        let old = "# becf prefab v1\nprefab \"old\"\nnode 0 旧角色 kind Group parent -\ncomponent 0 Transform pos 1,2,3\n";
        let p = Prefab::from_text(old).unwrap();
        let mut w = EntityWorld::new("old");
        let id = p.instantiate(&mut w, None).unwrap();
        let e = w.get(id).unwrap();
        assert!(e.animators.is_empty());
        assert!(e.animations.is_empty());
        assert_eq!(e.transform.pos, [1.0, 2.0, 3.0]);

        // 旧场景里若出现未知/拼写错误的动画字段，解析器跳过该字段但不致命。
        let with_bad = "# becf prefab v1\nprefab \"old2\"\nnode 0 旧角色 kind Group parent -\ncomponent 0 Animator controller x unknown_field 9 speed 2\n";
        let p2 = Prefab::from_text(with_bad).unwrap();
        let mut w2 = EntityWorld::new("old2");
        let id2 = p2.instantiate(&mut w2, None).unwrap();
        let e2 = w2.get(id2).unwrap();
        assert_eq!(e2.animators.len(), 1);
        assert_eq!(e2.animators[0].controller, "x");
        assert!((e2.animators[0].speed - 2.0).abs() < 1e-6);
    }
}
