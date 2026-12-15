//! 外部模型导入：`source → <project>/assets/models/<asset_id>/` + `asset.json`。
//!
//! 设计口径（2026-12-13，无头管线与编辑器拖放共用同一份实现）：
//!
//! * **唯一入口** [`import_model`]：给项目目录、源文件、asset_id，落盘资产目录与清单。
//!   编辑器拖放只需要调这一个函数（或走同名的无头命令 `import_model`），不复制逻辑。
//! * **源文件一律进项目**：源（`.obj/.glb/.fbx`）原样复制为 `<asset_id>.<src_ext>`，
//!   渲染用的 `.obj/.mtl` 固定写成 `<asset_id>.obj` / `<asset_id>.mtl`（GLB/FBX 由本模块转换）。
//! * **`.bscene` 只写相对标识**：场景里 `MeshRef{volume:"obj", segment:<asset_id>}`，
//!   资产文件靠 `assets/models/<asset_id>/` 约定解析；清单里的路径也全是项目相对路径。
//! * **可追溯**：`asset.json` 记 `asset_id / source{file,sha256,bytes,format} /
//!   mesh{obj,mtl,tris,verts,parts} / imported_at / generator`，同时写运行日志 `t=asset`。
//!
//! 本模块不读编辑器状态、不建窗口、不依赖外部 exe/dll。

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use becf_assets::import::glb::{load_glb_full, load_gltf_text};

/// 导入请求（编辑器拖放 / 无头命令 `import_model` / 管线 `imports` 段共用）。
#[derive(Clone, Debug)]
pub struct ImportRequest {
    /// 项目根（含 `assets/models/`）。
    pub project: PathBuf,
    /// 源模型绝对路径（`.obj` / `.glb` / `.fbx`）。
    pub source: PathBuf,
    /// 资产 id：只用 `[A-Za-z0-9_-]`，同时当 `assets/models/<id>/` 目录名与场景 `segment`。
    pub asset_id: String,
    /// 已存在时是否覆盖（默认 false：报错，避免静默改项目资产）。
    pub overwrite: bool,
    /// 面板显示名（空 = 源文件名）。
    pub display_name: String,
    /// Unity 语义导入设置（scale/up/forward/colliders/materials/textures）。
    pub settings: ImportSettings,
    /// 音频导入设置（`kind=audio` 专用；模型忽略）。
    pub audio_settings: AudioSettings,
    /// 测试/压测资产：正式包按 main_scene 引用闭包 + `test_only` 排除，不进 dist。
    pub test_only: bool,
}

impl ImportRequest {
    /// 最常用构造：项目 + 源 + asset_id，其余取默认（Y-up、-Z、不生成碰撞体、导入材质）。
    pub fn new(project: impl Into<PathBuf>, source: impl Into<PathBuf>, asset_id: impl Into<String>) -> Self {
        Self {
            project: project.into(),
            source: source.into(),
            asset_id: asset_id.into(),
            overwrite: false,
            display_name: String::new(),
            settings: ImportSettings::default(),
            audio_settings: AudioSettings::default(),
            test_only: false,
        }
    }
}

/// Unity 语义的导入设置（写进 `asset.json.importer.settings`，reimport 原样沿用）。
#[derive(Clone, Debug, PartialEq)]
pub struct ImportSettings {
    /// 单轴缩放（Unity 的 Scale Factor）。
    pub scale_factor: f32,
    /// 全局缩放（Unity 的 Global Scale，与 scale_factor 相乘）。
    pub global_scale: f32,
    /// `Y`（默认）| `Z`：`Z` = 源为 Z-up（FBX 常见），导入时旋成 Y-up。
    pub up_axis: String,
    /// `-Z`（默认）| `+Z` | `+X` | `-X`：源朝向后，导入时绕 Y 轴对齐到引擎 `-Z`。
    pub forward_axis: String,
    /// `none`（默认）| `box` | `mesh`：实例化时是否自动挂 Collider（box 用 bounds.size）。
    pub generate_colliders: String,
    /// 是否导入材质（false = 全部落成单一默认材质，颜色 `[0.69,0.69,0.69]`）。
    pub import_materials: bool,
    /// 是否导入贴图（引擎当前只吃材质色/顶点色，true 会在 dependencies 里记“未烘焙”）。
    pub import_textures: bool,
}

impl Default for ImportSettings {
    fn default() -> Self {
        Self {
            scale_factor: 1.0,
            global_scale: 1.0,
            up_axis: "Y".to_string(),
            forward_axis: "-Z".to_string(),
            generate_colliders: "none".to_string(),
            import_materials: true,
            import_textures: false,
        }
    }
}

impl ImportSettings {
    /// 是否全是默认值（默认时 OBJ 源保持字节直通，不做顶点重写）。
    pub fn is_default(&self) -> bool {
        self.scale_factor == 1.0
            && self.global_scale == 1.0
            && Self::norm_axis(&self.up_axis) == "Y"
            && Self::norm_forward(&self.forward_axis) == "-Z"
            && self.import_materials
    }

    fn norm_axis(s: &str) -> String {
        s.trim().to_ascii_uppercase()
    }

    fn norm_forward(s: &str) -> &'static str {
        match s.trim().to_ascii_uppercase().as_str() {
            "+Z" => "+Z",
            "+X" => "+X",
            "-X" => "-X",
            _ => "-Z",
        }
    }

    /// `asset.json.importer.settings` 的 JSON 片段（固定键序，便于 diff）。
    pub fn to_json(&self) -> String {
        format!(
            "{{ \"scale_factor\": {}, \"global_scale\": {}, \"up_axis\": \"{}\", \"forward_axis\": \"{}\", \
             \"generate_colliders\": \"{}\", \"import_materials\": {}, \"import_textures\": {} }}",
            fmt_f32(self.scale_factor),
            fmt_f32(self.global_scale),
            Self::norm_axis(&self.up_axis),
            Self::norm_forward(&self.forward_axis),
            collider_kind(&self.generate_colliders),
            self.import_materials,
            self.import_textures
        )
    }

    /// 从 `asset.json` 反解（v1 没有 settings → 全默认）。
    pub fn from_manifest(v: &crate::editor_assetdb::J) -> Self {
        match v.get("importer").and_then(|i| i.get("settings")) {
            Some(set) => Self::from_settings_json(set),
            None => Self::default(),
        }
    }

    /// 从"直接就是 settings 对象"的 JSON 反解（headless `settings:{...}`、UI 表单都用它）。
    pub fn from_settings_json(set: &crate::editor_assetdb::J) -> Self {
        use crate::editor_assetdb::J;
        let mut s = Self::default();
        if let Some(n) = set.get("scale_factor").and_then(|x| x.as_f64()) {
            s.scale_factor = n as f32;
        }
        if let Some(n) = set.get("global_scale").and_then(|x| x.as_f64()) {
            s.global_scale = n as f32;
        }
        if let Some(x) = set.get("up_axis").and_then(J::as_str) {
            s.up_axis = x.to_string();
        }
        if let Some(x) = set.get("forward_axis").and_then(J::as_str) {
            s.forward_axis = x.to_string();
        }
        if let Some(x) = set.get("generate_colliders").and_then(J::as_str) {
            s.generate_colliders = x.to_string();
        }
        if let Some(b) = set.get("import_materials").and_then(J::as_bool) {
            s.import_materials = b;
        }
        if let Some(b) = set.get("import_textures").and_then(J::as_bool) {
            s.import_textures = b;
        }
        s
    }

    /// 顶点/法线变换：先 up→Y，再 forward→-Z，最后乘缩放。
    pub fn transform(&self, p: [f32; 3], n: [f32; 3]) -> ([f32; 3], [f32; 3]) {
        let s = self.scale_factor * self.global_scale;
        let up_z = Self::norm_axis(&self.up_axis) == "Z";
        let rot = |v: [f32; 3]| -> [f32; 3] {
            // 1) Z-up → Y-up：(x, y, z) → (x, z, -y)
            let (x, y, z) = if up_z { (v[0], v[2], -v[1]) } else { (v[0], v[1], v[2]) };
            // 2) 朝向对齐到引擎 -Z（绕 Y 轴）
            let (x, z) = match Self::norm_forward(&self.forward_axis) {
                "+Z" => (-x, -z),
                "+X" => (-z, x),
                "-X" => (z, -x),
                _ => (x, z),
            };
            [x * s, y * s, z * s]
        };
        (rot(p), rot(n))
    }
}

fn collider_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "box" => "box",
        "mesh" => "mesh",
        _ => "none",
    }
}

/// 音频导入设置（`asset.json.importer.settings`，`kind=audio` 专用）。
#[derive(Clone, Debug, PartialEq)]
pub struct AudioSettings {
    /// 默认循环（场景 `AudioSource.looping` 的初值提示）。
    pub looping: bool,
    /// 默认音量（0..=4）。
    pub volume: f32,
    /// 是否峰值归一化（导入期只记录意图，运行期按需处理）。
    pub normalize: bool,
}

impl Default for AudioSettings {
    fn default() -> Self {
        Self {
            looping: false,
            volume: 1.0,
            normalize: false,
        }
    }
}

impl AudioSettings {
    pub fn to_json(&self) -> String {
        format!(
            "{{ \"looping\": {}, \"volume\": {}, \"normalize\": {} }}",
            self.looping,
            fmt_f32(self.volume),
            self.normalize
        )
    }

    pub fn from_manifest(v: &crate::editor_assetdb::J) -> Self {
        use crate::editor_assetdb::J;
        let mut s = Self::default();
        if let Some(set) = v.get("importer").and_then(|i| i.get("settings")) {
            if let Some(b) = set.get("looping").and_then(J::as_bool) {
                s.looping = b;
            }
            if let Some(n) = set.get("volume").and_then(J::as_f64) {
                s.volume = n as f32;
            }
            if let Some(b) = set.get("normalize").and_then(J::as_bool) {
                s.normalize = b;
            }
        }
        s
    }
}

/// 音频元数据（v2 `audio` 块）。
///
/// 事实全部来自运行期同一份解码（`crate::audio::decode_bytes` → `becf_assets::audio`）：
/// `channels / sample_rate / frames` 直接取解码结果，`bits` 由 WAV `fmt ` 块补，
/// 压缩格式（vorbis/opus）`bits = 0`。**不另写一套音频解析。**
#[derive(Clone, Debug, PartialEq)]
pub struct AudioInfo {
    /// `pcm_s16le` / `pcm_u8` / `pcm_f32le` / `vorbis` / `opus`。
    pub codec: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub bits: u16,
    pub frames: u64,
    /// 毫秒（`frames / sample_rate` 四舍五入）。
    pub duration_ms: u32,
}

impl Default for AudioInfo {
    fn default() -> Self {
        Self {
            codec: String::new(),
            channels: 0,
            sample_rate: 0,
            bits: 0,
            frames: 0,
            duration_ms: 0,
        }
    }
}

