//! G 线：诊断抓帧报告的数据模型、真实像素统计与零依赖 JSON 序列化。
//!
//! 本模块不认识 engine / dynworld / model_runtime。场景节点、脚本绑定和逐节点
//! 绘制信息由上层通过 [`NodeMeta`]、[`SceneDump`]、[`ScriptDump`] 注入；
//! 像素覆盖必须来自帧缓冲、写入者钩子或调用方提供的等价像素遍历。
//!
//! 设计约束：
//! - 默认渲染路径不调用本模块；只有显式 `--capture` / dump 时才构造报告。
//! - 无法取得的数字写 `None`（JSON `null`），并在 `limitations` 说明，禁止编造。
//! - JSON 字段名按 G 线需求固定，避免下游脚本按猜测解析。

use std::collections::BTreeMap;
use std::fmt::Write as _;

/// 报告 schema。
///
/// `/2`：`SceneNodeDump` 新增向后兼容的可选字段 `name/hierarchy_idx/dyn_id/clip/time`。
/// 旧消费方忽略未知字段即可；严格字段校验方需要按 `/2` 更新。
pub const REPORT_SCHEMA: &str = "becf-capture-report/2";
pub const DEFAULT_OVERLAP_TOP_N: usize = 5;

/// 场景中一个可绘制节点/网格的静态元数据。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NodeMeta {
    /// 段名/节点名。报告里的 `name`。
    pub name: String,
    /// 节点 id；像素写入者钩子使用下标或 id 映射。
    pub id: String,
    /// 实际提交三角数；取不到为 `None`。
    pub tris: Option<u64>,
    /// 主色 / 描边 / 加法 / 面部线条等渲染方式。
    pub pipeline: Option<String>,
    /// 混合方式，如 opaque / alpha / add。
    pub blend: Option<String>,
    /// 是否写深度。
    pub depth_write: Option<bool>,
    /// 贴图逻辑路径或段名。
    pub tex: Option<String>,
    /// 贴图是否缺失。
    pub tex_missing: Option<bool>,
    /// 顶点色/材质色，0xRRGGBB。
    pub tint: Option<u32>,
    /// C 线 NodeWriteTrace 使用的节点 id；与 `NodeWriteTrace.writer` 对齐。
    pub trace_id: Option<u32>,
}

/// `rendered[]` 的一项。所有覆盖统计均为真实像素遍历/钩子结果。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderedNode {
    pub name: String,
    pub tris: Option<u64>,
    pub pixels: Option<u64>,
    /// 屏幕包围盒 `[x0, y0, x1, y1]`，含端点语义由统计函数按像素格给出。
    pub bbox: Option<[i32; 4]>,
    /// 深度缓冲原始值范围。当前 CPU 光栅使用 inverse-w 风格深度，数值越大越近。
    pub depth_min: Option<f32>,
    pub depth_max: Option<f32>,
    pub pipeline: Option<String>,
    pub blend: Option<String>,
    pub depth_write: Option<bool>,
    pub tex: Option<String>,
    pub tex_missing: Option<bool>,
    pub tint: Option<u32>,
}

/// `not_rendered[]` 的一项。`reason` 只允许需求中列出的枚举值。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NotRenderedNode {
    pub name: String,
    /// unsupported_type | culled | occluded | alpha_zero | tex_missing | unknown
    pub reason: String,
    /// 触发判定的事实，例如“视锥外 3 个顶点”“alpha=0”“贴图段不存在”。
    pub evidence: String,
    /// 判据来源，例如 `dynworld.rs:973-1037`、`model_runtime.rs:1083`。
    pub source: String,
    pub bbox: Option<[i32; 4]>,
    pub depth_min: Option<f32>,
    pub depth_max: Option<f32>,
}

/// `errors` 对象。计数和段名必须来自真实运行期错误集合。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderErrors {
    pub tex_missing: Vec<String>,
    pub nan_vertices: Vec<String>,
    /// `w < 1e-4` 被投影丢弃的顶点数。
    pub w_dropped: u64,
    pub over_budget: Vec<String>,
}

/// `overlap[]` 的一项。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OverlapPair {
    pub a: String,
    pub b: String,
    /// 同一屏幕像素被两个节点写入/覆盖的像素数。
    pub pixels: Option<u64>,
    /// `pixels / (width * height)`；分母写入 `ratio_denominator`。
    pub ratio: Option<f64>,
    pub ratio_denominator: u64,
    /// 重叠写入像素 / A 节点最终覆盖像素；A 覆盖为 0 时为 null。
    pub ratio_a: Option<f64>,
    /// 重叠写入像素 / B 节点最终覆盖像素；B 覆盖为 0 时为 null。
    pub ratio_b: Option<f64>,
    /// 两侧深度区间 `[min, max]`；取不到为 `[null, null]`。
    pub depth_a: [Option<f32>; 2],
    pub depth_b: [Option<f32>; 2],
    /// 判定来源：逐像素 pair 计数、深度区间相交或未知。
    pub evidence: String,
}

