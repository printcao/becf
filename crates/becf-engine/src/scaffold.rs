//! # 从无头模式创建项目（正式入口）
//!
//! `becf.exe --new-project <目录> [--name 名字] [--template 3d|2d|empty] [--scripts becf,lua,py,cs] [--force]`
//!
//! 落盘内容与编辑器项目中心一致（`project.json` / `build.json` / `scenes/` / `scripts/` /
//! `assets/` / `logs/run/`），并给一份能直接跑 `--pipeline` 的初始场景与四语言脚本模板。
//! **不写 `.bscene` 文本**：场景走 `scene_io::save_world_to_path`（与编辑器同一条序列化）。
//!
//! 本模块只碰文件与 `EntityWorld`，不读 GPU、不改编辑器交互。

use std::path::{Path, PathBuf};

use crate::entity::{CameraComp, EntityKind, EntityWorld};

/// 脚手架结果（CLI / 测试共用）。
#[derive(Clone, Debug, Default)]
pub struct ScaffoldReport {
    pub project: PathBuf,
    pub name: String,
    pub created: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
    pub main_scene: PathBuf,
}

/// 默认脚本集。
pub const DEFAULT_SCRIPTS: &[&str] = &["becf", "lua", "py", "cs"];

fn write_new(path: &Path, body: &str, force: bool, out: &mut ScaffoldReport) -> Result<(), String> {
    if path.exists() && !force {
        out.skipped.push(path.to_path_buf());
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("建目录失败 {}：{e}", dir.display()))?;
    }
    std::fs::write(path, body).map_err(|e| format!("写文件失败 {}：{e}", path.display()))?;
    out.created.push(path.to_path_buf());
    Ok(())
}

/// 3D 模板默认背景：中性深灰蓝（2D 与 3D 都必须「默认没有太阳」）。
pub const DEFAULT_2D_BG: u32 = 0x0028_2C33; // #282c33 Unity Scene 视图同款中性灰

/// 初始场景（3D）：Main Camera（主相机，朝 -Z）+ Directional Light，**天空不带太阳**。
///
/// 编辑器打开/无头抓帧都能直接出画面；不加“地面/立方体”，由用户自己建。
/// 天空走 [`crate::skybox::SkyboxSettings::studio`]：程序化渐变、`sun_size = 0`，
/// 因此默认视口里不会出现太阳圆盘/光晕（P0-SKY-2）。平行光是实体组件，
/// 在场景树与视口都有 `L`/灯光图标（P0-ICON），与天空里的「太阳」无关。
fn default_world(scene_name: &str) -> EntityWorld {
    let mut w = EntityWorld::new(scene_name);
    w.sky = crate::skybox::SkyboxSettings::studio();
    let cam = w.insert("main_camera", "Main Camera", EntityKind::Group);
    if let Some(e) = w.get_mut(cam) {
        e.transform.pos = [0.0, 2.0, -8.0];
        e.transform.yaw = std::f32::consts::PI;
        let mut c = CameraComp::default();
        c.main = true;
        c.fov_y = 55.0_f32.to_radians();
        c.eye = Some([0.0, 2.0, -8.0]);
        c.target = Some([0.0, 1.0, 0.0]);
        e.add_camera(c);
    }
    let sun = w.insert("sun", "Directional Light", EntityKind::Light);
    if let Some(e) = w.get_mut(sun) {
        // 位置取 Unity 新场景同款 (0,3,0)：默认编辑器机位能把它框进视口，
        // 灯光图标（视口太阳状 Gizmo + 场景树 L 徽标）开箱即见。
        // 方向光方向与位置无关，改位置不影响光照结果。
        e.transform.pos = [0.0, 3.0, 0.0];
        e.transform.yaw = 0.8;
        let _ = crate::component::add_default(e, crate::component::ComponentKind::Light);
    }
    w
}

