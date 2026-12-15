//! # 可玩宿主入口（打包/正式包 Unity「Build Settings」式入口）
//!
//! 打包产物旁边放一份 `becf.host.json`，宿主（mainstream / launcher / game-only 外壳）
//! 启动时只做一件事：`HostEntry::discover(exe_dir)` → `apply_env()` → `becf_engine::run(..)`。
//! 这样「项目根在哪、默认场景是哪个、解析什么分辨率、默认天空什么参数」不再散落在
//! 各宿主的硬编码里，也不再需要打包脚本改源码。
//!
//! 本模块**不读 GPU、不画任何像素**，只做清单解析 + 环境变量落位 + 路径解析，
//! 因此 dev 版和 game-only 版都能编、都能在无头进程里单测。
//!
//! 清单格式（JSON，`becf.host/v1`）：
//!
//! ```json
//! {
//!   "schema": "becf.host/v1",
//!   "game": "mainstream",
//!   "project": ".",
//!   "scene": "scenes/main.bscene",
//!   "backend": "gl",
//!   "width": 1280,
//!   "height": 720,
//!   "fullscreen": false,
//!   "sky": "mode procedural top 0x235a8c horizon 0xa9c7e2 bottom 0x363b42 exposure 1.000 sun 0.3498,0.7197,-0.5997 0xfff2d0 0.0600"
//! }
//! ```
//!
//! `sky` 可以直接写 `.bscene` 里那一行的后半段（`mode …`），解析复用
//! [`SkyboxSettings::from_scene_line`]；写缺省/非法都回落到 procedural，不让正式包黑屏。

use std::path::{Path, PathBuf};

use becf_json::Json;

use crate::skybox::SkyboxSettings;

/// 清单文件名（与 `becf.exe` 同级）。
pub const MANIFEST_NAME: &str = "becf.host.json";
/// schema 标识。
pub const SCHEMA: &str = "becf.host/v1";
/// 覆盖清单路径的环境变量（开发期调试用；打包产物不依赖它）。
pub const ENV_MANIFEST: &str = "BECF_HOST_MANIFEST";

/// 宿主清单。
#[derive(Clone, Debug, PartialEq)]
pub struct HostManifest {
    pub schema: String,
    /// 游戏模块名（`mainstream` / `Secondaryflow` …），宿主据此加载 dll。
    pub game: String,
    /// 项目根，相对清单所在目录（`.` = 同级）。
    pub project: String,
    /// 启动场景，项目相对；缺省由宿主决定。
    pub scene: Option<String>,
    /// 渲染后端偏好（`gl` 默认；`vk` 仍受 vk 门禁约束，本模块只透传不强制）。
    pub backend: String,
    pub width: u32,
    pub height: u32,
    pub fullscreen: bool,
    /// 正式包默认天空（场景里没有 `sky` 行时用；场景有则以场景为准）。
    pub sky: SkyboxSettings,
}

impl Default for HostManifest {
    fn default() -> Self {
        HostManifest {
            schema: SCHEMA.to_string(),
            game: "mainstream".to_string(),
            project: ".".to_string(),
            scene: None,
            backend: "gl".to_string(),
            width: 1280,
            height: 720,
            fullscreen: false,
            sky: SkyboxSettings::default(),
        }
    }
}

impl HostManifest {
    /// 打包/建包时生成一份清单（`sky` 写默认 procedural，保证正式包默认有天空）。
    pub fn new_for(game: impl Into<String>, project: impl Into<String>) -> Self {
        HostManifest {
            game: game.into(),
            project: project.into(),
            ..HostManifest::default()
        }
    }