/// `how[]` 的一个 pass。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PassHow {
    /// 主色 / 描边 / 加法 / 面部线条等。
    pub pass: String,
    pub pipeline: Option<String>,
    pub toon_kind: Option<String>,
    pub term_k: Option<f32>,
    pub outline_width: Option<f32>,
    /// 是否走 GPU 后端。
    pub gpu: Option<bool>,
    /// gl / vk / rust / cpp。
    pub backend: Option<String>,
    pub depth_write: Option<bool>,
    pub blend: Option<String>,
    pub notes: String,
    /// G16：本 pass 实际生效的抗锯齿档（off/msaa4/msaa8/ssaa2）。
    pub aa: Option<String>,
    /// G16：MSAA 实际采样数（SSAA/关闭为 0）。
    pub samples: Option<u32>,
    /// G16：3D 渲染比例（internal_scale / 超采样倍数），1.0=原生。
    pub render_scale: Option<f32>,
    /// G16：深度缓冲采样数（MSAA 时与 samples 相同；无 MSAA 为 1）。
    pub depth_samples: Option<u32>,
}

/// G16 渲染/抗锯齿能力的帧级报告（顶层 `render` 对象）。
///
/// 所有字段都来自 GPU 后端实际协商结果或引擎配置；取不到写 `None`（JSON null），
/// 禁止把“请求值”冒充“实际值”。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AaReport {
    /// 请求档（off/msaa4/msaa8/ssaa2）。
    pub requested: Option<String>,
    /// 实际生效档（驱动可能把 msaa8 降为 msaa4，或 MSAA 失败退 SSAA）。
    pub active: Option<String>,
    /// 实际颜色采样数（MSAA 时为 4/8；SSAA/关闭为 1 或 0）。
    pub samples: Option<u32>,
    /// 3D 渲染比例（≥1.0；超采样 1.5/2.0）。
    pub render_scale: Option<f32>,
    /// 深度缓冲采样数（MSAA 覆盖几何+深度+反向壳描边）。
    pub depth_samples: Option<u32>,
    /// 是否走 2× SSAA FBO 兜底（GPU 下采样，非 CPU）。
    pub ssaa: Option<bool>,
    /// 协商/降级说明（如“WGL_ARB_pixel_format 不可用，已退 SSAA”）。
    pub note: Option<String>,
}

/// `--dump-scene` 的节点项。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SceneNodeDump {
    pub id: String,
    /// 场景解析出的显示名；空名或 DynWorld 未绑定逻辑名时为 `None`。
    pub name: Option<String>,
    pub parent: Option<String>,
    /// `scene.nodes` 中的声明下标（0 起）；不是父子深度，也不是 DynWorld id-1。
    pub hierarchy_idx: Option<u32>,
    /// 场景节点绑定的 DynWorld 数值 id；DynWorld 行则为自身 id。
    pub dyn_id: Option<u32>,
    /// 实际渲染路径/几何类型，如 box/arc/lathe/extrude/mesh；不能只写“猜测”。
    pub kind: String,
    pub translation: [f32; 3],
    pub rotation: [f32; 4],
    pub scale: [f32; 3],
    /// 列主序 4x4 世界矩阵，共 16 个数。
    pub world: [f32; 16],
    pub aabb_min: [f32; 3],
    pub aabb_max: [f32; 3],
    /// 静态声明可见性或当前帧可见性；数据源未保留时为 `None`（JSON null），
    /// 不能把“没有隐藏字段”冒充成“本帧未被视锥/遮挡剔除”。
    pub visible: Option<bool>,
    /// `visible=null` 时的来源说明；有明确布尔值时为 `None`。
    pub visibility_source: Option<String>,
    /// 该节点/模型实例当前动画剪辑；没有实例级动画状态源时为 `None`。
    pub clip: Option<String>,
    /// 该节点/模型实例当前动画时间（秒）；没有实例级动画状态源时为 `None`。
    pub time: Option<f32>,
    pub mesh_names: Vec<String>,
    pub source: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SceneDump {
    pub schema: String,
    pub frame: u64,
    pub backend: String,
    pub camera: Option<[f32; 6]>,
    pub nodes: Vec<SceneNodeDump>,
    pub limitations: Vec<String>,
}