/// 2D 模板的初始场景：正交主相机（朝 -Z）+ 一个空 `Sprite` 玩家。
///
/// 相机是**正交**的（`projection=1`），视口半高 5 世界单位；`pixels_per_unit=32`
/// 表示 32 像素 = 1 世界单位（32×48 的角色约占 1×1.5 单位）。玩家初始不带纹理
/// （新项目没有资产），给 `Sprite.texture` 指一张 PNG 即可出画面。
///
/// **背景**：`sky.mode = Solid` + 中性色 [`DEFAULT_2D_BG`]，不沿用 3D 天空盒，
/// 也**不创建 Sun/平行光实体**（2D 不需要方向光视觉；用户硬要求 2D 默认不出太阳）。
fn default_world_2d(scene_name: &str) -> EntityWorld {
    let mut w = EntityWorld::new(scene_name);
    w.sky = crate::skybox::SkyboxSettings::flat(DEFAULT_2D_BG);
    let cam = w.insert("main_camera", "Main Camera", EntityKind::Group);
    if let Some(e) = w.get_mut(cam) {
        e.transform.pos = [0.0, 0.0, -10.0];
        e.transform.yaw = std::f32::consts::PI;
        let mut c = CameraComp::default();
        c.main = true;
        c.projection = 1;
        c.ortho_size = 5.0;
        c.near = 0.1;
        c.far = 1000.0;
        c.eye = Some([0.0, 0.0, -10.0]);
        c.target = Some([0.0, 0.0, 0.0]);
        e.add_camera(c);
    }
    let player = w.insert("player", "Player", EntityKind::Sprite);
    if let Some(e) = w.get_mut(player) {
        e.transform.pos = [0.0, 0.0, 0.0];
        let _ = crate::component::add_default(e, crate::component::ComponentKind::Sprite);
        if let Some(s) = e.sprites.first_mut() {
            s.cell_w = 32;
            s.cell_h = 48;
            s.columns = 10;
            s.rows = 4;
            s.pivot = [0.5, 0.97];
            s.pixels_per_unit = 32.0;
            s.sorting_layer = "Default".to_string();
        }
        let _ = crate::component::add_default(e, crate::component::ComponentKind::SpriteAnimation);
        if let Some(a) = e.sprite_anims.first_mut() {
            a.clip = "idle".to_string();
            a.frames = "0,1".to_string();
            a.fps = 1.4;
            a.r#loop = true;
            a.autoplay = true;
        }
    }
    w
}

/// 模板判 2D（`2d` / `sprite` / `2D` 都算；`empty`/`3d` 走 3D 口径）。
pub fn is_2d_template(template: &str) -> bool {
    matches!(
        template.trim().to_ascii_lowercase().as_str(),
        "2d" | "sprite" | "2d-sprite"
    )
}

/// 模板 → 默认场景（脚手架与项目中心 Hub 共用，避免两处各写一套）。
///
/// * `2d`：正交主相机 + Sprite 玩家，**纯色中性背景、无太阳、无平行光实体**；
/// * 其余（`3d` / `empty`）：透视主相机 + 平行光，**天空无太阳**。
pub fn default_world_for(template: &str, scene_name: &str) -> EntityWorld {
    if is_2d_template(template) {
        default_world_2d(scene_name)
    } else {
        default_world(scene_name)
    }
}