    /// 解析 JSON 文本。`schema` 不匹配只日志不失败（向前兼容）。
    pub fn from_json(text: &str) -> Result<Self, String> {
        let root = becf_json::parse(text).map_err(|e| format!("清单 JSON 解析失败：{e}"))?;
        let mut m = HostManifest::default();
        if let Some(s) = root.get("schema").and_then(Json::as_str) {
            if s != SCHEMA {
                eprintln!("[host] 清单 schema={s}（期望 {SCHEMA}），按 v1 继续解析");
            }
            m.schema = s.to_string();
        }
        if let Some(s) = root.get("game").and_then(Json::as_str) {
            m.game = s.to_string();
        }
        if let Some(s) = root.get("project").and_then(Json::as_str) {
            m.project = s.to_string();
        }
        if let Some(s) = root.get("scene").and_then(Json::as_str) {
            if !s.trim().is_empty() {
                m.scene = Some(s.to_string());
            }
        }
        if let Some(s) = root.get("backend").and_then(Json::as_str) {
            m.backend = s.to_string();
        }
        if let Some(v) = root.get("width").and_then(Json::as_f64) {
            if v >= 64.0 {
                m.width = v as u32;
            }
        }
        if let Some(v) = root.get("height").and_then(Json::as_f64) {
            if v >= 64.0 {
                m.height = v as u32;
            }
        }
        if let Some(b) = root.get("fullscreen").and_then(Json::as_bool) {
            m.fullscreen = b;
        }
        if let Some(s) = root.get("sky").and_then(Json::as_str) {
            match SkyboxSettings::from_scene_line(&format!("sky {s}")) {
                Ok(sky) => m.sky = sky.sanitized().unwrap_or_else(|_| SkyboxSettings::default()),
                Err(e) => {
                    eprintln!("[host] 清单 sky 行非法（{e}），回退默认 procedural");
                    m.sky = SkyboxSettings::default();
                }
            }
        }
        Ok(m)
    }

    pub fn to_json(&self) -> String {
        let sky_line = self.sky.to_scene_line();
        let sky_body = sky_line.strip_prefix("sky ").unwrap_or(&sky_line).to_string();
        let obj = Json::Obj(vec![
            ("schema".into(), Json::Str(self.schema.clone())),
            ("game".into(), Json::Str(self.game.clone())),
            ("project".into(), Json::Str(self.project.clone())),
            (
                "scene".into(),
                match &self.scene {
                    Some(s) => Json::Str(s.clone()),
                    None => Json::Null,
                },
            ),
            ("backend".into(), Json::Str(self.backend.clone())),
            ("width".into(), Json::Num(self.width as f64)),
            ("height".into(), Json::Num(self.height as f64)),
            ("fullscreen".into(), Json::Bool(self.fullscreen)),
            ("sky".into(), Json::Str(sky_body)),
        ]);
        obj.dump_pretty()
    }

    pub fn load(dir: &Path) -> Result<Self, String> {
        let file = dir.join(MANIFEST_NAME);
        let text = std::fs::read_to_string(&file)
            .map_err(|e| format!("读 {} 失败：{e}", file.display()))?;
        Self::from_json(&text).map_err(|e| format!("{}：{e}", file.display()))
    }

    pub fn write(&self, dir: &Path) -> Result<PathBuf, String> {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建目录失败：{e}"))?;
        let file = dir.join(MANIFEST_NAME);
        std::fs::write(&file, self.to_json())
            .map_err(|e| format!("写 {} 失败：{e}", file.display()))?;
        Ok(file)
    }
}

/// 已解析的宿主入口（清单 + 绝对化的项目根）。
#[derive(Clone, Debug)]
pub struct HostEntry {
    /// 清单所在目录（通常是 exe 目录）。
    pub root: PathBuf,
    pub manifest: HostManifest,
}

impl HostEntry {
    /// 在 `exe_dir` 下找清单；`BECF_HOST_MANIFEST` 指向文件时优先。
    /// 找不到 → `Err`（宿主可以自己决定是报错还是走编辑器 Hub）。
    pub fn discover(exe_dir: impl AsRef<Path>) -> Result<Self, String> {
        let dir = exe_dir.as_ref();
        if let Ok(p) = std::env::var(ENV_MANIFEST) {
            let path = PathBuf::from(p);
            let text = std::fs::read_to_string(&path)
                .map_err(|e| format!("读 {} 失败：{e}", path.display()))?;
            let manifest = HostManifest::from_json(&text)?;
            let root = path.parent().unwrap_or(dir).to_path_buf();
            return Ok(HostEntry { root, manifest });
        }
        let manifest = HostManifest::load(dir)?;
        Ok(HostEntry {
            root: dir.to_path_buf(),
            manifest,
        })
    }

    /// 项目根绝对路径（清单 `project` 相对清单目录）。
    pub fn project_root(&self) -> PathBuf {
        let p = PathBuf::from(&self.manifest.project.trim());
        // `.` / `./` 直接就是清单目录本身：不要拼出 `dir\.`（比较路径时会不相等）。
        if p.as_os_str() == "." || p.as_os_str().is_empty() {
            return self.root.clone();
        }
        if p.is_absolute() {
            p
        } else {
            self.root.join(p)
        }
    }