/// `--dump-scripts` 的已装载脚本。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadedScript {
    pub path: String,
    pub bytes: u64,
    pub backend: Option<String>,
    pub source: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CompileResult {
    pub path: String,
    /// ok | err
    pub status: String,
    pub error_code: Option<String>,
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub message: String,
    pub source: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BoundNode {
    pub node_id: String,
    pub node_name: String,
    pub script_path: String,
    pub event: String,
    pub binding_source: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackendCapability {
    pub name: String,
    pub granted: bool,
    pub evidence: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScriptDump {
    pub schema: String,
    pub loaded: Vec<LoadedScript>,
    pub compile: Vec<CompileResult>,
    pub bound_nodes: Vec<BoundNode>,
    pub backend_caps: Vec<BackendCapability>,
    pub limitations: Vec<String>,
}

/// 一帧的诊断报告。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RenderReport {
    pub schema: String,
    pub frame: u64,
    pub backend: String,
    /// `cpu_trace` / `gpu_readback` / `unavailable`。
    /// GPU/外部整帧回读无法恢复逐节点归属；此时即使有部分 CPU 写入计数也不能当完整归因。
    pub attribution_source: Option<String>,
    pub width: usize,
    pub height: usize,
    /// 本帧抓的是哪个视图：`scene`（编辑态相机）/ `game`（Play 视图）。
    /// `--capture-view both` 会写两份报告，用这个字段区分。
    pub view: Option<String>,
    /// 项目维度：`2d` / `3d`（由项目 template/mode_3d 自动判）。
    pub dimension: Option<String>,
    /// 非黑断言：与帧内众数颜色不同的像素占比。低于 0.5% 视为「空帧」。
    pub ink_ratio: Option<f32>,
    pub camera: Option<[f32; 6]>,
    pub rendered: Vec<RenderedNode>,
    pub not_rendered: Vec<NotRenderedNode>,
    pub errors: RenderErrors,
    pub overlap: Vec<OverlapPair>,
    pub overlap_sort_by: String,
    pub overlap_top_n: usize,
    /// 本帧是否拿到 NodeWriteTrace。
    pub trace_available: bool,
    /// GPU 整帧回读次数；>0 时逐节点归属不完整。
    pub gpu_readback_frames: u64,
    /// 外部 C++ 整帧回读次数；>0 时逐节点归属不完整。
    pub external_readback_frames: u64,
    /// writer/layers/pair 是否覆盖完整 CPU 写入；GPU/外部回读时为 false。
    pub attribution_complete: bool,
    /// overlap 像素计数是否可作为完整遮挡对；GPU/外部回读时为 false。
    pub overlap_complete: bool,
    pub overlap_incomplete_reason: Option<String>,
    /// 至少被写入两次的屏幕像素数（来自 layers）。
    pub multilayer_pixels: u64,
    pub how: Vec<PassHow>,
    /// G16：帧级抗锯齿/渲染比例报告（`render` 对象）。
    pub render: Option<AaReport>,
    pub scene_dump_path: Option<String>,
    pub script_dump_path: Option<String>,
    pub limitations: Vec<String>,
}

/// 一帧像素采样。所有切片长度必须为 `width*height`；`None` 表示该数据源不可用。
#[derive(Clone, Debug, Default)]
pub struct PixelTrace<'a> {
    pub colors: &'a [u32],
    pub depth: Option<&'a [f32]>,
    /// 每个像素最后写入节点在 `nodes` 中的下标；`u32::MAX` 表示无写入者。
    pub writer: Option<&'a [u32]>,
    /// 每个像素的累计写入层数（含混合/加法等不写深度的 pass）。
    pub layers: Option<&'a [u16]>,
    /// 逐对节点的同像素写入计数：`(a_index, b_index, pixels)`。
    pub pair_hits: &'a [(u32, u32, u64)],
}

/// 校验 `not_rendered.reason`。
pub fn valid_not_rendered_reason(reason: &str) -> bool {
    matches!(
        reason,
        "unsupported_type" | "culled" | "occluded" | "alpha_zero" | "tex_missing" | "unknown"
    )
}

fn empty_bbox() -> [i32; 4] {
    [i32::MAX, i32::MAX, i32::MIN, i32::MIN]
}

fn update_bbox(bbox: &mut [i32; 4], x: i32, y: i32) {
    bbox[0] = bbox[0].min(x);
    bbox[1] = bbox[1].min(y);
    bbox[2] = bbox[2].max(x + 1);
    bbox[3] = bbox[3].max(y + 1);
}

fn bbox_to_option(bbox: [i32; 4]) -> Option<[i32; 4]> {
    if bbox[0] <= bbox[2] && bbox[1] <= bbox[3] {
        Some(bbox)
    } else {
        None
    }
}

fn depth_range(depth: &[f32], idx: usize) -> Option<f32> {
    depth.get(idx).copied().filter(|v| v.is_finite())
}

/// 从真实像素/写入者钩子统计每个节点的覆盖像素、bbox 和深度范围。
///
/// `pair_hits` 是可选的逐对重叠计数；若调用方没有逐像素 pair 钩子，
/// `overlap` 中对应像素数为 `None`，不能用深度区间相交冒充像素相交。
pub fn analyze_pixels(
    width: usize,
    height: usize,
    trace: &PixelTrace<'_>,
    nodes: &[NodeMeta],
    overlap_top_n: usize,
) -> (Vec<RenderedNode>, Vec<OverlapPair>, u64) {
    let total = width.saturating_mul(height);
    let mut pixels = vec![0u64; nodes.len()];
    let mut bboxes = vec![empty_bbox(); nodes.len()];
    let mut dmin = vec![None::<f32>; nodes.len()];
    let mut dmax = vec![None::<f32>; nodes.len()];
    let mut multilayer_pixels = 0u64;

    if let Some(writers) = trace.writer {
        let n = total.min(writers.len());
        for y in 0..height {
            for x in 0..width {
                let i = y * width + x;
                if i >= n {
                    break;
                }
                let id = writers[i] as usize;
                if id >= nodes.len() {
                    continue;
                }
                pixels[id] += 1;
                update_bbox(&mut bboxes[id], x as i32, y as i32);
                if let Some(d) = trace.depth.and_then(|d| depth_range(d, i)) {
                    dmin[id] = Some(dmin[id].map_or(d, |old| old.min(d)));
                    dmax[id] = Some(dmax[id].map_or(d, |old| old.max(d)));
                }
                if let Some(layers) = trace.layers {
                    if layers.get(i).copied().unwrap_or(0) > 1 {
                        multilayer_pixels += 1;
                    }
                }
            }
        }
    }

    let mut rendered = Vec::with_capacity(nodes.len());
    for (i, meta) in nodes.iter().enumerate() {
        let measured = trace.writer.is_some();
        rendered.push(RenderedNode {
            name: meta.name.clone(),
            tris: meta.tris,
            pixels: if measured { Some(pixels[i]) } else { None },
            bbox: if measured { bbox_to_option(bboxes[i]) } else { None },
            depth_min: dmin[i],
            depth_max: dmax[i],
            pipeline: meta.pipeline.clone(),
            blend: meta.blend.clone(),
            depth_write: meta.depth_write,
            tex: meta.tex.clone(),
            tex_missing: meta.tex_missing,
            tint: meta.tint,
        });
    }

    let mut pair_counts: BTreeMap<(usize, usize), u64> = BTreeMap::new();
    for &(a, b, count) in trace.pair_hits {
        if a as usize >= nodes.len() || b as usize >= nodes.len() || a == b || count == 0 {
            continue;
        }
        let key = if a < b { (a as usize, b as usize) } else { (b as usize, a as usize) };
        *pair_counts.entry(key).or_insert(0) += count;
    }

    let mut pairs: Vec<OverlapPair> = pair_counts
        .into_iter()
        .map(|((a, b), count)| {
            let ratio = if total > 0 {
                Some(count as f64 / total as f64)
            } else {
                None
            };
            let ratio_a = if pixels[a] > 0 {
                Some(count as f64 / pixels[a] as f64)
            } else {
                None
            };
            let ratio_b = if pixels[b] > 0 {
                Some(count as f64 / pixels[b] as f64)
            } else {
                None
            };
            OverlapPair {
                a: nodes[a].name.clone(),
                b: nodes[b].name.clone(),
                pixels: Some(count),
                ratio,
                ratio_denominator: total as u64,
                ratio_a,
                ratio_b,
                depth_a: [dmin[a], dmax[a]],
                depth_b: [dmin[b], dmax[b]],
                evidence: "framebuffer writer/pair hook: same-pixel write count".into(),
            }
        })
        .collect();
    pairs.sort_by(|x, y| {
        y.pixels
            .unwrap_or(0)
            .cmp(&x.pixels.unwrap_or(0))
            .then_with(|| x.a.cmp(&y.a))
            .then_with(|| x.b.cmp(&y.b))
    });
    pairs.truncate(overlap_top_n.max(1));

    (rendered, pairs, multilayer_pixels)
}

impl RenderReport {
    pub fn new(frame: u64, backend: impl Into<String>, width: usize, height: usize) -> Self {
        Self {
            schema: REPORT_SCHEMA.into(),
            frame,
            backend: backend.into(),
            attribution_source: None,
            width,
            height,
            view: None,
            dimension: None,
            ink_ratio: None,
            camera: None,
            rendered: Vec::new(),
            not_rendered: Vec::new(),
            errors: RenderErrors::default(),
            overlap: Vec::new(),
            overlap_sort_by: "pixels_desc_then_name".into(),
            overlap_top_n: DEFAULT_OVERLAP_TOP_N,
            trace_available: false,
            gpu_readback_frames: 0,
            external_readback_frames: 0,
            attribution_complete: false,
            overlap_complete: false,
            overlap_incomplete_reason: None,
            multilayer_pixels: 0,
            how: Vec::new(),
            render: None,
            scene_dump_path: None,
            script_dump_path: None,
            limitations: Vec::new(),
        }
    }

    pub fn add_limitation(&mut self, message: impl Into<String>) {
        self.limitations.push(message.into());
    }

    /// 输出两空格缩进 JSON。所有字符串均转义；非有限浮点输出 `null`。
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        write_str_field(&mut out, 1, "schema", &self.schema);
        write_u64_field(&mut out, 1, "frame", self.frame);
        write_str_field(&mut out, 1, "backend", &self.backend);
        write_opt_str_field(
            &mut out,
            1,
            "attribution_source",
            self.attribution_source.as_deref(),
        );
        write_usize_field(&mut out, 1, "width", self.width);
        write_usize_field(&mut out, 1, "height", self.height);
        write_opt_str_field(&mut out, 1, "view", self.view.as_deref());
        write_opt_str_field(&mut out, 1, "dimension", self.dimension.as_deref());
        write_opt_f32_field(&mut out, 1, "ink_ratio", self.ink_ratio);
        write_opt_f32_array(
            &mut out,
            1,
            "camera",
            self.camera.as_ref().map(|a| a.as_slice()),
        );
        write_rendered(&mut out, 1, "rendered", &self.rendered);
        write_not_rendered(&mut out, 1, "not_rendered", &self.not_rendered);
        write_errors(&mut out, 1, "errors", &self.errors);
        write_overlap(&mut out, 1, "overlap", &self.overlap);
        write_str_field(&mut out, 1, "overlap_sort_by", &self.overlap_sort_by);
        write_usize_field(&mut out, 1, "overlap_top_n", self.overlap_top_n);
        write_bool_field(&mut out, 1, "trace_available", self.trace_available);
        write_u64_field(&mut out, 1, "gpu_readback_frames", self.gpu_readback_frames);
        write_u64_field(
            &mut out,
            1,
            "external_readback_frames",
            self.external_readback_frames,
        );
        write_bool_field(
            &mut out,
            1,
            "attribution_complete",
            self.attribution_complete,
        );
        write_bool_field(&mut out, 1, "overlap_complete", self.overlap_complete);
        write_opt_str_field(
            &mut out,
            1,
            "overlap_incomplete_reason",
            self.overlap_incomplete_reason.as_deref(),
        );
        write_u64_field(&mut out, 1, "multilayer_pixels", self.multilayer_pixels);
        write_how(&mut out, 1, "how", &self.how);
        write_render(&mut out, 1, "render", self.render.as_ref());
        write_opt_str_field(&mut out, 1, "scene_dump_path", self.scene_dump_path.as_deref());
        write_opt_str_field(&mut out, 1, "script_dump_path", self.script_dump_path.as_deref());
        write_string_array(&mut out, 1, "limitations", &self.limitations, true);
        trim_last_field_comma(&mut out);
        out.push_str("}\n");
        out
    }
}