impl AudioInfo {
    /// `[audio] codec=... ch=... sr=... bits=... frames=... duration_ms=...`（日志一行）。
    pub fn line(&self) -> String {
        format!(
            "codec={} channels={} sample_rate={} bits={} frames={} duration_ms={}",
            self.codec, self.channels, self.sample_rate, self.bits, self.frames, self.duration_ms
        )
    }
}

/// 音频资产支持的扩展名（WAV PCM / Ogg Vorbis / Ogg Opus）。
pub const AUDIO_EXTS: &[&str] = &["wav", "ogg", "opus", "oga"];

fn fmt_f32(v: f32) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{:.1}", v)
    } else {
        format!("{v}")
    }
}

/// 导入结果（日志/报告/编辑器面板共用）。
#[derive(Clone, Debug, Default)]
pub struct ImportRecord {
    pub asset_id: String,
    /// 稳定资产 guid（`becf.asset/v2` 的 `guid`）：首导生成，**reimport 沿用不变**
    /// （源内容变了靠 `source.sha256` 表达，不靠换 guid）。
    pub guid: String,
    /// 面板显示名（`asset.json.display_name`）。
    pub display_name: String,
    /// 目录资产（项目相对，正斜杠）：`assets/models/<id>`。
    pub dir_rel: String,
    /// 渲染网格（项目相对）：`assets/models/<id>/<id>.obj`。
    pub obj_rel: String,
    /// 材质（项目相对，可能为空串表示没有 `.mtl`）。
    pub mtl_rel: String,
    /// 源文件（项目相对）：`assets/models/<id>/<id>.<src_ext>`。
    pub source_rel: String,
    pub source_name: String,
    pub source_format: String,
    pub source_sha256: String,
    pub source_bytes: u64,
    pub tris: usize,
    pub verts: usize,
    /// part 数（= Unity submesh 数）。
    pub parts: usize,
    /// 逐 part 明细（v2 `mesh.parts[]`）。
    pub parts_detail: Vec<PartInfo>,
    /// 材质表（v2 `materials[]`）。
    pub materials: Vec<MatInfo>,
    /// 依赖（v2 `dependencies[]`：源文件 / OBJ / MTL / 贴图）。
    pub dependencies: Vec<DepInfo>,
    /// 整包包围盒（v2 `mesh.bounds`）。
    pub bounds: Bounds3,
    /// 导入设置（v2 `importer.settings`）。
    pub settings: ImportSettings,
    /// 音频元数据（`kind=audio` 时有值；模型为 `None`）。
    pub audio: Option<AudioInfo>,
    /// 音频导入设置（`kind=audio` 专用）。
    pub audio_settings: AudioSettings,
    /// 测试/压测资产：正式包按闭包口径排除。
    pub test_only: bool,
    /// 源格式 → OBJ 的转换说明（obj 直通时为空）。
    pub converter: String,
    pub imported_at: String,
    pub manifest_rel: String,
    /// reimport 时源 sha256 未变 → 不重写任何文件。
    pub unchanged: bool,
}

/// 单个 part（= Unity submesh）的元数据。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PartInfo {
    pub index: usize,
    pub name: String,
    pub material: String,
    pub tris: usize,
    pub verts: usize,
    pub min: [f32; 3],
    pub max: [f32; 3],
}

/// 材质元数据。
#[derive(Clone, Debug, PartialEq)]
pub struct MatInfo {
    pub name: String,
    pub diffuse: [f32; 3],
}

/// 依赖项。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DepInfo {
    /// `source` / `render_obj` / `mtl` / `texture`。
    pub kind: String,
    pub path: String,
    /// 备注（如贴图未烘焙的原因）。
    pub note: String,
}

/// 包围盒（v2 `mesh.bounds`）。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bounds3 {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl Default for Bounds3 {
    fn default() -> Self {
        Self {
            min: [0.0; 3],
            max: [0.0; 3],
        }
    }
}

impl Bounds3 {
    pub fn size(&self) -> [f32; 3] {
        [
            self.max[0] - self.min[0],
            self.max[1] - self.min[1],
            self.max[2] - self.min[2],
        ]
    }
}

impl ImportRecord {
    /// 一行摘要（stdout / `[import]` 日志）。
    pub fn line(&self) -> String {
        format!(
            "guid={} asset={} dir={} obj={} src={} sha256={} bytes={} tris={} verts={} parts={} format={} test_only={}{}{}",
            self.guid,
            self.asset_id,
            self.dir_rel,
            self.obj_rel,
            self.source_rel,
            &self.source_sha256[..16.min(self.source_sha256.len())],
            self.source_bytes,
            self.tris,
            self.verts,
            self.parts,
            self.source_format,
            self.test_only,
            if self.unchanged { " unchanged=true" } else { "" },
            if self.converter.is_empty() {
                String::new()
            } else {
                format!(" converter={}", self.converter)
            }
        ) + &match &self.audio {
            Some(a) => format!(" [audio] {}", a.line()),
            None => String::new(),
        }
    }
}

/// 一条“网格块”：OBJ/GLB/FBX 统一落到这个中间结构再写 `.obj`。
struct Part {
    name: String,
    material: String,
    color: [f32; 3],
    positions: Vec<[f32; 3]>,
    normals: Vec<[f32; 3]>,
    indices: Vec<u32>,
}

/// 导入一个外部模型到项目资产目录，并写 `asset.json`。**唯一实现**。
pub fn import_model(req: &ImportRequest) -> Result<ImportRecord, String> {
    import_inner(req, None)
}