    /// 启动场景绝对路径（清单没写 → None，由宿主回落到项目 `main_scene`）。
    pub fn scene_path(&self) -> Option<PathBuf> {
        let s = self.manifest.scene.as_ref()?;
        let p = PathBuf::from(s);
        Some(if p.is_absolute() {
            p
        } else {
            self.project_root().join(p)
        })
    }

    /// 正式包天空：清单里的（默认 procedural）。
    pub fn skybox(&self) -> SkyboxSettings {
        self.manifest.sky.clone()
    }

    /// 需要落位的环境变量（测试可直接比对，不必污染进程）。
    pub fn env_pairs(&self) -> Vec<(String, String)> {
        let mut out = vec![
            (
                "BECF_PROJECT_ROOT".to_string(),
                self.project_root().display().to_string(),
            ),
            ("BECF_RENDER_BACKEND".to_string(), self.manifest.backend.clone()),
        ];
        if let Some(p) = self.scene_path() {
            out.push(("BECF_EDITOR_OPEN_SCENE".to_string(), p.display().to_string()));
        }
        out
    }

    /// 真正写进本进程环境变量（宿主在 `run` 之前调一次）。
    pub fn apply_env(&self) -> usize {
        let pairs = self.env_pairs();
        for (k, v) in &pairs {
            std::env::set_var(k, v);
        }
        pairs.len()
    }

    /// 一行启动摘要（宿主日志首行）。
    pub fn summary(&self) -> String {
        format!(
            "[host] schema={} game={} project={} scene={} backend={} {}x{}{} sky={}",
            self.manifest.schema,
            self.manifest.game,
            self.project_root().display(),
            self.manifest
                .scene
                .clone()
                .unwrap_or_else(|| "<项目 main_scene>".into()),
            self.manifest.backend,
            self.manifest.width,
            self.manifest.height,
            if self.manifest.fullscreen { " fullscreen" } else { "" },
            self.manifest.sky.mode.as_str()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_manifest_roundtrip_keeps_sky() {
        let m = HostManifest::new_for("mainstream", ".");
        let text = m.to_json();
        let back = HostManifest::from_json(&text).unwrap();
        assert_eq!(back.game, "mainstream");
        assert_eq!(back.backend, "gl");
        // 期望值取自 `SkyboxSettings::default()`，不再写死色值——默认天空是引擎口径
        // （P0-SKY-2：程序化渐变、无太阳），改默认不该让本测试变成"色值快照"。
        let d = crate::skybox::SkyboxSettings::default();
        assert_eq!(back.sky.mode, crate::skybox::SkyboxMode::Procedural);
        assert_eq!(back.sky.top, d.top);
        assert_eq!(back.sky.sun_size, 0.0, "Host 默认天空不允许带太阳");
        assert_eq!(back, m);
    }

    #[test]
    fn bad_sky_falls_back_to_default() {
        let m = HostManifest::from_json(
            r#"{ "schema": "becf.host/v1", "game": "g", "project": ".", "sky": "mode 乱写" }"#,
        )
        .unwrap();
        let d = crate::skybox::SkyboxSettings::default();
        assert_eq!(m.sky.mode, crate::skybox::SkyboxMode::Procedural);
        assert_eq!(m.sky.top, d.top);
        assert_eq!(m.sky.sun_size, 0.0, "回退到默认天空时也不能冒出太阳");
    }

    #[test]
    fn discover_reads_scene_and_env_pairs() {
        let dir = std::env::temp_dir().join(format!("becf_host_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("scenes")).unwrap();
        std::fs::write(dir.join("scenes/main.bscene"), b"# becf scene v1\n").unwrap();
        let mut m = HostManifest::new_for("mainstream", ".");
        m.scene = Some("scenes/main.bscene".into());
        m.sky.mode = crate::skybox::SkyboxMode::Solid;
        m.write(&dir).unwrap();
        std::env::remove_var(ENV_MANIFEST);
        let e = HostEntry::discover(&dir).unwrap();
        assert_eq!(e.project_root(), dir);
        assert_eq!(e.scene_path().unwrap(), dir.join("scenes/main.bscene"));
        assert_eq!(e.skybox().mode, crate::skybox::SkyboxMode::Solid);
        let pairs = e.env_pairs();
        assert!(pairs.iter().any(|(k, _)| k == "BECF_PROJECT_ROOT"));
        assert!(pairs.iter().any(|(k, _)| k == "BECF_EDITOR_OPEN_SCENE"));
        assert!(e.summary().contains("sky=solid"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