impl SceneDump {
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        write_str_field(&mut out, 1, "schema", &self.schema);
        write_u64_field(&mut out, 1, "frame", self.frame);
        write_str_field(&mut out, 1, "backend", &self.backend);
        write_opt_f32_array(
            &mut out,
            1,
            "camera",
            self.camera.as_ref().map(|a| a.as_slice()),
        );
        write_scene_nodes(&mut out, 1, "nodes", &self.nodes);
        write_string_array(&mut out, 1, "limitations", &self.limitations, true);
        trim_last_field_comma(&mut out);
        out.push_str("}\n");
        out
    }
}

impl ScriptDump {
    pub fn to_json_pretty(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        write_str_field(&mut out, 1, "schema", &self.schema);
        write_loaded(&mut out, 1, "loaded", &self.loaded);
        write_compile(&mut out, 1, "compile", &self.compile);
        write_bound(&mut out, 1, "bound_nodes", &self.bound_nodes);
        write_caps(&mut out, 1, "backend_caps", &self.backend_caps);
        write_string_array(&mut out, 1, "limitations", &self.limitations, true);
        trim_last_field_comma(&mut out);
        out.push_str("}\n");
        out
    }
}

fn indent(out: &mut String, depth: usize) {
    for _ in 0..depth {
        out.push_str("  ");
    }
}