/// 生成项目。`dir` 不存在则创建；已存在且非空时：没有 `force` 只补齐缺失文件，不覆盖。
pub fn new_project(
    dir: &Path,
    name: Option<&str>,
    template: &str,
    scripts: &[&str],
    force: bool,
) -> Result<ScaffoldReport, String> {
    let name = name
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            dir.file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "NewProject".to_string())
        });
    std::fs::create_dir_all(dir).map_err(|e| format!("建项目目录失败 {}：{e}", dir.display()))?;
    let mut abs = dir
        .canonicalize()
        .unwrap_or_else(|_| dir.to_path_buf());
    // 去掉 Windows 扩展长度前缀：写进 project.json 的路径要能被人和别的工具直接读。
    // 注意必须按**字符串**剥：`Path::strip_prefix(r"\\?\")` 对 verbatim 路径不生效
    // （其组件是 `Prefix(VerbatimDisk)` 而不是 `\\?\`），实测会留下 `\\?\E:\...`。
    // 另外 `--new-project .` 的 canonicalize 可能返回正斜杠形态 `//?/E:/...`。
    {
        let s = abs.display().to_string();
        let t = s
            .strip_prefix(r"\\?\")
            .or_else(|| s.strip_prefix("//?/"))
            .unwrap_or(&s);
        if t != s {
            abs = std::path::PathBuf::from(t);
        }
    }
    let mut out = ScaffoldReport {
        project: abs.clone(),
        name: name.clone(),
        ..Default::default()
    };
    for d in ["assets/models", "assets/audio", "scenes", "scripts", "logs/run", "pipelines"] {
        std::fs::create_dir_all(abs.join(d))
            .map_err(|e| format!("建目录失败 {}：{e}", rel(&abs, d).display()))?;
    }
    // 路径写反斜杠：project.json 是 Windows 工程描述，编辑器/打包都用它当绝对根。
    let project_json = format!(
        "{{\n  \"schema\": \"becf.project/v1\",\n  \"name\": {},\n  \"path\": {},\n  \"main_scene\": \"scenes/main.bscene\",\n  \"template\": {},\n  \"backend\": \"gl\",\n  \"engine_version\": \"0.1.0\",\n  \"created_at\": 0\n}}\n",
        json_str(&name),
        json_str(&abs.display().to_string()),
        json_str(template)
    );
    write_new(&abs.join("project.json"), &project_json, force, &mut out)?;
    let build_json = format!(
        "{{\n  \"schema\": \"becf.build/v1\",\n  \"name\": {},\n  \"game\": \"{}\",\n  \"backend\": \"gl\",\n  \"profile\": \"release\",\n  \"dlls\": [\"mainstream.dll\", \"Secondaryflow.dll\", \"modelflowpoint.dll\", \"renderflow.dll\", \"pyflow.dll\"],\n  \"assets\": [\"assets/models\", \"assets/audio\", \"scenes\", \"scripts\"],\n  \"out\": \"dist\"\n}}\n",
        json_str(&name),
        sanitize_id(&name)
    );
    write_new(&abs.join("build.json"), &build_json, force, &mut out)?;
    write_new(
        &abs.join("README.md"),
        &format!(
            "# {name}\n\n由 `becf.exe --new-project` 生成（becf.project/v1）。\n\n```powershell\n\
             # 改场景（无头）\n\
             E:\\becf\\target_headless\\debug\\becf.exe --edit-script .\\pipelines\\edit.json\n\
             # 全链：编辑 → 运行期脚本 → 打包 → 抓帧\n\
             E:\\becf\\target_headless\\debug\\becf.exe --pipeline .\\pipelines\\main.json\n\
             # 打包\n\
             E:\\becf\\target_headless\\debug\\becf.exe --build --project . --out dist\n```\n"
        ),
        force,
        &mut out,
    )?;

    // 场景：走引擎序列化，不手写文本。
    let scene_path = abs.join("scenes").join("main.bscene");
    let is_2d = is_2d_template(template);
    if !scene_path.exists() || force {
        let w = default_world_for(template, &name);
        crate::scene_io::save_world_to_path(&w, &scene_path)?;
        out.created.push(scene_path.clone());
    } else {
        out.skipped.push(scene_path.clone());
    }
    out.main_scene = scene_path;

    // 立方体模型：引擎没有内置 primitive（`create cube` 只挂空 Mesh，渲染缺资源），
    // 所以脚手架自带一个 1m 立方体 OBJ，pipeline 用 import_model/asset_instance 引它，
    // 保证新项目第一次跑就能出可见画面。
    write_new(&abs.join("assets/models/cube.obj"), CUBE_OBJ, force, &mut out)?;

    // 脚本模板：四语言各一份，语义一致（on_start：建 Rigidbody/BoxCollider → 设 useGravity →
    // 着地后 jump）。能力缺口按后端如实注释，不假装执行。
    for lang in scripts {
        let (file, body) = match *lang {
            "becf" => ("scripts/player.becf", BECF_TEMPLATE),
            "lua" => ("scripts/player.lua", LUA_TEMPLATE),
            "py" | "python" => ("scripts/player.py", PY_TEMPLATE),
            "cs" | "csharp" => ("scripts/player.cs", CS_TEMPLATE),
            other => return Err(format!("未知脚本语言：{other}（becf|lua|py|cs）")),
        };
        write_new(&abs.join(file), body, force, &mut out)?;
    }

    // 一条最小 pipeline：
    // * 3d：建相机 → 立方体地面/玩家 → 加刚体 → 跳 → 抓帧
    // * 2d：建正交相机 → Sprite 玩家（图集/PPU/轴心）→ 播待机 → 抓帧
    // 两种都可直接复制运行；2D 玩家先不带纹理（新项目没有资产），指一张 PNG 即出画面。
    let pipeline = if is_2d {
        format!(
            r#"{{
  "name": "main",
  "project": {},
  "scene": {{ "save": "scenes/main.bscene" }},
  "commands": [
    {{ "op": "set_component", "entity": "Main Camera", "kind": "Camera", "field": "projection", "value": 1 }},
    {{ "op": "set_component", "entity": "Main Camera", "kind": "Camera", "field": "ortho_size", "value": 5 }},
    {{ "op": "set_component", "entity": "Main Camera", "kind": "Camera", "field": "main", "value": true }},
    {{ "op": "create", "name": "Player", "kind": "sprite", "pos": [0, 0, 0] }},
    {{ "op": "sprite", "entity": "Player", "cell": [32, 48], "columns": 10, "rows": 4,
      "pivot": [0.5, 0.97], "pixels_per_unit": 32, "sorting_layer": "Default", "order": 10 }},
    {{ "op": "anim", "entity": "Player", "clip": "idle", "frames": [0, 1],
      "fps": 1.4, "loop": true, "playing": true }},
    {{ "op": "components", "entity": "Player" }}
  ],
  "run": {{
    "target": "editor",
    "capture": "logs/run/main.png",
    "after": 20,
    "res": "960x540",
    "scene": "scenes/main.bscene",
    "camera": "entity:Main Camera"
  }}
}}
"#,
            json_str(&abs.display().to_string().replace('\\', "/"))
        )
    } else {
        format!(
            r#"{{
  "name": "main",
  "project": {},
  "imports": [
    {{ "source": "../assets/models/cube.obj", "asset": "cube", "overwrite": true }}
  ],
  "scene": {{ "save": "scenes/main.bscene" }},
  "commands": [
    {{ "op": "create", "name": "Main Camera", "kind": "camera", "pos": [0, 2.6, -8.0] }},
    {{ "op": "camera", "entity": "Main Camera", "pos": [0, 2.6, -8.0], "eye": [0, 2.6, -8.0],
      "target": [0, 0.6, 0], "fov": 55, "near": 0.3, "far": 400, "main": true }},
    {{ "op": "set_main_camera", "entity": "Main Camera" }},
    {{ "op": "asset_instance", "asset": "cube", "name": "Ground",
      "pos": [0, -0.1, 0], "scale": [10, 0.2, 10] }},
    {{ "op": "add_component", "entity": "Ground", "kind": "BoxCollider" }},
    {{ "op": "asset_instance", "asset": "cube", "name": "Player",
      "pos": [0, 0.5, 0], "scale": [1, 1, 1] }},
    {{ "op": "add_component", "entity": "Player", "kind": "Rigidbody" }},
    {{ "op": "add_component", "entity": "Player", "kind": "BoxCollider" }},
    {{ "op": "set_component", "entity": "Player", "kind": "Rigidbody", "field": "useGravity", "value": true }},
    {{ "op": "physics_step", "steps": 20 }},
    {{ "op": "jump", "entity": "Player", "speed": 6.0 }},
    {{ "op": "physics_step", "steps": 20 }},
    {{ "op": "is_grounded", "entity": "Player" }},
    {{ "op": "components", "entity": "Player" }}
  ],
  "run": {{
    "target": "editor",
    "capture": "logs/run/main.png",
    "after": 20,
    "res": "1180x800",
    "scene": "scenes/main.bscene",
    "camera": "entity:Main Camera"
  }}
}}
"#,
            json_str(&abs.display().to_string().replace('\\', "/"))
        )
    };
    write_new(&abs.join("pipelines").join("main.json"), &pipeline, force, &mut out)?;
    Ok(out)
}