/// 内部实现：`guid_override` 用于 reimport —— 源变了也**沿用旧 guid**（v2 契约）。
fn import_inner(req: &ImportRequest, guid_override: Option<String>) -> Result<ImportRecord, String> {
    let id = sanitize_id(&req.asset_id);
    if id.is_empty() {
        return Err("asset_id 为空或全是非法字符（允许 A-Z a-z 0-9 _ -）".into());
    }
    if !req.source.is_file() {
        return Err(format!("源模型不存在：{}", req.source.display()));
    }
    let ext = req
        .source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let bytes = std::fs::read(&req.source)
        .map_err(|e| format!("读源模型失败 {}：{e}", req.source.display()))?;

    // 真实容器/格式校验：扩展名谎报（如 .zip 实为 7z、.obj 实为 FBX）必须明确报错，
    // 不能静默按错误格式解析。zip/7z 容器提示先解包（运行时自动解包见 archive 模块）。
    //
    // 例外：archive::verify_extension 旧版对 .gltf 无条件拒绝（“外部资源不支持”
    // 的旧缺口）。这里对 .gltf 只保留压缩容器/扩展名谎报校验；文本 JSON 合法性、
    // 外部 .bin/图片读取由 load_gltf_text 在解析分支里兜底，失败同样是明确错误。
    if ext == "gltf" {
        if let Some(c) = becf_assets::import::archive::detect_container(&bytes) {
            return Err(format!(
                "「{}」是 {} 压缩容器，不能直接当模型导入；请先解包，再导入其中的模型文件。",
                req.source.display(),
                c.as_str()
            ));
        }
        if let Some(kind) = becf_assets::import::archive::detect_model(&bytes) {
            if kind != becf_assets::import::archive::ModelKind::GltfJson {
                return Err(format!(
                    "扩展名谎报：「{}」声明为 .gltf，但文件头识别为 {}；请改名为正确扩展名后重试（不会按错误格式静默解析）。",
                    req.source.display(),
                    kind.as_str()
                ));
            }
        }
    } else if let Err(e) = becf_assets::import::archive::verify_extension(
        &req.source.to_string_lossy(),
        &bytes,
    ) {
        return Err(format!("{e}（源：{}）", req.source.display()));
    }

    if !matches!(ext.as_str(), "obj" | "glb" | "gltf" | "fbx") {
        return Err(format!(
            "不支持的源格式 .{ext}（只支持 obj / glb / gltf / fbx；zip/7z 请先解包）：{}",
            req.source.display()
        ));
    }
    if ext == "obj" && bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(format!(
            "OBJ 文件为空（0 字节或仅空白），已拒绝导入：{}",
            req.source.display()
        ));
    }
    let sha = sha256_hex(&bytes);

    let dir = req.project.join("assets").join("models").join(&id);
    let manifest = dir.join("asset.json");
    // 覆盖/重导前先读旧清单：guid、settings、test_only、display_name 以旧值为准（v2 契约）。
    let old = if manifest.is_file() {
        read_manifest_json(&manifest)
    } else {
        None
    };
    if manifest.exists() && !req.overwrite {
        return Err(format!(
            "资产已存在：{}（要覆盖请传 overwrite=true）",
            manifest.display()
        ));
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建资产目录失败 {}：{e}", dir.display()))?;

    // 0) 源未变且已有产物 → 不重写任何文件（reimport 幂等）。
    if let Some(old_text) = old.as_deref() {
        if req.overwrite {
            let old_v = crate::editor_assetdb::parse_json(old_text);
            let old_sha = old_v
                .as_ref()
                .and_then(|v| v.get("source"))
                .and_then(|s| s.get("sha256"))
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string();
            let obj_exists = dir.join(format!("{id}.obj")).is_file();
            // 只有"已经是 v2 清单 + 源没变 + 产物在"才算幂等；v1 清单必须走一遍升级到 v2。
            let schema = old_v
                .as_ref()
                .and_then(|v| v.get("schema"))
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string();
            if schema == "becf.asset/v2" && old_sha == sha && obj_exists {
                if let Some(v) = old_v.as_ref() {
                    let rec = record_from_manifest(&id, v);
                    crate::runlog::asset(
                        &rec.guid,
                        &rec.asset_id,
                        &rec.dir_rel,
                        &rec.obj_rel,
                        &rec.source_rel,
                        &rec.source_sha256,
                        rec.source_bytes,
                        rec.tris,
                        rec.verts,
                        rec.parts,
                        &rec.source_format,
                        &rec.converter,
                    );
                    return Ok(rec);
                }
            }
        }
    }

    // 1) 源文件进项目（原子写：先 .tmp 再 rename）。
    let src_name = format!("{id}.{ext}");
    write_atomic(&dir.join(&src_name), &bytes)?;

    // 2) 渲染用 OBJ/MTL。
    // glTF 外部图片缺失/解码失败、贴图未烘焙等缺口在解析阶段收集，
    // 稍后写进 asset.json 的 dependencies[]，绝不假装“有贴图”。
    let mut gltf_texture_notes: Vec<String> = Vec::new();
    let (mut parts, converter) = match ext.as_str() {
        "obj" => {
            let text = String::from_utf8(bytes.clone())
                .map_err(|_| "OBJ 不是 UTF-8 文本（本引擎只吃文本 OBJ）".to_string())?;
            // 材质优先取源旁边那份；源没有（如 reimport 用的是工程内副本）就沿用目录里已有的 <id>.mtl。
            let mtl_text = read_sibling_mtl(&req.source)
                .or_else(|| std::fs::read_to_string(dir.join(format!("{id}.mtl"))).ok());
            let meshes = becf_assets::import::obj::load_obj_with_mtl(&text, mtl_text.as_deref())
                .map_err(|e| format!("OBJ 解析失败：{e}"))?;
            let colors = mtl_text
                .as_deref()
                .map(parse_mtl_colors)
                .unwrap_or_default();
            let parts = meshes
                .into_iter()
                .filter(|m| !m.indices.is_empty())
                .map(|m| {
                    let color = colors.get(&m.material).copied().unwrap_or([0.69, 0.69, 0.69]);
                    Part {
                        name: m.name,
                        material: m.material,
                        color,
                        positions: m.positions,
                        normals: m.normals,
                        indices: m.indices,
                    }
                })
                .collect::<Vec<_>>();
            (parts, String::new())
        }
        "glb" => {
            let import = load_glb_full(&bytes).map_err(|e| format!("GLB 解析失败：{e}"))?;
            let mut colors: Vec<[f32; 3]> = Vec::new();
            for m in &import.materials {
                colors.push(linear_to_srgb3(m.base_color));
            }
            let parts = import
                .meshes
                .iter()
                .enumerate()
                .filter(|(_, m)| !m.indices.is_empty())
                .map(|(i, m)| {
                    let binding = import.bindings.get(i);
                    let mi = binding.and_then(|b| b.material_index).unwrap_or(usize::MAX);
                    let color = colors.get(mi).copied().unwrap_or([0.69, 0.69, 0.69]);
                    Part {
                        name: binding
                            .map(|b| b.mesh_name.clone())
                            .unwrap_or_else(|| m.name.clone()),
                        material: binding
                            .map(|b| b.material_name.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("mat_{mi}")),
                        color,
                        positions: m.positions.clone(),
                        normals: m.normals.clone(),
                        indices: m.indices.clone(),
                    }
                })
                .collect::<Vec<_>>();
            (parts, "glb→obj（becf-assets/import::glb）".to_string())
        }
        "gltf" => {
            let text = String::from_utf8(bytes.clone())
                .map_err(|_| "glTF 文本不是 UTF-8（.gltf 必须是 JSON 文本）".to_string())?;
            // 外部 .bin / 图片按 .gltf 所在目录解析（与 OBJ 找 sibling .mtl 同口径）。
            let src_dir = req
                .source
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_default();
            let resolve = |uri: &str| -> Option<Vec<u8>> {
                let rel = decode_gltf_uri(uri);
                // data: 由 glb 解析器自行处理；远程 URL / file: 不做本地读取。
                if rel.is_empty()
                    || rel.starts_with("data:")
                    || rel.starts_with("http://")
                    || rel.starts_with("https://")
                    || rel.starts_with("file:")
                {
                    return None;
                }
                let p = Path::new(&rel);
                let full = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    src_dir.join(p)
                };
                std::fs::read(&full).ok()
            };
            let import = load_gltf_text(&text, &resolve)
                .map_err(|e| format!("glTF 解析失败：{e}"))?;

            // 图像缺口登记：外部文件缺失/解码失败必须写明，不许假装有贴图。
            for img in &import.images {
                if let Some(err) = &img.decode_error {
                    gltf_texture_notes.push(format!(
                        "gltf 图像 `{}` 不可用（{}）：已按材质 Kd 纯色导入，未烘焙贴图",
                        img.name, err
                    ));
                }
            }
            if import
                .materials
                .iter()
                .any(|m| m.base_color_texture.is_some())
            {
                gltf_texture_notes.push(
                    "gltf 材质含 baseColorTexture：当前 OBJ/MTL 只写 Kd 纯色，未写 map_Kd（贴图不参与渲染）"
                        .to_string(),
                );
            }

            // 与 glb 分支完全同路：bindings 取 material_name + base_color，
            // linear→sRGB 后落 Part.color，最终由 write_obj 写进 MTL Kd。
            let mut colors: Vec<[f32; 3]> = Vec::new();
            for m in &import.materials {
                colors.push(linear_to_srgb3(m.base_color));
            }
            let parts = import
                .meshes
                .iter()
                .enumerate()
                .filter(|(_, m)| !m.indices.is_empty())
                .map(|(i, m)| {
                    let binding = import.bindings.get(i);
                    let mi = binding.and_then(|b| b.material_index).unwrap_or(usize::MAX);
                    let color = colors.get(mi).copied().unwrap_or([0.69, 0.69, 0.69]);
                    Part {
                        name: binding
                            .map(|b| b.mesh_name.clone())
                            .unwrap_or_else(|| m.name.clone()),
                        material: binding
                            .map(|b| b.material_name.clone())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| format!("mat_{mi}")),
                        color,
                        positions: m.positions.clone(),
                        normals: m.normals.clone(),
                        indices: m.indices.clone(),
                    }
                })
                .collect::<Vec<_>>();
            (parts, "gltf→obj（becf-assets/import::gltf 文本）".to_string())
        }
        "fbx" => {
            let meshes = becf_assets::import::fbx::load_fbx(&bytes)
                .map_err(|e| format!("FBX 解析失败：{e}"))?;
            let parts = meshes
                .into_iter()
                .filter(|m| !m.indices.is_empty())
                .map(|m| Part {
                    name: m.name,
                    material: m.material,
                    color: [0.72, 0.72, 0.72],
                    positions: m.positions,
                    normals: m.normals,
                    indices: m.indices,
                })
                .collect::<Vec<_>>();
            (parts, "fbx→obj（becf-assets/import::fbx）".to_string())
        }
        _ => unreachable!(),
    };
    if parts.is_empty() {
        return Err(if ext == "obj" {
            "OBJ 没有任何可绘制三角面（未发现有效 f 面，或所有面均无效），已拒绝导入".to_string()
        } else {
            "源模型没有任何可绘制三角面（解析结果为空）".to_string()
        });
    }

    // FBX 骨骼/蒙皮/动画诊断摘要（sidecar）。
    // 注意：这是“导入期统计 + 权重已在 becf-assets 解码”的证据，**还不是**
    // .level 里的 skin/<id>(SKN1)/anim/<id>/<clip>(ANM1) 落盘；后者需要把
    // 局部 TRS/IBM 与 CpuMesh.skins 经 rig 编码写入关卡（见阶段二缺口清单）。
    if ext == "fbx" {
        match becf_assets::import::fbx::load_fbx_skin_summary(&bytes) {
            Ok(s) => {
                let mut geom_json = String::from("[");
                for (i, g) in s.geometries.iter().enumerate() {
                    if i > 0 {
                        geom_json.push(',');
                    }
                    let safe_name: String = g
                        .name
                        .chars()
                        .map(|c| if (c as u32) < 0x20 { '?' } else { c })
                        .collect();
                    geom_json.push_str(&format!(
                        r#"{{"geometry_id":{},"name":"{}","control_vertices":{},"clusters":{},"weighted_controls":{}}}"#,
                        g.geometry_id,
                        json_escape(&safe_name),
                        g.control_vertices,
                        g.clusters,
                        g.weighted_controls
                    ));
                }
                geom_json.push(']');
                let doc = format!(
                    r#"{{"schema":"becf.fbx-skin-summary/v1","asset_id":"{}","bone_count":{},"skinned_geometry_count":{},"cluster_count":{},"animation_stack_count":{},"geometries":{},"note":"诊断摘要；权重已在 becf-assets CpuMesh.skins 解码，SKN1/ANM1 落 .level 尚未接线"}}"#,
                    json_escape(&id),
                    s.bone_count,
                    s.skinned_geometry_count,
                    s.cluster_count,
                    s.animation_stack_count,
                    geom_json
                );
                let _ = write_atomic(
                    &dir.join(format!("{id}.skin.json")),
                    doc.as_bytes(),
                );
                eprintln!(
                    "[import] FBX skin: bones={} skinned_geom={} clusters={} clips={}",
                    s.bone_count,
                    s.skinned_geometry_count,
                    s.cluster_count,
                    s.animation_stack_count
                );
            }
            Err(e) => eprintln!("[import] FBX skin summary unavailable: {e}"),
        }
    }

    // 1c) 导入设置（Unity 语义）：只有非默认设置才动顶点。
    //  - 默认设置 + OBJ 源 → 完全走字节直通，保证"静止对象"重导后字节幂等；
    //  - 缩放（scale_factor × global_scale）/ up_axis / forward_axis → 顶点与法线一起变换；
    //  - import_materials=false → 全部 part 落到 default 灰。
    let settings = req.settings.clone();
    let geometry_untouched = settings.is_default();
    if !geometry_untouched {
        for p in parts.iter_mut() {
            for i in 0..p.positions.len() {
                let n = p.normals.get(i).copied().unwrap_or([0.0, 1.0, 0.0]);
                let (pp, nn) = settings.transform(p.positions[i], n);
                p.positions[i] = pp;
                if i < p.normals.len() {
                    p.normals[i] = nn;
                }
            }
        }
    }
    if !settings.import_materials {
        for p in parts.iter_mut() {
            p.material = "default".to_string();
            p.color = [0.69, 0.69, 0.36];
        }
    }

    let obj_name = format!("{id}.obj");
    let mtl_name = format!("{id}.mtl");
    if ext == "obj" && geometry_untouched && req.source == dir.join(&obj_name) {
        // 重导：源就是上一次写出的渲染 OBJ。**原样落盘**，保证字节幂等
        // （否则"解析→重写"会让 OBJ/MTL 每导一次就变一次，sha/guid 永远不稳定）。
        // 什么都不用写——文件已经在那儿，内容就是 bytes。
        if !dir.join(&mtl_name).is_file() {
            if let Some(t) = read_sibling_mtl(&req.source) {
                write_atomic(&dir.join(&mtl_name), t.as_bytes())?;
            }
        }
    } else if ext == "obj" && geometry_untouched {
        // OBJ 直通：源文件就是可渲染网格，原样拷成 `<id>.obj`（不改顶点/材质名），
        // 只把 `mtllib` 行改指向项目内的 `<id>.mtl`，并拷同目录 `.mtl` 进来。
        // 颜色由渲染期 `load_obj` 读 MTL 的 `Kd`；除 mtllib 行外字节保持不变 → 重导幂等。
        let text = String::from_utf8_lossy(&bytes).to_string();
        let mut out = String::with_capacity(text.len() + 64);
        let mut had_mtllib = false;
        for line in text.lines() {
            if line.trim_start().to_ascii_lowercase().starts_with("mtllib") {
                out.push_str(&format!("mtllib {mtl_name}\n"));
                had_mtllib = true;
            } else {
                out.push_str(line);
                out.push('\n');
            }
        }
        if !had_mtllib {
            out = format!("mtllib {mtl_name}\n{out}");
        }
        write_atomic(&dir.join(&obj_name), out.as_bytes())?;
        match read_sibling_mtl(&req.source) {
            Some(t) => write_atomic(&dir.join(&mtl_name), t.as_bytes())?,
            // 源旁边没有 .mtl：**保留**目录里已存在的 <id>.mtl（颜色是我们上次导入时写的，
            // 不要因为一次 reimport 把材质删掉，那会静默丢颜色）。
            None => {}
        }
    } else {
        write_obj(&dir.join(&obj_name), &dir.join(&mtl_name), &parts)?;
    }

    let tris: usize = parts.iter().map(|p| p.indices.len() / 3).sum();
    let verts: usize = parts.iter().map(|p| p.positions.len()).sum();
    let imported_at = now_stamp();

    // 旧清单（v2 或 v1 都能读）：guid / settings / test_only / display_name 的继承来源。
    let old_j = old.as_deref().and_then(crate::editor_assetdb::parse_json);
    // guid 优先级：显式 override（reimport） > 旧清单里的 guid > 按内容派生。
    let old_guid = old_j
        .as_ref()
        .and_then(|v| v.get("guid"))
        .and_then(|g| g.as_str())
        .map(|s| s.to_string())
        .filter(|g| !g.is_empty());
    let guid = guid_override
        .clone()
        .or(old_guid)
        .unwrap_or_else(|| asset_guid(&id, &sha));

    let mut settings = req.settings.clone();
    let mut test_only = req.test_only;
    let mut display_name = req.display_name.trim().to_string();
    if let Some(v) = old_j.as_ref() {
        if settings.is_default() {
            settings = ImportSettings::from_manifest(v);
        }
        if !test_only {
            test_only = v.get("test_only").and_then(|b| b.as_bool()).unwrap_or(false);
        }
        if display_name.is_empty() {
            if let Some(d) = v.get("display_name").and_then(|d| d.as_str()) {
                display_name = d.to_string();
            }
        }
    }
    if display_name.is_empty() {
        display_name = req
            .source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&id)
            .to_string();
    }
    // 「原始文件名」只在源就是本次导入的外部文件时更新；reimport 时源是上次的工程内副本，
    // 保留首次导入时记下的外部原名。
    let src_is_external = req.source != dir.join(&src_name);
    let source_name = if src_is_external {
        req.source
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string()
    } else {
        old_j
            .as_ref()
            .and_then(|v| v.get("source"))
            .and_then(|s| s.get("original_name"))
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(|| src_name.clone())
    };

    let has_mtl = dir.join(&mtl_name).is_file();
    let obj_rel = format!("assets/models/{id}/{obj_name}");
    let mtl_rel = if has_mtl {
        format!("assets/models/{id}/{mtl_name}")
    } else {
        String::new()
    };
    let source_rel = format!("assets/models/{id}/{src_name}");
    let bounds = parts_bounds(&parts);
    let parts_detail = part_infos(&parts);
    let materials = collect_materials(&parts);
    let mut dependencies = vec![
        DepInfo {
            kind: "source".to_string(),
            path: source_rel.clone(),
            note: format!("导入源（{}，只读副本）", ext.to_ascii_uppercase()),
        },
        DepInfo {
            kind: "render_obj".to_string(),
            path: obj_rel.clone(),
            note: "渲染网格（宿主 load_obj 直读）".to_string(),
        },
    ];
    if has_mtl {
        dependencies.push(DepInfo {
            kind: "mtl".to_string(),
            path: mtl_rel.clone(),
            note: "材质色 Kd".to_string(),
        });
    }
    if settings.import_textures {
        dependencies.push(DepInfo {
            kind: "texture".to_string(),
            path: String::new(),
            note: "GAP：引擎只吃材质色/顶点色，OBJ/MTL 内的贴图引用暂不采集不烘焙".to_string(),
        });
    }
    // glTF 外部图片缺失/解码失败、贴图未烘焙等缺口（解析阶段收集）。
    for note in gltf_texture_notes {
        dependencies.push(DepInfo {
            kind: "texture".to_string(),
            path: String::new(),
            note,
        });
    }

    let rec = ImportRecord {
        asset_id: id.clone(),
        guid: guid.clone(),
        display_name,
        dir_rel: format!("assets/models/{id}"),
        obj_rel,
        mtl_rel,
        source_rel,
        source_name,
        source_format: ext.clone(),
        source_sha256: sha.clone(),
        source_bytes: bytes.len() as u64,
        tris,
        verts,
        parts: parts.len(),
        parts_detail,
        materials,
        dependencies,
        bounds,
        settings: settings.clone(),
        audio: None,
        audio_settings: AudioSettings::default(),
        test_only,
        converter: converter.clone(),
        imported_at: imported_at.clone(),
        manifest_rel: format!("assets/models/{id}/asset.json"),
        unchanged: false,
    };

    // 3) asset.json v2（`becf.asset/v2`，所有路径都是项目相对正斜杠路径）。
    //    清单**最后**原子落盘：清单在，产物就一定齐。
    let manifest_json = manifest_v2(&rec);
    write_atomic(&manifest, manifest_json.as_bytes())?;
    let _ = (sha, imported_at, converter);

    crate::runlog::asset(
        &rec.guid,
        &rec.asset_id,
        &rec.dir_rel,
        &rec.obj_rel,
        &rec.source_rel,
        &rec.source_sha256,
        rec.source_bytes,
        rec.tris,
        rec.verts,
        rec.parts,
        &rec.source_format,
        &rec.converter,
    );
    Ok(rec)
}