/// 去掉对象最后一个字段后的逗号。字段写入器统一追加逗号，闭合对象前调用。
fn trim_last_field_comma(out: &mut String) {
    while out.ends_with('\n') || out.ends_with(' ') {
        out.pop();
    }
    if out.ends_with(',') {
        out.pop();
    }
    out.push('\n');
}

fn json_escape(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => write!(out, "\\u{:04x}", c as u32).unwrap(),
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_key(out: &mut String, depth: usize, key: &str) {
    indent(out, depth);
    json_escape(out, key);
    out.push_str(": ");
}

fn write_str_field(out: &mut String, depth: usize, key: &str, value: &str) {
    write_key(out, depth, key);
    json_escape(out, value);
    out.push_str(",\n");
}

fn write_opt_str_field(out: &mut String, depth: usize, key: &str, value: Option<&str>) {
    write_key(out, depth, key);
    match value {
        Some(v) => json_escape(out, v),
        None => out.push_str("null"),
    }
    out.push_str(",\n");
}

fn write_u64_field(out: &mut String, depth: usize, key: &str, value: u64) {
    write_key(out, depth, key);
    out.push_str(&value.to_string());
    out.push_str(",\n");
}

fn write_usize_field(out: &mut String, depth: usize, key: &str, value: usize) {
    write_key(out, depth, key);
    out.push_str(&value.to_string());
    out.push_str(",\n");
}

fn write_opt_u64_field(out: &mut String, depth: usize, key: &str, value: Option<u64>) {
    write_key(out, depth, key);
    match value {
        Some(v) => out.push_str(&v.to_string()),
        None => out.push_str("null"),
    }
    out.push_str(",\n");
}

fn write_opt_bool_field(out: &mut String, depth: usize, key: &str, value: Option<bool>) {
    write_key(out, depth, key);
    match value {
        Some(v) => out.push_str(if v { "true" } else { "false" }),
        None => out.push_str("null"),
    }
    out.push_str(",\n");
}

fn write_opt_f32_field(out: &mut String, depth: usize, key: &str, value: Option<f32>) {
    write_key(out, depth, key);
    write_f32(out, value);
    out.push_str(",\n");
}

fn write_f32(out: &mut String, value: Option<f32>) {
    match value {
        Some(v) if v.is_finite() => out.push_str(&format!("{v}")),
        _ => out.push_str("null"),
    }
}

fn write_f32_array(out: &mut String, values: &[f32]) {
    out.push('[');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        if v.is_finite() {
            out.push_str(&format!("{v}"));
        } else {
            out.push_str("null");
        }
    }
    out.push(']');
}

fn write_opt_f32_array(out: &mut String, depth: usize, key: &str, values: Option<&[f32]>) {
    write_key(out, depth, key);
    match values {
        Some(v) => write_f32_array(out, v),
        None => out.push_str("null"),
    }
    out.push_str(",\n");
}

fn write_i32_array(out: &mut String, values: &[i32]) {
    out.push('[');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&v.to_string());
    }
    out.push(']');
}

fn write_opt_i32_array(out: &mut String, depth: usize, key: &str, value: Option<[i32; 4]>) {
    write_key(out, depth, key);
    match value {
        Some(v) => write_i32_array(out, &v),
        None => out.push_str("null"),
    }
    out.push_str(",\n");
}

fn write_string_array(
    out: &mut String,
    depth: usize,
    key: &str,
    values: &[String],
    trailing_comma: bool,
) {
    write_key(out, depth, key);
    if values.is_empty() {
        out.push_str("[]");
    } else {
        out.push_str("[\n");
        for (i, v) in values.iter().enumerate() {
            indent(out, depth + 1);
            json_escape(out, v);
            if i + 1 < values.len() {
                out.push(',');
            }
            out.push('\n');
        }
        indent(out, depth);
        out.push(']');
    }
    if trailing_comma {
        out.push_str(",\n");
    } else {
        out.push('\n');
    }
}