fn rel(root: &Path, p: &str) -> PathBuf {
    root.join(p)
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// 项目名 → 游戏 id（`金币跑酷` 这类非 ASCII 会被折成 `newproject`）。
fn sanitize_id(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect();
    while s.contains("__") {
        s = s.replace("__", "_");
    }
    let s = s.trim_matches('_').to_string();
    if s.is_empty() {
        "newproject".to_string()
    } else {
        s
    }
}

/// 脚手架自带的最小模型（1m 立方体，中心在原点）：引擎没有内置 primitive，
/// `create cube` 只挂空 Mesh（渲染缺资源）；新项目要"第一次跑就看得见"，必须有真 OBJ。
const CUBE_OBJ: &str = r#"# becf scaffold cube 1m (center at origin)
v -0.5 -0.5 -0.5
v 0.5 -0.5 -0.5
v 0.5 0.5 -0.5
v -0.5 0.5 -0.5
v -0.5 -0.5 0.5
v 0.5 -0.5 0.5
v 0.5 0.5 0.5
v -0.5 0.5 0.5
vn 0 0 -1
vn 0 0 1
vn -1 0 0
vn 1 0 0
vn 0 1 0
vn 0 -1 0
f 1//1 2//1 3//1
f 1//1 3//1 4//1
f 6//2 5//2 8//2
f 6//2 8//2 7//2
f 5//3 1//3 4//3
f 5//3 4//3 8//3
f 2//4 6//4 7//4
f 2//4 7//4 3//4
f 4//5 3//5 7//5
f 4//5 7//5 8//5
f 5//6 6//6 2//6
f 5//6 2//6 1//6
"#;

const BECF_TEMPLATE: &str = r#"// player.becf —— 无头脚手架模板（BECF 后端）
// 事件：on start() / on update(dt)。宿主函数见 EntityHost::known_names()。
// 组件 API 契约：add_component(entity, kind) / set_component(entity, kind, index, field, value)。
on start() {
  log("player: start")
  add_component(entity_id(), "Rigidbody")
  add_component(entity_id(), "BoxCollider")
  set_component(entity_id(), "Rigidbody", 0, "useGravity", true)
  physics_step(0.0166667)
  jump(entity_id(), 6.0)
  physics_step(0.0166667)
  log("player: stepped")
}

on update(dt) {
}
"#;

const LUA_TEMPLATE: &str = r#"-- player.lua —— 无头脚手架模板（Lua 5.4）
-- 事件：on_start / on_tick(dt)。组件 API 与 BECF 同签名（component_api 统一翻译）。
function on_start()
  log("player.lua: start")
  local id = entity_id()
  add_component(id, "Rigidbody")
  add_component(id, "BoxCollider")
  set_component(id, "Rigidbody", 0, "useGravity", true)
  physics_step(0.0166667)
  try_jump(id, 6.0)
  physics_step(0.0166667)
  log("player.lua: grounded=" .. tostring(is_grounded(id)))
end

function on_tick(dt)
end
"#;

const PY_TEMPLATE: &str = r#"# player.py —— 无头脚手架模板（Python）
# 当前 SceneRuntime 对 Python 明确报“后端未实现（Stub）”，不会假装执行；
# 接上 pyhost 执行器后，下面的调用与 BECF/Lua 同签名。

def on_start():
    log("player.py: start")
    eid = entity_id()
    add_component(eid, "Rigidbody")
    add_component(eid, "BoxCollider")
    set_component(eid, "Rigidbody", 0, "useGravity", True)
    physics_step(0.0166667)
    try_jump(eid, 6.0)
    physics_step(0.0166667)
    log("player.py: grounded=%s" % is_grounded(eid))


def on_tick(dt):
    pass
"#;

const CS_TEMPLATE: &str = r#"// player.cs —— 无头脚手架模板（C#，Unity 风格 API；严格 C#5）
using Becf;

public static class Player {
    private static GameObject go;
    private static Rigidbody rb;

    public static string on_start(string arg) {
        go = GameObject.Self();
        rb = go.AddComponent<Rigidbody>();
        go.AddComponent<BoxCollider>();
        if (rb != null) rb.useGravity = true;
        Becf.Host.Call("physics_step", "[0.0166667]");
        if (rb != null) rb.velocity = new Vec3(0f, 6f, 0f);
        Becf.Host.Call("physics_step", "[0.0166667]");
        string g = Physics.IsGrounded(go) ? "true" : "false";
        Becf.Host.Call("log", "[\"player.cs: grounded=" + g + "\"]");
        return "started";
    }

    public static string on_update(string dt) {
        return "tick";
    }
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "becf_scaffold_{tag}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        p
    }

    fn new_project_world(template: &str, tag: &str) -> EntityWorld {
        let dir = temp_dir(tag);
        let r = new_project(&dir, Some("tpl"), template, &[], true).expect("建项目");
        let w = crate::scene_io::load_world_from_path(&r.main_scene).expect("读回场景");
        let _ = std::fs::remove_dir_all(&dir);
        w
    }

    /// 3D 模板：主相机 + 平行光，**天空没有太阳**。
    #[test]
    fn template_3d_has_camera_light_and_sunless_sky() {
        let w = new_project_world("3d", "3d");
        assert_eq!(w.sky.sun_size, 0.0, "3D 模板默认天空不能有太阳");
        assert_eq!(w.sky.mode, crate::skybox::SkyboxMode::Procedural);
        assert!(
            w.entities.iter().any(|e| !e.cameras.is_empty()),
            "3D 模板必须有主相机"
        );
        assert!(
            w.entities.iter().any(|e| !e.lights.is_empty()),
            "3D 模板保留平行光实体（作为灯光组件，有图标）"
        );
    }

    /// 2D 模板：正交主相机 + Sprite，**纯色中性背景、不建太阳/平行光**。
    #[test]
    fn template_2d_has_flat_background_and_no_sun() {
        let w = new_project_world("2d", "2d");
        assert_eq!(
            w.sky.mode,
            crate::skybox::SkyboxMode::Solid,
            "2D 模板背景必须是纯色，不能沿用 3D 天空盒"
        );
        assert_eq!(w.sky.horizon, DEFAULT_2D_BG);
        assert_eq!(w.sky.sun_size, 0.0, "2D 模板不能有太阳");
        assert!(
            w.entities.iter().all(|e| e.lights.is_empty()),
            "2D 模板默认不创建 Sun/平行光实体"
        );
        assert!(
            w.entities
                .iter()
                .any(|e| e.cameras.first().map(|c| c.projection == 1).unwrap_or(false)),
            "2D 模板主相机必须是正交投影"
        );
        assert!(
            w.entities.iter().any(|e| !e.sprites.is_empty()),
            "2D 模板保留 Sprite 玩家"
        );
    }

    /// 两个模板都不允许出现「太阳」天空几何。
    #[test]
    fn no_template_draws_a_sun_disc() {
        for tpl in ["3d", "2d"] {
            let w = new_project_world(tpl, &format!("sun_{tpl}"));
            let eye = [0.0f32, 2.0, 0.0];
            assert!(
                crate::skybox::sun_disc_tris(&w.sky, eye, 100.0).is_empty(),
                "{tpl} 模板不允许有太阳几何"
            );
        }
    }

    #[test]
    fn template_selector_routes_2d() {
        assert!(is_2d_template("2d"));
        assert!(is_2d_template(" 2D "));
        assert!(!is_2d_template("3d"));
        assert!(!is_2d_template("empty"));
    }
}