/// 导入音频资产（`kind=audio`）：WAV PCM / Ogg Vorbis / Ogg Opus。
///
/// 与模型同一套 v2 契约：目录 `assets/audio/<id>/`、`asset.json` 原子落盘、
/// guid 首导生成且 **reimport 沿用**、`source.sha256` 表达内容变化。
pub fn import_audio(req: &ImportRequest) -> Result<ImportRecord, String> {
    import_audio_inner(req, None)
}

fn import_audio_inner(req: &ImportRequest, guid_override: Option<String>) -> Result<ImportRecord, String> {
    let id = sanitize_id(&req.asset_id);
    if id.is_empty() {
        return Err("asset_id 为空或全是非法字符（允许 A-Z a-z 0-9 _ -）".into());
    }
    if !req.source.is_file() {
        return Err(format!("源音频不存在：{}", req.source.display()));
    }
    let ext = req
        .source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !AUDIO_EXTS.contains(&ext.as_str()) {
        return Err(format!(
            "不支持的音频格式 .{ext}（只支持 wav / ogg / opus / oga）：{}",
            req.source.display()
        ));
    }
    let bytes = std::fs::read(&req.source)
        .map_err(|e| format!("读源音频失败 {}：{e}", req.source.display()))?;
    let sha = sha256_hex(&bytes);

    let dir = req.project.join("assets").join("audio").join(&id);
    let manifest = dir.join("asset.json");
    let old = if manifest.is_file() {
        read_manifest_json(&manifest)
    } else {
        None
    };
    if manifest.exists() && !req.overwrite {
        return Err(format!(
            "音频资产已存在：{}（要覆盖请传 overwrite=true）",
            manifest.display()
        ));
    }

    // 源未变 + 已是 v2 音频清单 + 源副本在 → 一条文件都不重写（reimport 幂等）。
    if req.overwrite {
        if let Some(old_text) = old.as_deref() {
            if let Some(v) = crate::editor_assetdb::parse_json(old_text) {
                let schema = v.get("schema").and_then(|x| x.as_str()).unwrap_or_default();
                let kind = v.get("kind").and_then(|x| x.as_str()).unwrap_or("model");
                let old_sha = v
                    .get("source")
                    .and_then(|s| s.get("sha256"))
                    .and_then(|x| x.as_str())
                    .unwrap_or_default();
                if schema == "becf.asset/v2"
                    && kind == "audio"
                    && old_sha == sha
                    && dir.join(format!("{id}.{ext}")).is_file()
                {
                    return Ok(record_from_manifest(&id, &v));
                }
            }
        }
    }

    std::fs::create_dir_all(&dir).map_err(|e| format!("创建音频资产目录失败 {}：{e}", dir.display()))?;

    // 解码校验：导入即解码，坏文件当场失败（不静默成空音频）。
    let clip = crate::audio::decode_bytes(&bytes).map_err(|e| {
        format!(
            "音频解码失败（导入即失败，不静默）：{}：{e}",
            req.source.display()
        )
    })?;
    if clip.channels == 0 || clip.sample_rate == 0 {
        return Err(format!(
            "音频头无效（channels={} sample_rate={}）：{}",
            clip.channels,
            clip.sample_rate,
            req.source.display()
        ));
    }
    let wav = wav_fmt(&bytes);
    let is_ogg = bytes.len() >= 4 && &bytes[0..4] == b"OggS";
    let codec = if is_ogg {
        if find_subslice(&bytes, b"OpusHead").is_some() {
            "opus".to_string()
        } else {
            "vorbis".to_string()
        }
    } else {
        match wav.map(|w| (w.0, w.3)) {
            Some((1, 8)) => "pcm_u8".to_string(),
            Some((3, 32)) => "pcm_f32le".to_string(),
            Some((_, 16)) => "pcm_s16le".to_string(),
            Some((1, b)) => format!("pcm_s{b}le"),
            _ => "pcm".to_string(),
        }
    };
    let frames = clip.frames as u64;
    let info = AudioInfo {
        codec,
        channels: clip.channels,
        sample_rate: clip.sample_rate,
        bits: if is_ogg { 0 } else { wav.map(|w| w.3).unwrap_or(0) },
        frames,
        duration_ms: ((frames as f64) * 1000.0 / (clip.sample_rate as f64)).round() as u32,
    };

    // 源文件进项目（原子写）。
    let src_name = format!("{id}.{ext}");
    write_atomic(&dir.join(&src_name), &bytes)?;

    let old_v = old
        .as_deref()
        .and_then(|t| crate::editor_assetdb::parse_json(t));
    let old_str = |path: &[&str]| -> String {
        let mut cur = old_v.as_ref();
        for k in path {
            cur = cur.and_then(|v| v.get(k));
        }
        cur.and_then(|x| x.as_str()).unwrap_or_default().to_string()
    };
    let guid = guid_override
        .filter(|g| !g.is_empty())
        .or_else(|| {
            let g = old_str(&["guid"]);
            if g.is_empty() {
                None
            } else {
                Some(g)
            }
        })
        .unwrap_or_else(|| asset_guid(&id, &sha));
    let display_name = if !req.display_name.trim().is_empty() {
        req.display_name.trim().to_string()
    } else {
        let old_name = old_str(&["display_name"]);
        if !old_name.is_empty() {
            old_name
        } else {
            req.source
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(&src_name)
                .to_string()
        }
    };
    let settings = if req.overwrite {
        match old_v.as_ref() {
            Some(v) => AudioSettings::from_manifest(v),
            None => req.audio_settings.clone(),
        }
    } else {
        req.audio_settings.clone()
    };
    let source_name = req
        .source
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&src_name)
        .to_string();

    let rec = ImportRecord {
        asset_id: id.clone(),
        guid,
        display_name,
        dir_rel: format!("assets/audio/{id}"),
        obj_rel: String::new(),
        mtl_rel: String::new(),
        source_rel: format!("assets/audio/{id}/{src_name}"),
        source_name,
        source_format: ext.clone(),
        source_sha256: sha,
        source_bytes: bytes.len() as u64,
        tris: 0,
        verts: 0,
        parts: 0,
        parts_detail: Vec::new(),
        materials: Vec::new(),
        dependencies: vec![DepInfo {
            kind: "source".to_string(),
            path: format!("assets/audio/{id}/{src_name}"),
            note: String::new(),
        }],
        bounds: Bounds3::default(),
        settings: ImportSettings::default(),
        audio: Some(info),
        audio_settings: settings,
        test_only: req.test_only,
        converter: String::new(),
        imported_at: now_stamp(),
        manifest_rel: format!("assets/audio/{id}/asset.json"),
        unchanged: false,
    };
    // 清单最后原子落盘（前面任何一步失败都不会留下“半份资产”）。
    write_atomic(&manifest, manifest_v2_audio(&rec).as_bytes())?;
    Ok(rec)
}