fn write_rendered(out: &mut String, depth: usize, key: &str, nodes: &[RenderedNode]) {
    write_key(out, depth, key);
    if nodes.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, n) in nodes.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "name", &n.name);
        write_opt_u64_field(out, depth + 2, "tris", n.tris);
        write_opt_u64_field(out, depth + 2, "pixels", n.pixels);
        write_opt_i32_array(out, depth + 2, "bbox", n.bbox);
        write_opt_f32_field(out, depth + 2, "depth_min", n.depth_min);
        write_opt_f32_field(out, depth + 2, "depth_max", n.depth_max);
        write_opt_str_field(out, depth + 2, "pipeline", n.pipeline.as_deref());
        write_opt_str_field(out, depth + 2, "blend", n.blend.as_deref());
        write_opt_bool_field(out, depth + 2, "depth_write", n.depth_write);
        write_opt_str_field(out, depth + 2, "tex", n.tex.as_deref());
        write_opt_bool_field(out, depth + 2, "tex_missing", n.tex_missing);
        write_key(out, depth + 2, "tint");
        match n.tint {
            Some(v) => out.push_str(&v.to_string()),
            None => out.push_str("null"),
        }
        out.push('\n');
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < nodes.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_not_rendered(out: &mut String, depth: usize, key: &str, nodes: &[NotRenderedNode]) {
    write_key(out, depth, key);
    if nodes.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, n) in nodes.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "name", &n.name);
        write_str_field(out, depth + 2, "reason", &n.reason);
        write_str_field(out, depth + 2, "evidence", &n.evidence);
        write_str_field(out, depth + 2, "source", &n.source);
        write_opt_i32_array(out, depth + 2, "bbox", n.bbox);
        write_opt_f32_field(out, depth + 2, "depth_min", n.depth_min);
        write_opt_f32_field(out, depth + 2, "depth_max", n.depth_max);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < nodes.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_errors(out: &mut String, depth: usize, key: &str, errors: &RenderErrors) {
    write_key(out, depth, key);
    out.push_str("{\n");
    write_string_array(out, depth + 1, "tex_missing", &errors.tex_missing, true);
    write_string_array(out, depth + 1, "nan_vertices", &errors.nan_vertices, true);
    write_u64_field(out, depth + 1, "w_dropped", errors.w_dropped);
    write_string_array(out, depth + 1, "over_budget", &errors.over_budget, false);
    indent(out, depth);
    out.push_str("},\n");
}

fn write_overlap(out: &mut String, depth: usize, key: &str, pairs: &[OverlapPair]) {
    write_key(out, depth, key);
    if pairs.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, p) in pairs.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "a", &p.a);
        write_str_field(out, depth + 2, "b", &p.b);
        write_opt_u64_field(out, depth + 2, "pixels", p.pixels);
        write_key(out, depth + 2, "ratio");
        match p.ratio {
            Some(v) if v.is_finite() => out.push_str(&format!("{v}")),
            _ => out.push_str("null"),
        }
        out.push_str(",\n");
        write_u64_field(out, depth + 2, "ratio_denominator", p.ratio_denominator);
        write_key(out, depth + 2, "ratio_a");
        match p.ratio_a {
            Some(v) if v.is_finite() => out.push_str(&format!("{v}")),
            _ => out.push_str("null"),
        }
        out.push_str(",\n");
        write_key(out, depth + 2, "ratio_b");
        match p.ratio_b {
            Some(v) if v.is_finite() => out.push_str(&format!("{v}")),
            _ => out.push_str("null"),
        }
        out.push_str(",\n");
        write_key(out, depth + 2, "depth_a");
        write_depth_pair(out, &p.depth_a);
        out.push_str(",\n");
        write_key(out, depth + 2, "depth_b");
        write_depth_pair(out, &p.depth_b);
        out.push_str(",\n");
        write_str_field(out, depth + 2, "evidence", &p.evidence);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < pairs.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_depth_pair(out: &mut String, values: &[Option<f32>; 2]) {
    out.push('[');
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        match v {
            Some(x) if x.is_finite() => out.push_str(&format!("{x}")),
            _ => out.push_str("null"),
        }
    }
    out.push(']');
}

fn write_how(out: &mut String, depth: usize, key: &str, passes: &[PassHow]) {
    write_key(out, depth, key);
    if passes.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, p) in passes.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "pass", &p.pass);
        write_opt_str_field(out, depth + 2, "pipeline", p.pipeline.as_deref());
        write_opt_str_field(out, depth + 2, "toon_kind", p.toon_kind.as_deref());
        write_opt_f32_field(out, depth + 2, "term_k", p.term_k);
        write_opt_f32_field(out, depth + 2, "outline_width", p.outline_width);
        write_opt_bool_field(out, depth + 2, "gpu", p.gpu);
        write_opt_str_field(out, depth + 2, "backend", p.backend.as_deref());
        write_opt_bool_field(out, depth + 2, "depth_write", p.depth_write);
        write_opt_str_field(out, depth + 2, "blend", p.blend.as_deref());
        write_opt_str_field(out, depth + 2, "aa", p.aa.as_deref());
        write_opt_u32_field(out, depth + 2, "samples", p.samples);
        write_opt_f32_field(out, depth + 2, "render_scale", p.render_scale);
        write_opt_u32_field(out, depth + 2, "depth_samples", p.depth_samples);
        write_str_field(out, depth + 2, "notes", &p.notes);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < passes.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

/// G16：顶层 `render` 对象；`None` 时输出 JSON null（不编造采样数）。
fn write_render(out: &mut String, depth: usize, key: &str, r: Option<&AaReport>) {
    write_key(out, depth, key);
    let Some(r) = r else {
        out.push_str("null,\n");
        return;
    };
    out.push_str("{\n");
    write_opt_str_field(out, depth + 1, "requested", r.requested.as_deref());
    write_opt_str_field(out, depth + 1, "active", r.active.as_deref());
    write_opt_u32_field(out, depth + 1, "samples", r.samples);
    write_opt_f32_field(out, depth + 1, "render_scale", r.render_scale);
    write_opt_u32_field(out, depth + 1, "depth_samples", r.depth_samples);
    write_opt_bool_field(out, depth + 1, "ssaa", r.ssaa);
    write_opt_str_field(out, depth + 1, "note", r.note.as_deref());
    trim_last_field_comma(out);
    indent(out, depth);
    out.push_str("},\n");
}

fn write_scene_nodes(out: &mut String, depth: usize, key: &str, nodes: &[SceneNodeDump]) {
    write_key(out, depth, key);
    if nodes.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, n) in nodes.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "id", &n.id);
        write_opt_str_field(out, depth + 2, "name", n.name.as_deref());
        write_opt_str_field(out, depth + 2, "parent", n.parent.as_deref());
        write_opt_u32_field(out, depth + 2, "hierarchy_idx", n.hierarchy_idx);
        write_opt_u32_field(out, depth + 2, "dyn_id", n.dyn_id);
        write_str_field(out, depth + 2, "kind", &n.kind);
        write_key(out, depth + 2, "trs");
        out.push_str("{\n");
        write_f32_array_field(out, depth + 3, "translation", &n.translation);
        write_f32_array_field(out, depth + 3, "rotation", &n.rotation);
        write_f32_array_field(out, depth + 3, "scale", &n.scale);
        indent(out, depth + 2);
        out.push_str("},\n");
        write_f32_array_field(out, depth + 2, "world", &n.world);
        write_f32_array_field(out, depth + 2, "aabb_min", &n.aabb_min);
        write_f32_array_field(out, depth + 2, "aabb_max", &n.aabb_max);
        write_opt_bool_field(out, depth + 2, "visible", n.visible);
        write_opt_str_field(
            out,
            depth + 2,
            "visibility_source",
            n.visibility_source.as_deref(),
        );
        write_opt_str_field(out, depth + 2, "clip", n.clip.as_deref());
        write_opt_f32_field(out, depth + 2, "time", n.time);
        write_string_array(out, depth + 2, "mesh_names", &n.mesh_names, true);
        write_str_field(out, depth + 2, "source", &n.source);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < nodes.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_f32_array_field(out: &mut String, depth: usize, key: &str, values: &[f32]) {
    write_key(out, depth, key);
    write_f32_array(out, values);
    out.push_str(",\n");
}

fn write_bool_field(out: &mut String, depth: usize, key: &str, value: bool) {
    write_key(out, depth, key);
    out.push_str(if value { "true" } else { "false" });
    out.push_str(",\n");
}

fn write_loaded(out: &mut String, depth: usize, key: &str, items: &[LoadedScript]) {
    write_key(out, depth, key);
    if items.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, x) in items.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "path", &x.path);
        write_u64_field(out, depth + 2, "bytes", x.bytes);
        write_opt_str_field(out, depth + 2, "backend", x.backend.as_deref());
        write_str_field(out, depth + 2, "source", &x.source);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < items.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_compile(out: &mut String, depth: usize, key: &str, items: &[CompileResult]) {
    write_key(out, depth, key);
    if items.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, x) in items.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "path", &x.path);
        write_str_field(out, depth + 2, "status", &x.status);
        write_opt_str_field(out, depth + 2, "error_code", x.error_code.as_deref());
        write_opt_u32_field(out, depth + 2, "line", x.line);
        write_opt_u32_field(out, depth + 2, "column", x.column);
        write_str_field(out, depth + 2, "message", &x.message);
        write_str_field(out, depth + 2, "source", &x.source);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < items.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_opt_u32_field(out: &mut String, depth: usize, key: &str, value: Option<u32>) {
    write_key(out, depth, key);
    match value {
        Some(v) => out.push_str(&v.to_string()),
        None => out.push_str("null"),
    }
    out.push_str(",\n");
}

fn write_bound(out: &mut String, depth: usize, key: &str, items: &[BoundNode]) {
    write_key(out, depth, key);
    if items.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, x) in items.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "node_id", &x.node_id);
        write_str_field(out, depth + 2, "node_name", &x.node_name);
        write_str_field(out, depth + 2, "script_path", &x.script_path);
        write_str_field(out, depth + 2, "event", &x.event);
        write_str_field(out, depth + 2, "binding_source", &x.binding_source);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < items.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