/// WAV `fmt ` 块：(format_tag, channels, sample_rate, bits)。非 WAV 返回 None。
fn wav_fmt(bytes: &[u8]) -> Option<(u16, u16, u32, u16)> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return None;
    }
    let mut pos = 12usize;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().ok()?) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= bytes.len() {
            let format = u16::from_le_bytes(bytes[body..body + 2].try_into().ok()?);
            let channels = u16::from_le_bytes(bytes[body + 2..body + 4].try_into().ok()?);
            let rate = u32::from_le_bytes(bytes[body + 4..body + 8].try_into().ok()?);
            let bits = u16::from_le_bytes(bytes[body + 14..body + 16].try_into().ok()?);
            return Some((format, channels, rate, bits));
        }
        pos = body.saturating_add(size).saturating_add(size & 1);
    }
    None
}

fn find_subslice(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 场景里的 `AudioSource.clip` 解析：绝对路径 / 项目相对路径 / 裸 `asset_id` 三种都接受。
///
/// 裸 `asset_id` 走 `assets/audio/<id>/asset.json` 的 `source.file`（v2 音频资产）。
pub fn resolve_audio_clip(project: &Path, clip: &str) -> Result<PathBuf, String> {
    let c = clip.trim();
    if c.is_empty() {
        return Err("AudioSource.clip 为空".to_string());
    }
    let p = Path::new(c);
    if p.is_absolute() {
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
        return Err(format!("音频 clip 不存在：{c}"));
    }
    if c.contains('/') || c.contains('\\') {
        let abs = project.join(c.replace('/', "\\"));
        if abs.is_file() {
            return Ok(abs);
        }
        return Err(format!("音频 clip 不存在：{c}（相对项目根）"));
    }
    // 裸 asset_id：查音频资产的 v2 清单。
    let id = sanitize_id(c);
    let m = asset_manifest(project, &id)
        .ok_or_else(|| format!("音频 clip 既不是文件也不是 known asset_id：{c}"))?;
    if m.source_rel.is_empty() {
        return Err(format!("音频资产 {id} 的 asset.json 没记录 source.file"));
    }
    let abs = project.join(m.source_rel.replace('/', "\\"));
    if abs.is_file() {
        Ok(abs)
    } else {
        Err(format!("音频资产 {id} 的源文件缺失：{}", m.source_rel))
    }
}


///
/// 形如 `3f0c9a52-1b42-4c7e-9a51-6c8f0d2b7e11`；`asset_id` 改名或换源都会变，
/// 因此它标识"这份内容",而不是"这个路径"。
/// 资产 guid：由 `asset_id + 源 sha256` 派生（确定性、无需随机数、重导不变）。
///
/// 形如 `3f0c9a52-1b42-4c7e-9a51-6c8f0d2b7e11`；`asset_id` 改名或换源都会变，
/// 因此它标识"这份内容",而不是"这个路径"。
pub fn asset_guid(asset_id: &str, sha256: &str) -> String {
    let seed = format!("becf.asset/v1:{asset_id}:{sha256}");
    let h = sha256_hex(seed.as_bytes());
    let b = |i: usize| u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).unwrap_or(0);
    let mut bytes = [0u8; 16];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = b(i);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40; // version 4
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // variant
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

/// 读 `asset.json`（v2 优先，v1 兼容）取已存在资产的 guid / 源 / 元数据（实例化、重导、面板用）。
pub fn asset_manifest(project: &Path, asset_id: &str) -> Option<AssetManifest> {
    let id = sanitize_id(asset_id);
    let mut p = project.join("assets/models").join(&id).join("asset.json");
    if !p.is_file() {
        p = project.join("assets/audio").join(&id).join("asset.json");
    }
    let text = std::fs::read_to_string(p).ok()?;
    let v = crate::editor_assetdb::parse_json(&text)?;
    Some(manifest_from_json(&id, &v))
}

/// 把 `asset.json`（v2 / 引擎 v1 / PowerShell 管线的 legacy v1）解析成 `AssetManifest`。
pub fn manifest_from_json(id: &str, v: &crate::editor_assetdb::J) -> AssetManifest {
    let s = |a: Option<&crate::editor_assetdb::J>| a.and_then(|x| x.as_str()).unwrap_or_default().to_string();
    let n = |a: Option<&crate::editor_assetdb::J>| a.and_then(|x| x.as_f64()).unwrap_or(0.0) as u64;
    let source = v.get("source");
    let mesh = v.get("mesh");
    let files = v.get("files");
    let root = s(v.get("root"));
    let join_root = |rel: &str| -> String {
        if rel.is_empty() || root.is_empty() {
            rel.to_string()
        } else if rel.starts_with("assets/") {
            rel.to_string()
        } else {
            format!("{root}/{rel}")
        }
    };
    let sha = s(source.and_then(|x| x.get("sha256")));
    // 源文件：v2/v1 引擎写 `source.file`；PS 管线 legacy 写 `source.path`（相对资产 root）。
    let src_file = s(source.and_then(|x| x.get("file")));
    let source_rel = if !src_file.is_empty() {
        src_file
    } else {
        join_root(&s(source.and_then(|x| x.get("path"))))
    };
    // 渲染网格/材质：v2/v1 引擎写 `mesh.obj|mtl`；legacy 写 `files.obj|mtl`。
    let obj_rel = {
        let m = s(mesh.and_then(|x| x.get("obj")));
        if m.is_empty() {
            join_root(&s(files.and_then(|x| x.get("obj"))))
        } else {
            m
        }
    };
    let mtl_rel = {
        let m = s(mesh.and_then(|x| x.get("mtl")));
        if m.is_empty() {
            join_root(&s(files.and_then(|x| x.get("mtl"))))
        } else {
            m
        }
    };
    let parts = mesh
        .and_then(|m| m.get("part_count"))
        .or_else(|| mesh.and_then(|m| m.get("parts")))
        .and_then(|x| x.as_f64())
        .unwrap_or(0.0) as usize;
    let kind = {
        let k = s(v.get("kind"));
        if k.is_empty() {
            "model".to_string()
        } else {
            k
        }
    };
    let audio = {
        let a = v.get("audio");
        AudioInfo {
            codec: s(a.and_then(|x| x.get("codec"))),
            channels: a
                .and_then(|x| x.get("channels"))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0) as u16,
            sample_rate: a
                .and_then(|x| x.get("sample_rate"))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0) as u32,
            bits: a
                .and_then(|x| x.get("bits"))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0) as u16,
            frames: a
                .and_then(|x| x.get("frames"))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0) as u64,
            duration_ms: a
                .and_then(|x| x.get("duration_ms"))
                .and_then(|x| x.as_f64())
                .unwrap_or(0.0) as u32,
        }
    };
    AssetManifest {
        asset_id: id.to_string(),
        guid: v
            .get("guid")
            .and_then(|g| g.as_str())
            .map(|s| s.to_string())
            .filter(|g| !g.is_empty())
            .unwrap_or_else(|| asset_guid(id, &sha)),
        display_name: s(v.get("display_name")),
        schema: s(v.get("schema")),
        dir_rel: if kind == "audio" {
            format!("assets/audio/{id}")
        } else {
            format!("assets/models/{id}")
        },
        kind,
        audio,
        source_rel,
        source_original_name: {
            let a = s(source.and_then(|x| x.get("original_name")));
            if a.is_empty() {
                s(source.and_then(|x| x.get("name")))
            } else {
                a
            }
        },
        source_format: {
            let f = s(source.and_then(|x| x.get("format")));
            if !f.is_empty() {
                f
            } else {
                let name = s(source.and_then(|x| x.get("name")));
                name.rsplit('.').next().unwrap_or_default().to_ascii_lowercase()
            }
        },
        sha256: sha,
        source_bytes: n(source.and_then(|x| x.get("bytes"))),
        obj_rel,
        mtl_rel,
        tris: mesh
            .and_then(|m| m.get("tris"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as usize,
        verts: mesh
            .and_then(|m| m.get("verts"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0) as usize,
        parts,
        bounds: bounds_from_json(mesh.and_then(|m| m.get("bounds"))),
        settings: ImportSettings::from_manifest(v),
        test_only: v.get("test_only").and_then(|b| b.as_bool()).unwrap_or(false),
        converter: s(v.get("converter")),
        imported_at: s(v.get("imported_at")),
    }
}

fn vec3_from_json(v: Option<&crate::editor_assetdb::J>) -> [f32; 3] {
    let mut out = [0.0f32; 3];
    if let Some(arr) = v.and_then(|a| a.as_arr()) {
        for (i, slot) in out.iter_mut().enumerate() {
            *slot = arr.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0) as f32;
        }
    }
    out
}

fn bounds_from_json(v: Option<&crate::editor_assetdb::J>) -> Bounds3 {
    Bounds3 {
        min: vec3_from_json(v.and_then(|b| b.get("min"))),
        max: vec3_from_json(v.and_then(|b| b.get("max"))),
    }
}

/// `asset.json` 的读出结构（不引入 serde：格式是我们自己写的，键名固定）。
#[derive(Clone, Debug, Default)]
pub struct AssetManifest {
    pub asset_id: String,
    pub guid: String,
    pub display_name: String,
    /// `becf.asset/v2` / `becf.asset/v1`。
    pub schema: String,
    /// `model`（默认）/ `audio`。
    pub kind: String,
    /// 资产目录（项目相对）：`assets/models/<id>` 或 `assets/audio/<id>`。
    pub dir_rel: String,
    /// 音频元数据（`kind=audio` 时有值）。
    pub audio: AudioInfo,
    /// 源文件（项目相对）：`assets/models/<id>/<id>.<ext>`。
    pub source_rel: String,
    pub source_original_name: String,
    pub source_format: String,
    pub sha256: String,
    pub source_bytes: u64,
    pub obj_rel: String,
    pub mtl_rel: String,
    pub tris: usize,
    pub verts: usize,
    pub parts: usize,
    pub bounds: Bounds3,
    pub settings: ImportSettings,
    pub test_only: bool,
    pub converter: String,
    pub imported_at: String,
}

impl AssetManifest {
    /// 资产 guid 是否来自 v2 清单（v1 是现场派生的）。
    pub fn is_v2(&self) -> bool {
        self.schema == "becf.asset/v2"
    }
}

/// 重导：按 `asset.json` 里记录的**项目内源副本**重新跑一遍导入（`overwrite = true`）。
///
/// v2 语义：**guid 永远不变**（沿用旧清单的 guid）；源内容变了只更新 `source.sha256`。
/// 源未变时一条文件都不重写（幂等）。失败时不覆盖任何产物（清单最后原子落盘）。
pub fn reimport(project: &Path, asset_id: &str) -> Result<ImportRecord, String> {
    let m = asset_manifest(project, asset_id)
        .ok_or_else(|| format!("资产不存在或 asset.json 缺失：{}", sanitize_id(asset_id)))?;
    if m.source_rel.is_empty() {
        return Err(format!("asset.json 未记录 source.file，无法重导：{}", m.asset_id));
    }
    let source = project.join(&m.source_rel);
    if !source.is_file() {
        return Err(format!("重导失败，源副本不存在：{}", m.source_rel));
    }
    eprintln!(
        "[reimport] asset={} kind={} guid_old={} src={} sha256_old={} schema={}",
        m.asset_id,
        m.kind,
        m.guid,
        m.source_rel,
        if m.sha256.is_empty() { "-" } else { &m.sha256[..16.min(m.sha256.len())] },
        if m.schema.is_empty() { "becf.asset/v1" } else { &m.schema },
    );
    let mut req = ImportRequest::new(project.to_path_buf(), source, m.asset_id.clone());
    req.overwrite = true;
    // 旧清单里的导入设置 / test_only / 显示名原样沿用（reimport 不改意图）。
    req.settings = m.settings.clone();
    req.test_only = m.test_only;
    req.display_name = m.display_name.clone();
    let rec = if m.kind == "audio" {
        import_audio_inner(&req, Some(m.guid.clone()))?
    } else {
        import_inner(&req, Some(m.guid.clone()))?
    };
    eprintln!(
        "[reimport] done asset={} guid_new={} sha256_new={} same_guid={} unchanged={}",
        rec.asset_id,
        rec.guid,
        &rec.source_sha256[..16.min(rec.source_sha256.len())],
        rec.guid == m.guid,
        rec.unchanged
    );
    Ok(rec)
}

/// 资产目录里是否已经有这个资产（编辑器拖放前查重）。
pub fn asset_exists(project: &Path, asset_id: &str) -> bool {
    let id = sanitize_id(asset_id);
    project.join("assets/models").join(&id).join("asset.json").is_file()
        || project.join("assets/audio").join(&id).join("asset.json").is_file()
}

/// 资产在项目里的 `.obj` 路径（不存在返回 None）。
pub fn asset_obj_path(project: &Path, asset_id: &str) -> Option<PathBuf> {
    let id = sanitize_id(asset_id);
    let p = project
        .join("assets/models")
        .join(&id)
        .join(format!("{id}.obj"));
    if p.is_file() {
        Some(p)
    } else {
        None
    }
}

/// 资产 id 归一：保留 `A-Za-z0-9_-`，其它字符替换为 `_`；连续下划线折叠。
pub fn sanitize_id(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

// ── 写 OBJ / MTL ────────────────────────────────────────────────────────

fn write_obj(obj_path: &Path, mtl_path: &Path, parts: &[Part]) -> Result<(), String> {
    let mut obj = String::new();
    let mut mtl = String::new();
    let obj_name = obj_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mesh.obj");
    let mtl_name = mtl_path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("mesh.mtl");
    let _ = writeln!(obj, "# becf imported model");
    let _ = writeln!(obj, "mtllib {mtl_name}");
    let mut base: u32 = 1;
    for (pi, part) in parts.iter().enumerate() {
        let mat = if part.material.trim().is_empty() {
            format!("part_{pi}")
        } else {
            sanitize_id(&part.material)
        };
        let mat = if mat.is_empty() {
            format!("part_{pi}")
        } else {
            mat
        };
        let _ = writeln!(obj, "o {}", sanitize_id(&part.name));
        let _ = writeln!(obj, "usemtl {mat}");
        let _ = writeln!(
            mtl,
            "newmtl {mat}\nKd {:.4} {:.4} {:.4}\nKa 0.0 0.0 0.0\nKs 0.05 0.05 0.05\nNs 20\n",
            part.color[0], part.color[1], part.color[2]
        );
        for p in &part.positions {
            let _ = writeln!(obj, "v {:.6} {:.6} {:.6}", p[0], p[1], p[2]);
        }
        let has_n = part.normals.len() == part.positions.len();
        if has_n {
            for n in &part.normals {
                let _ = writeln!(obj, "vn {:.6} {:.6} {:.6}", n[0], n[1], n[2]);
            }
        }
        for tri in part.indices.chunks(3) {
            if tri.len() < 3 {
                break;
            }
            if has_n {
                let _ = writeln!(
                    obj,
                    "f {}//{} {}//{} {}//{}",
                    base + tri[0],
                    base + tri[0],
                    base + tri[1],
                    base + tri[1],
                    base + tri[2],
                    base + tri[2]
                );
            } else {
                let _ = writeln!(
                    obj,
                    "f {} {} {}",
                    base + tri[0],
                    base + tri[1],
                    base + tri[2]
                );
            }
        }
        base += part.positions.len() as u32;
    }
    std::fs::write(obj_path, obj).map_err(|e| format!("写 OBJ 失败 {}：{e}", obj_path.display()))?;
    std::fs::write(mtl_path, mtl)
        .map_err(|e| format!("写 MTL 失败 {}：{e}", mtl_path.display()))?;
    Ok(())
}

fn read_sibling_mtl(obj: &Path) -> Option<String> {
    let p = obj.with_extension("mtl");
    std::fs::read_to_string(p).ok()
}

/// 把 glTF URI 转成本地相对路径：去掉 query/fragment，做最小 percent-decode。
/// `data:` URI 由调用方先行排除（不会进到文件读取）。
fn decode_gltf_uri(uri: &str) -> String {
    let no_query = uri.split(['#', '?']).next().unwrap_or(uri);
    let bytes = no_query.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mtl_colors(text: &str) -> std::collections::HashMap<String, [f32; 3]> {
    let mut out = std::collections::HashMap::new();
    let mut cur = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("newmtl ") {
            cur = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("Kd ") {
            let mut it = rest.split_whitespace();
            if let (Some(r), Some(g), Some(b)) = (it.next(), it.next(), it.next()) {
                if let (Ok(r), Ok(g), Ok(b)) =
                    (r.parse::<f32>(), g.parse::<f32>(), b.parse::<f32>())
                {
                    out.insert(cur.clone(), [r, g, b]);
                }
            }
        }
    }
    out
}

fn linear_to_srgb3(c: [f32; 4]) -> [f32; 3] {
    let f = |v: f32| {
        let v = v.clamp(0.0, 1.0);
        if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    };
    [f(c[0]), f(c[1]), f(c[2])]
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

pub fn now_stamp() -> String {
    // 与 runlog 的命名口径一致：本地时间 YYYYMMDDHHMMSS。
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let (y, mo, d, h, mi, s) = civil_from_unix_utc8(secs);
    format!("{y:04}{mo:02}{d:02}{h:02}{mi:02}{s:02}")
}

/// UTC+8 的民用时间（不引 chrono；与 runlog 的本地时间近似同口径）。
fn civil_from_unix_utc8(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let t = secs as i64 + 8 * 3600;
    let days = t.div_euclid(86_400);
    let rem = t.rem_euclid(86_400) as u32;
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Howard Hinnant 的 civil_from_days。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32, h, mi, s)
}

// ── SHA-256（自实现，避免为一次哈希引依赖） ────────────────────────────

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// 完整 SHA-256（返回小写十六进制）。
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for v in h {
        let _ = write!(out, "{v:08x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sanitize_keeps_ascii_and_folds_rest() {
        assert_eq!(sanitize_id("unnamed_prop"), "unnamed_prop");
        assert_eq!(sanitize_id("未命名 模型"), "");
        assert_eq!(sanitize_id("a b/c.obj"), "a_b_c_obj");
    }

    #[test]
    fn guid_is_deterministic_and_content_bound() {
        let a = asset_guid("rock", "aa");
        assert_eq!(a, asset_guid("rock", "aa"), "同内容同 id 必须同 guid");
        assert_eq!(a.len(), 36, "UUID 形状 8-4-4-4-12");
        assert_eq!(&a[14..15], "4", "版本位固定 4");
        assert_ne!(a, asset_guid("rock", "bb"), "换源必须换 guid");
        assert_ne!(a, asset_guid("rock2", "aa"), "改 id 必须换 guid");
    }

    #[test]
    fn obj_import_then_reimport_is_idempotent() {
        let root = std::env::temp_dir().join(format!(
            "becf-import-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("cube.obj");
        std::fs::write(
            &src,
            "mtllib cube.mtl\no cube\nv 0 0 0\nv 1 0 0\nv 1 1 0\nf 1 2 3\n",
        )
        .unwrap();
        std::fs::write(src_dir.join("cube.mtl"), "newmtl m\nKd 0.8 0.2 0.2\n").unwrap();

        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();

        let first = import_model(&ImportRequest::new(
            project.clone(),
            src.clone(),
            "cube",
        ))
        .expect("首次导入");
        let obj_bytes = std::fs::read(project.join(&first.obj_rel)).unwrap();

        let again = reimport(&project, "cube").expect("第一次重导");
        assert_eq!(again.source_sha256, first.source_sha256, "重导不应改源哈希");
        assert_eq!(again.guid, first.guid, "重导 guid 必须稳定");
        assert_eq!(
            std::fs::read(project.join(&again.obj_rel)).unwrap(),
            obj_bytes,
            "OBJ 直通必须字节幂等"
        );

        let third = reimport(&project, "cube").expect("第二次重导");
        assert_eq!(third.guid, first.guid);
        assert_eq!(third.tris, 1);
        assert_eq!(third.parts, 1);

        let man = asset_manifest(&project, "cube").expect("asset.json 可读");
        assert_eq!(man.guid, first.guid);
        assert_eq!(man.source_rel, first.source_rel);
        assert_eq!(man.schema, "becf.asset/v2", "必须写 v2 清单");
        assert!(man.is_v2());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn v2_settings_scale_and_reimport_keeps_guid() {
        let root = std::env::temp_dir().join(format!("becf_v2set_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = src_dir.join("quad.obj");
        std::fs::write(&src, "v 0 0 0\nv 2 0 0\nv 2 2 0\nv 0 2 0\nf 1 2 3\nf 1 3 4\n").unwrap();
        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();

        let mut req = ImportRequest::new(project.clone(), src.clone(), "quad");
        req.settings.scale_factor = 2.0;
        req.settings.generate_colliders = "box".to_string();
        req.test_only = true;
        req.display_name = "四方块".to_string();
        let rec = import_model(&req).expect("带设置导入");
        assert_eq!(rec.bounds.size(), [4.0, 4.0, 0.0]);
        assert_eq!(rec.tris, 2);
        assert!(rec.test_only);

        let man = asset_manifest(&project, "quad").unwrap();
        assert_eq!(man.guid, rec.guid);
        assert_eq!(man.display_name, "四方块");
        assert!(man.test_only);
        assert!((man.settings.scale_factor - 2.0).abs() < 1e-6);
        assert_eq!(man.settings.generate_colliders, "box");
        assert_eq!(man.bounds.max, [4.0, 4.0, 0.0]);

        // 模拟"源被重出"：改源副本内容后 reimport，guid 必须不变、sha 必须变。
        let src_copy = project.join(&rec.source_rel);
        std::fs::write(&src_copy, "v 0 0 0\nv 3 0 0\nv 3 3 0\nf 1 2 3\n").unwrap();
        let again = reimport(&project, "quad").expect("重导成功");
        assert_eq!(again.guid, rec.guid, "reimport 必须保留 guid");
        assert_ne!(again.source_sha256, rec.source_sha256, "源变了 sha 要变");
        assert!(again.test_only, "reimport 沿用 test_only");
        let man2 = asset_manifest(&project, "quad").unwrap();
        assert!(man2.is_v2());
        assert_eq!(man2.bounds.size(), [6.0, 6.0, 0.0], "设置沿用（scale 2）");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 测试用 base64 编码（data: URI buffer）。
    fn b64_encode(input: &[u8]) -> String {
        const T: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(T[((n >> 18) & 63) as usize] as char);
            out.push(T[((n >> 12) & 63) as usize] as char);
            if chunk.len() >= 2 {
                out.push(T[((n >> 6) & 63) as usize] as char);
            } else {
                out.push('=');
            }
            if chunk.len() >= 3 {
                out.push(T[(n & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        out
    }

    /// 在 `dir` 下写一个最小三角形 `.gltf`（buffer 为 data: base64）。
    /// `red=true` 时材质 baseColorFactor=[1,0,0,1]。返回文件路径。
    fn write_minimal_gltf(dir: &Path, name: &str, red: bool) -> PathBuf {
        let mut bin = Vec::new();
        for p in [[0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for v in p {
                bin.extend_from_slice(&v.to_le_bytes());
            }
        }
        for i in [0u16, 1, 2] {
            bin.extend_from_slice(&i.to_le_bytes());
        }
        let b64 = b64_encode(&bin);
        let color_field = if red {
            r#","pbrMetallicRoughness":{"baseColorFactor":[1.0,0.0,0.0,1.0]}"#
        } else {
            ""
        };
        let json = format!(
            r#"{{
              "asset": {{"version":"2.0"}},
              "buffers": [{{"byteLength":{len},"uri":"data:application/octet-stream;base64,{b64}"}}],
              "bufferViews": [
                {{"buffer":0,"byteOffset":0,"byteLength":36}},
                {{"buffer":0,"byteOffset":36,"byteLength":6}}
              ],
              "accessors": [
                {{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3"}},
                {{"bufferView":1,"componentType":5123,"count":3,"type":"SCALAR"}}
              ],
              "materials": [{{"name":"red"{color}}}],
              "meshes": [{{"name":"tri","primitives":[{{
                "attributes":{{"POSITION":0}},"indices":1,"material":0,"mode":4
              }}]}}],
              "nodes": [{{"mesh":0}}],
              "scenes": [{{"nodes":[0]}}]
            }}"#,
            len = bin.len(),
            b64 = b64,
            color = color_field
        );
        let path = dir.join(name);
        std::fs::write(&path, json).unwrap();
        path
    }

    fn unique_test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "becf-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    #[test]
    fn gltf_import_produces_obj_and_manifest_format() {
        let root = unique_test_root("gltf-import");
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = write_minimal_gltf(&src_dir, "tri.gltf", true);
        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();

        let rec = import_model(&ImportRequest::new(project.clone(), src, "tri"))
            .expect("gltf 导入应成功");
        assert_eq!(rec.source_format, "gltf");
        assert_eq!(rec.tris, 1);
        assert_eq!(rec.parts, 1);
        assert_eq!(rec.obj_rel, "assets/models/tri/tri.obj");

        let obj_path = project.join(&rec.obj_rel);
        assert!(obj_path.is_file(), "OBJ 必须落盘：{}", obj_path.display());
        let obj = std::fs::read_to_string(&obj_path).unwrap();
        assert!(
            obj.lines().any(|l| l.trim_start().starts_with("f ")),
            "OBJ 必须含三角面"
        );

        let manifest = std::fs::read_to_string(
            project.join("assets/models/tri/asset.json"),
        )
        .unwrap();
        assert!(
            manifest.contains("\"format\": \"gltf\""),
            "asset.json source.format 必须是 gltf：{manifest}"
        );
        assert!(
            manifest.contains("\"obj\": \"assets/models/tri/tri.obj\""),
            "asset.json 必须记录 obj_rel：{manifest}"
        );
        assert!(
            manifest.contains("gltf→obj"),
            "converter 必须标注 gltf 文本转换：{manifest}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn gltf_red_base_color_lands_in_mtl_kd() {
        let root = unique_test_root("gltf-red");
        let src_dir = root.join("src");
        std::fs::create_dir_all(&src_dir).unwrap();
        let src = write_minimal_gltf(&src_dir, "red.gltf", true);
        let project = root.join("proj");
        std::fs::create_dir_all(&project).unwrap();

        let rec = import_model(&ImportRequest::new(project.clone(), src, "red"))
            .expect("红色 gltf 导入应成功");
        assert!(!rec.mtl_rel.is_empty(), "必须写出 MTL");
        let mtl = std::fs::read_to_string(project.join(&rec.mtl_rel)).unwrap();
        let kd_line = mtl
            .lines()
            .map(str::trim)
            .find(|l| l.starts_with("Kd "))
            .expect("MTL 必须有 Kd 行");
        let mut it = kd_line.split_whitespace().skip(1);
        let r: f32 = it.next().unwrap().parse().unwrap();
        let g: f32 = it.next().unwrap().parse().unwrap();
        let b: f32 = it.next().unwrap().parse().unwrap();
        assert!(r > 0.9, "红通道应接近 1，实际 Kd={kd_line}");
        assert!(g < 0.1, "绿通道应接近 0，实际 Kd={kd_line}");
        assert!(b < 0.1, "蓝通道应接近 0，实际 Kd={kd_line}");

        let _ = std::fs::remove_dir_all(&root);
    }
}

// ── v2 元数据与原子写 ────────────────────────────────────────────────────

/// 读旧清单原文（不存在 / 读失败 → None，不当作错误）。
fn read_manifest_json(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// 原子写：同目录 `.<name>.tmp` → rename 覆盖。失败只留 `.tmp`，不留半截文件。
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目录失败 {}：{e}", parent.display()))?;
    }
    let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("asset.bin");
    let tmp = path.with_file_name(format!(".{name}.tmp"));
    std::fs::write(&tmp, bytes).map_err(|e| format!("写临时文件失败 {}：{e}", tmp.display()))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("原子替换失败 {}：{e}", path.display())
    })
}

fn bounds_of(positions: &[[f32; 3]]) -> Option<([f32; 3], [f32; 3])> {
    let mut it = positions.iter().filter(|p| p.iter().all(|v| v.is_finite()));
    let first = *it.next()?;
    let mut min = first;
    let mut max = first;
    for p in it {
        for i in 0..3 {
            min[i] = min[i].min(p[i]);
            max[i] = max[i].max(p[i]);
        }
    }
    Some((min, max))
}

fn parts_bounds(parts: &[Part]) -> Bounds3 {
    let mut out: Option<([f32; 3], [f32; 3])> = None;
    for p in parts {
        if let Some((mn, mx)) = bounds_of(&p.positions) {
            out = Some(match out {
                None => (mn, mx),
                Some((amn, amx)) => (
                    [amn[0].min(mn[0]), amn[1].min(mn[1]), amn[2].min(mn[2])],
                    [amx[0].max(mx[0]), amx[1].max(mx[1]), amx[2].max(mx[2])],
                ),
            });
        }
    }
    match out {
        Some((min, max)) => Bounds3 { min, max },
        None => Bounds3::default(),
    }
}

fn part_infos(parts: &[Part]) -> Vec<PartInfo> {
    parts
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let b = bounds_of(&p.positions).unwrap_or(([0.0; 3], [0.0; 3]));
            PartInfo {
                index: i,
                name: p.name.clone(),
                material: p.material.clone(),
                tris: p.indices.len() / 3,
                verts: p.positions.len(),
                min: b.0,
                max: b.1,
            }
        })
        .collect()
}

/// 材质表：按 `(material, color)` 去重（同材质名的多 part 只记一条）。
fn collect_materials(parts: &[Part]) -> Vec<MatInfo> {
    let mut out: Vec<MatInfo> = Vec::new();
    for p in parts {
        let name = if p.material.trim().is_empty() {
            "default".to_string()
        } else {
            p.material.clone()
        };
        if out.iter().any(|m| m.name == name) {
            continue;
        }
        out.push(MatInfo {
            name,
            diffuse: [
                (p.color[0] * 1000.0).round() / 1000.0,
                (p.color[1] * 1000.0).round() / 1000.0,
                (p.color[2] * 1000.0).round() / 1000.0,
            ],
        });
    }
    out
}

fn fmt_v3(v: [f32; 3]) -> String {
    format!(
        "[{}, {}, {}]",
        fmt_f32(v[0]),
        fmt_f32(v[1]),
        fmt_f32(v[2])
    )
}

/// 写 `becf.asset/v2`（固定键序，便于 diff；键名与 UI/打包共用）。
fn manifest_v2(rec: &ImportRecord) -> String {
    let mut parts = String::new();
    for (i, p) in rec.parts_detail.iter().enumerate() {
        if i > 0 {
            parts.push_str(",\n");
        }
        parts.push_str(&format!(
            "    {{ \"index\": {}, \"name\": \"{}\", \"material\": \"{}\", \"tris\": {}, \"verts\": {}, \
             \"bounds\": {{ \"min\": {}, \"max\": {} }} }}",
            p.index,
            json_escape(&p.name),
            json_escape(&p.material),
            p.tris,
            p.verts,
            fmt_v3(p.min),
            fmt_v3(p.max)
        ));
    }
    let mut mats = String::new();
    for (i, m) in rec.materials.iter().enumerate() {
        if i > 0 {
            mats.push_str(",\n");
        }
        mats.push_str(&format!(
            "    {{ \"name\": \"{}\", \"diffuse\": {} }}",
            json_escape(&m.name),
            fmt_v3(m.diffuse)
        ));
    }
    let mut deps = String::new();
    for (i, d) in rec.dependencies.iter().enumerate() {
        if i > 0 {
            deps.push_str(",\n");
        }
        deps.push_str(&format!(
            "    {{ \"kind\": \"{}\", \"path\": \"{}\", \"note\": \"{}\" }}",
            json_escape(&d.kind),
            json_escape(&d.path),
            json_escape(&d.note)
        ));
    }
    let collider = if collider_kind(&rec.settings.generate_colliders) == "none" {
        "{ \"generate\": \"none\" }".to_string()
    } else {
        format!(
            "{{ \"generate\": \"{}\", \"size\": {} }}",
            collider_kind(&rec.settings.generate_colliders),
            fmt_v3(rec.bounds.size())
        )
    };
    format!(
        "{{\n  \"schema\": \"becf.asset/v2\",\n  \"guid\": \"{}\",\n  \"asset_id\": \"{}\",\n  \
         \"display_name\": \"{}\",\n  \"kind\": \"model\",\n  \"test_only\": {},\n  \
         \"source\": {{ \"file\": \"{}\", \"original_name\": \"{}\", \"format\": \"{}\", \"sha256\": \"{}\", \"bytes\": {} }},\n  \
         \"importer\": {{ \"name\": \"{}\", \"version\": \"becf-engine/asset_import/v2\", \"settings\": {} }},\n  \
         \"mesh\": {{\n    \"obj\": \"{}\",\n    \"mtl\": \"{}\",\n    \"tris\": {},\n    \"verts\": {},\n    \
         \"part_count\": {},\n    \"bounds\": {{ \"min\": {}, \"max\": {}, \"size\": {} }},\n    \"parts\": [\n{}\n    ]\n  }},\n  \
         \"materials\": [\n{}\n  ],\n  \"dependencies\": [\n{}\n  ],\n  \
         \"collider\": {},\n  \
         \"scene_ref\": {{ \"volume\": \"obj\", \"segment\": \"{}\" }},\n  \
         \"converter\": \"{}\",\n  \"imported_at\": \"{}\",\n  \"generator\": \"becf-engine/asset_import\"\n}}\n",
        rec.guid,
        rec.asset_id,
        json_escape(&rec.display_name),
        rec.test_only,
        rec.source_rel,
        json_escape(&rec.source_name),
        rec.source_format,
        rec.source_sha256,
        rec.source_bytes,
        rec.source_format,
        rec.settings.to_json(),
        rec.obj_rel,
        rec.mtl_rel,
        rec.tris,
        rec.verts,
        rec.parts,
        fmt_v3(rec.bounds.min),
        fmt_v3(rec.bounds.max),
        fmt_v3(rec.bounds.size()),
        parts,
        mats,
        deps,
        collider,
        rec.asset_id,
        if rec.converter.is_empty() {
            "obj 直通".to_string()
        } else {
            json_escape(&rec.converter)
        },
        rec.imported_at
    )
}

/// `kind=audio` 的 `asset.json`（v2）：字段与模型清单同构，`mesh` 换成 `audio`。
fn manifest_v2_audio(rec: &ImportRecord) -> String {
    let a = rec.audio.clone().unwrap_or_default();
    let mut deps = String::new();
    for (i, d) in rec.dependencies.iter().enumerate() {
        if i > 0 {
            deps.push_str(",\n");
        }
        deps.push_str(&format!(
            "    {{ \"kind\": \"{}\", \"path\": \"{}\", \"note\": \"{}\" }}",
            json_escape(&d.kind),
            json_escape(&d.path),
            json_escape(&d.note)
        ));
    }
    format!(
        "{{\n  \"schema\": \"becf.asset/v2\",\n  \"guid\": \"{}\",\n  \"asset_id\": \"{}\",\n  \
         \"display_name\": \"{}\",\n  \"kind\": \"audio\",\n  \"test_only\": {},\n  \
         \"source\": {{ \"file\": \"{}\", \"original_name\": \"{}\", \"format\": \"{}\", \"sha256\": \"{}\", \"bytes\": {} }},\n  \
         \"importer\": {{ \"name\": \"{}\", \"version\": \"becf-engine/asset_import/v2\", \"settings\": {} }},\n  \
         \"audio\": {{ \"codec\": \"{}\", \"channels\": {}, \"sample_rate\": {}, \"bits\": {}, \"frames\": {}, \"duration_ms\": {} }},\n  \
         \"dependencies\": [\n{}\n  ],\n  \
         \"scene_ref\": {{ \"volume\": \"audio\", \"segment\": \"{}\" }},\n  \
         \"imported_at\": \"{}\",\n  \"generator\": \"becf-engine/asset_import\"\n}}\n",
        rec.guid,
        rec.asset_id,
        json_escape(&rec.display_name),
        rec.test_only,
        rec.source_rel,
        json_escape(&rec.source_name),
        rec.source_format,
        rec.source_sha256,
        rec.source_bytes,
        rec.source_format,
        rec.audio_settings.to_json(),
        a.codec,
        a.channels,
        a.sample_rate,
        a.bits,
        a.frames,
        a.duration_ms,
        deps,
        rec.asset_id,
        rec.imported_at
    )
}

/// 由清单重建 `ImportRecord`（reimport 幂等快路径 + 面板读回共用）。
pub fn record_from_manifest(id: &str, v: &crate::editor_assetdb::J) -> ImportRecord {
    let m = manifest_from_json(id, v);
    let mut parts_detail = Vec::new();
    if let Some(arr) = v
        .get("mesh")
        .and_then(|x| x.get("parts"))
        .and_then(|x| x.as_arr())
    {
        for (i, p) in arr.iter().enumerate() {
            if p.get("index").is_some() || p.get("tris").is_some() {
                parts_detail.push(PartInfo {
                    index: p
                        .get("index")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(i as f64) as usize,
                    name: p.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    material: p
                        .get("material")
                        .and_then(|x| x.as_str())
                        .unwrap_or("")
                        .to_string(),
                    tris: p.get("tris").and_then(|x| x.as_f64()).unwrap_or(0.0) as usize,
                    verts: p.get("verts").and_then(|x| x.as_f64()).unwrap_or(0.0) as usize,
                    min: vec3_from_json(p.get("bounds").and_then(|b| b.get("min"))),
                    max: vec3_from_json(p.get("bounds").and_then(|b| b.get("max"))),
                });
            }
        }
    }
    let mut materials = Vec::new();
    if let Some(arr) = v.get("materials").and_then(|x| x.as_arr()) {
        for m2 in arr {
            if let Some(name) = m2.get("name").and_then(|x| x.as_str()) {
                materials.push(MatInfo {
                    name: name.to_string(),
                    diffuse: vec3_from_json(m2.get("diffuse")),
                });
            }
        }
    }
    let mut dependencies = Vec::new();
    if let Some(arr) = v.get("dependencies").and_then(|x| x.as_arr()) {
        for d in arr {
            if let Some(kind) = d.get("kind").and_then(|x| x.as_str()) {
                dependencies.push(DepInfo {
                    kind: kind.to_string(),
                    path: d.get("path").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                    note: d.get("note").and_then(|x| x.as_str()).unwrap_or("").to_string(),
                });
            }
        }
    }
    ImportRecord {
        asset_id: m.asset_id.clone(),
        guid: m.guid,
        display_name: if m.display_name.is_empty() {
            m.source_original_name.clone()
        } else {
            m.display_name
        },
        dir_rel: m.dir_rel.clone(),
        obj_rel: m.obj_rel,
        mtl_rel: m.mtl_rel,
        source_rel: m.source_rel,
        source_name: m.source_original_name,
        source_format: m.source_format,
        source_sha256: m.sha256,
        source_bytes: m.source_bytes,
        tris: m.tris,
        verts: m.verts,
        parts: m.parts,
        parts_detail,
        materials,
        dependencies,
        bounds: m.bounds,
        settings: m.settings,
        audio: if m.kind == "audio" { Some(m.audio) } else { None },
        audio_settings: crate::asset_import::AudioSettings::from_manifest(v),
        test_only: m.test_only,
        converter: m.converter,
        imported_at: m.imported_at,
        manifest_rel: format!("{}/asset.json", m.dir_rel),
        unchanged: true,
    }
}

#[cfg(test)]
mod asset_line_20261216_tests {
    use crate::component::KIND_ORDER;

    /// LOD 口径（2026-12-16 核实）：组件注册表没有任何 LOD/LevelOfDetail 条目，
    /// `MeshRef`（entity.rs）也没有距离/阈值字段；渲染侧 `editor_render::load_mesh`
    /// 只按 volume/segment 取单一网格，没有按相机距离切换。结论：**不支持网格 LOD**。
    /// 本测试把“注册表无 LOD”固化，防止以后误加一个只存不生效的字段。
    #[test]
    fn component_registry_has_no_lod_entry() {
        let lod = KIND_ORDER
            .iter()
            .map(|k| k.as_str())
            .find(|n| n.to_ascii_lowercase().contains("lod"));
        assert!(
            lod.is_none(),
            "当前不应存在 LOD 组件（若要支持，需同时补切换策略/阈值/渲染接线），实际：{lod:?}"
        );
    }

    /// 真实 `.bf` 模型（非临时立方体）能被资产层加载并给出三角/网格节点数。
    /// 路径来自仓库既有烘焙产物；文件缺失时跳过（不阻断无该资产的检出）。
    #[test]
    fn real_bf_volume_loads_triangle_and_node_counts() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(
            "../../docs/port/资产验收-20261211/bake/prop_chair.bf",
        );
        if !path.is_file() {
            eprintln!("[bf-probe] 跳过：缺少 {}", path.display());
            return;
        }
        let vol = becf_assets::runtime_model::load_runtime_volume("prop_chair", &path)
            .expect("真实 prop_chair.bf 应可加载");
        let joints = vol.rig.as_ref().map(|r| r.joints.len()).unwrap_or(0);
        eprintln!(
            "[bf-probe] file={} mesh_nodes={} tris={} verts={} joints={} clips={} textures={}",
            path.display(),
            vol.meshes.len(),
            vol.triangle_count,
            vol.vertex_count,
            joints,
            vol.clips.len(),
            vol.texture_count
        );
        assert!(vol.triangle_count > 0, "真实 bf 必须有三角面");
        assert!(!vol.meshes.is_empty(), "真实 bf 必须有网格节点");
    }
}