fn write_caps(out: &mut String, depth: usize, key: &str, items: &[BackendCapability]) {
    write_key(out, depth, key);
    if items.is_empty() {
        out.push_str("[],\n");
        return;
    }
    out.push_str("[\n");
    for (i, x) in items.iter().enumerate() {
        indent(out, depth + 1);
        out.push_str("{\n");
        write_str_field(out, depth + 2, "name", &x.name);
        write_bool_field(out, depth + 2, "granted", x.granted);
        write_str_field(out, depth + 2, "evidence", &x.evidence);
        trim_last_field_comma(out);
        indent(out, depth + 1);
        out.push('}');
        if i + 1 < items.len() {
            out.push(',');
        }
        out.push('\n');
    }
    indent(out, depth);
    out.push_str("],\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hand_computed_pixel_coverage_and_overlap() {
        // 4x2：
        // row0: 0 0 1 1
        // row1: 0 1 1 2
        let width = 4;
        let height = 2;
        let writers = vec![0, 0, 1, 1, 0, 1, 1, 2];
        let depth = vec![0.9, 0.8, 0.7, 0.6, 0.5, 0.4, 0.3, 0.2];
        let nodes = vec![
            NodeMeta {
                name: "wall".into(),
                id: "n0".into(),
                ..Default::default()
            },
            NodeMeta {
                name: "character".into(),
                id: "n1".into(),
                ..Default::default()
            },
            NodeMeta {
                name: "eye".into(),
                id: "n2".into(),
                ..Default::default()
            },
        ];
        let trace = PixelTrace {
            colors: &[0; 8],
            depth: Some(&depth),
            writer: Some(&writers),
            layers: None,
            pair_hits: &[(0, 1, 3), (1, 2, 1)],
        };
        let (rendered, overlap, _) = analyze_pixels(width, height, &trace, &nodes, 5);
        assert_eq!(rendered[0].pixels, Some(3));
        assert_eq!(rendered[0].bbox, Some([0, 0, 2, 2]));
        assert_eq!(rendered[0].depth_min, Some(0.5));
        assert_eq!(rendered[0].depth_max, Some(0.9));
        assert_eq!(rendered[1].pixels, Some(4));
        assert_eq!(rendered[1].bbox, Some([1, 0, 4, 2]));
        assert_eq!(rendered[2].pixels, Some(1));
        assert_eq!(overlap[0].a, "wall");
        assert_eq!(overlap[0].b, "character");
        assert_eq!(overlap[0].pixels, Some(3));
        assert!((overlap[0].ratio.unwrap() - 0.375).abs() < 1e-9);
        assert_eq!(overlap[1].pixels, Some(1));
    }

    #[test]
    fn json_contains_fixed_fields_and_null_without_hook() {
        let mut report = RenderReport::new(30, "gl", 16, 8);
        report.rendered.push(RenderedNode {
            name: "face".into(),
            pixels: None,
            ..Default::default()
        });
        report.not_rendered.push(NotRenderedNode {
            name: "missing".into(),
            reason: "tex_missing".into(),
            evidence: "texture segment absent".into(),
            source: "DIAG-MODEL-TEX-01".into(),
            ..Default::default()
        });
        report.overlap.push(OverlapPair {
            a: "wall".into(),
            b: "character".into(),
            pixels: Some(2),
            ratio: Some(0.125),
            ratio_denominator: 16 * 8,
            ..Default::default()
        });
        let json = report.to_json_pretty();
        for field in [
            "\"rendered\"",
            "\"not_rendered\"",
            "\"errors\"",
            "\"overlap\"",
            "\"how\"",
            "\"pixels\"",
            "\"depth_min\"",
            "\"tex_missing\"",
            "\"reason\"",
            "\"evidence\"",
            "\"source\"",
            "\"ratio\"",
        ] {
            assert!(json.contains(field), "missing {field}: {json}");
        }
        assert!(json.contains("\"pixels\": null"));
        assert!(json.contains("\"reason\": \"tex_missing\""));
        assert!(json.contains("\"trace_available\": false"));
        assert!(json.contains("\"attribution_source\": null"));
        assert!(json.contains("\"overlap_complete\": false"));
        assert!(json.contains("\"ratio_a\": null"));
        assert!(json.contains("\"ratio_b\": null"));

        let scene = SceneDump {
            schema: REPORT_SCHEMA.into(),
            nodes: vec![SceneNodeDump {
                id: "hero".into(),
                name: Some("Akari".into()),
                hierarchy_idx: Some(3),
                dyn_id: Some(42),
                visible: None,
                visibility_source: Some("unavailable".into()),
                clip: None,
                time: None,
                ..Default::default()
            }],
            ..Default::default()
        };
        let scene_json = scene.to_json_pretty();
        assert!(scene_json.contains("\"schema\": \"becf-capture-report/2\""));
        assert!(scene_json.contains("\"name\": \"Akari\""));
        assert!(scene_json.contains("\"hierarchy_idx\": 3"));
        assert!(scene_json.contains("\"dyn_id\": 42"));
        assert!(scene_json.contains("\"visible\": null"));
        assert!(scene_json.contains("\"visibility_source\": \"unavailable\""));
        assert!(scene_json.contains("\"clip\": null"));
        assert!(scene_json.contains("\"time\": null"));

        let missing = SceneDump {
            nodes: vec![SceneNodeDump {
                id: "dyn:99".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let missing_json = missing.to_json_pretty();
        assert!(missing_json.contains("\"name\": null"));
        assert!(missing_json.contains("\"hierarchy_idx\": null"));
        assert!(missing_json.contains("\"dyn_id\": null"));
    }

    #[test]
    fn reason_enum_is_validated() {
        assert!(valid_not_rendered_reason("culled"));
        assert!(valid_not_rendered_reason("occluded"));
        assert!(!valid_not_rendered_reason("guessed"));
    }
}
