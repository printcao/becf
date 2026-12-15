//! Vulkan 三角形流后端（默认）。
//!
//! 与 `gl_fixed` 同一套契约（`becf_core::raster_ext::GpuRaster`），但不用 WGL / 不开窗口：
//! 完全离屏渲染到一张 RGBA8 图像，一帧结束后回读、按 alpha 与 CPU 画面合成。
//!
//! 管线（4 条，共用 VS/FS）：
//! * 主体（写深度 / 不写深度）—— 原作面部线条要 `depthWrite:false`（`celmat.js:1255`）；
//! * 描边（剔除正面，`celmat.js:949` 的 inverted hull）；
//! * 加光（`GL_ONE/GL_ONE` + 等深度可过，头发高光带 `uHairB` 用）。
//!
//! 资源策略：一次一个 draw 不现实（27164 三角），按「连续同纹理 + 同管线」合成一个 draw，
//! 一条动态顶点缓冲 + 每纹理一个 descriptor set（各自 sampler 的 filter/wrap 照 `Texture` 字段）。
//!
//! ## 交互直显状态（第20轮 B，2026-12-10）
//! **当前仅支持离屏抓帧（`--capture`）**：`end_frame(pixels)`（约 :1003）→
//! `record_and_read`（约 :677）把 RGBA 图像 copy 到 buffer 并 map 回 CPU。
//! 本文件没有 WSI surface / swapchain / `queue_present`，也没有
//! `bind_visible_hwnd` / `set_direct_render` / `finish_frame_no_readback` /
//! `swap_present` / HUD overlay 四边形等交互直显能力。
//! 因此 app 层在非 `--capture` 的交互模式选择 vk 时会**启动即 fatal**
//! （见 `becf-engine/src/app.rs` 的 `init_presentation_backend` VK 分支），
//! 不得在文档或启动日志中含糊成“VK 已支持交互渲染/直显”。

use std::collections::HashMap;
use std::ffi::CString;

use ash::{vk, Device, Entry, Instance};
use becf_core::raster_ext::{GpuRaster, RfStats};
use becf_core::texture::{FilterMode, Texture, WrapMode};

use crate::aa::{AaActual, AaMode};

const COLOR_FORMAT: vk::Format = vk::Format::R8G8B8A8_UNORM;
const DEPTH_FORMAT: vk::Format = vk::Format::D32_SFLOAT;
/// G16 SSAA 超采样倍数（与 GL 路径一致：显式 ssaa2 固定 2×）。
const SSAA_FACTOR: u32 = 2;

/// 按物理设备颜色/深度附件的采样位，选不超过 `requested` 的最高公共 MSAA 档。
///
/// 返回 `None` 表示驱动只支持 1×（无法 MSAA），调用方应改走 SSAA。
/// 纯逻辑，便于单测；不做任何"假装支持"。
fn choose_msaa_samples(
    color_bits: vk::SampleCountFlags,
    depth_bits: vk::SampleCountFlags,
    requested: u32,
) -> Option<u32> {
    let common = color_bits & depth_bits;
    for n in [8u32, 4, 2] {
        if n > requested {
            continue;
        }
        let flag = match n {
            8 => vk::SampleCountFlags::TYPE_8,
            4 => vk::SampleCountFlags::TYPE_4,
            _ => vk::SampleCountFlags::TYPE_2,
        };
        if common.contains(flag) {
            return Some(n);
        }
    }
    None
}
// 必须等于 #[repr(C)] VkVert 的实际大小（pos12 + uv8 + color4 = 24）。
// 旧值 36 与结构不符，会让 CPU 拷贝越界读、驱动按错误步长取顶点（全黑/device lost）。
const VERT_STRIDE: u32 = std::mem::size_of::<VkVert>() as u32;

const SHADER: &str = r#"
struct U { w: f32, h: f32 };
// 分离式 image / sampler：binding0=SAMPLED_IMAGE，binding1=SAMPLER，
// 与下方描述符布局、upload_texture 的两次 write 严格对应。
@group(0) @binding(0) var t: texture_2d<f32>;
@group(0) @binding(1) var s: sampler;
@group(1) @binding(0) var<uniform> u: U;

struct VSIn {
  @location(0) p: vec3<f32>,
  @location(1) uv: vec2<f32>,
  @location(2) col: vec4<f32>,
};
struct VSOut {
  @builtin(position) pos: vec4<f32>,
  @location(0) uv: vec2<f32>,
  @location(1) col: vec4<f32>,
};

@vertex
fn vs(v: VSIn) -> VSOut {
  var o: VSOut;
  // push() 已把裁剪坐标转成“左上原点、y 向下”的屏幕像素。Vulkan 视口 y=0 在
  // 帧缓冲顶部、NDC +y 朝下方，因此屏幕顶行 sy=0 对应 NDC y=-1（与 GL 相反，
  // 不能再用 1-(sy/h)*2）。
  o.pos = vec4<f32>((v.p.x / u.w) * 2.0 - 1.0, (v.p.y / u.h) * 2.0 - 1.0, v.p.z, 1.0);
  o.uv = v.uv;
  o.col = v.col;
  return o;
}

@fragment
fn fs(v: VSOut) -> @location(0) vec4<f32> {
  let c = textureSample(t, s, v.uv);
  return vec4<f32>(c.rgb * v.col.rgb, c.a * v.col.a);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkVert {
    pos: [f32; 3],
    uv: [f32; 2],
    color: [u8; 4],
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Pipe {
    Main,
    MainNoDepth,
    Outline,
    Add,
}

struct Run {
    tex: u64,
    pipe: Pipe,
    first: u32,
    count: u32,
}

struct Buffer {
    buf: vk::Buffer,
    mem: vk::DeviceMemory,
    ptr: *mut u8,
    size: u64,
    /// 内存是否 HOST_COHERENT；非 coherent 的回读缓冲需在 GPU 写完后 invalidate。
    coherent: bool,
}

impl Buffer {
    /// CPU 只写、GPU 读的缓冲（顶点/UBO/上传暂存）：优先 HOST_VISIBLE|HOST_COHERENT，
    /// 写完无需 flush。
    unsafe fn create(
        dev: &Device,
        phys: &vk::PhysicalDeviceMemoryProperties,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<Buffer, String> {
        Self::create_with(
            dev,
            phys,
            size,
            usage,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
    }

    /// GPU 写、CPU 逐像素读的回读缓冲：优先 HOST_CACHED（CPU 读快），
    /// 驱动没有 cached 类型时退回 coherent（此时 invalidate 为无害空操作）。
    unsafe fn create_readback(
        dev: &Device,
        phys: &vk::PhysicalDeviceMemoryProperties,
        size: u64,
        usage: vk::BufferUsageFlags,
    ) -> Result<Buffer, String> {
        if let Ok(b) = Self::create_with(
            dev,
            phys,
            size,
            usage,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_CACHED,
        ) {
            return Ok(b);
        }
        Self::create_with(
            dev,
            phys,
            size,
            usage,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
    }

    unsafe fn create_with(
        dev: &Device,
        phys: &vk::PhysicalDeviceMemoryProperties,
        size: u64,
        usage: vk::BufferUsageFlags,
        want: vk::MemoryPropertyFlags,
    ) -> Result<Buffer, String> {
        let info = vk::BufferCreateInfo::default()
            .size(size)
            .usage(usage)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let buf = dev.create_buffer(&info, None).map_err(|e| format!("vk 建缓冲: {e}"))?;
        let req = dev.get_buffer_memory_requirements(buf);
        let ty = find_memory_type(phys, req.memory_type_bits, want)
            .ok_or_else(|| format!("vk 找不到满足 {want:?} 的 HOST_VISIBLE 内存类型"))?;
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(req.size)
            .memory_type_index(ty);
        let mem = dev.allocate_memory(&alloc, None).map_err(|e| format!("vk 分配缓冲内存: {e}"))?;
        // 关键：必须把缓冲绑定到该内存，否则 CPU 映射写入正常、GPU 访问时
        // 触发 ERROR_DEVICE_LOST（此前漏掉这一步，表现为首帧 submit device lost、
        // vkCmdBindVertexBuffers 访问违例）。
        dev.bind_buffer_memory(buf, mem, 0)
            .map_err(|e| format!("vk 绑定缓冲内存: {e}"))?;
        let ptr = dev.map_memory(mem, 0, req.size, vk::MemoryMapFlags::empty())
            .map_err(|e| format!("vk 映射缓冲: {e}"))? as *mut u8;
        Ok(Buffer {
            buf,
            mem,
            ptr,
            size: req.size,
            coherent: want.contains(vk::MemoryPropertyFlags::HOST_COHERENT),
        })
    }
}

fn find_memory_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    bits: u32,
    want: vk::MemoryPropertyFlags,
) -> Option<u32> {
    for i in 0..props.memory_type_count {
        let t = props.memory_types[i as usize];
        if bits & (1 << i) != 0 && t.property_flags.contains(want) {
            return Some(i);
        }
    }
    None
}

struct TexSlot {
    image: vk::Image,
    view: vk::ImageView,
    mem: vk::DeviceMemory,
    set: vk::DescriptorSet,
    size: (u32, u32),
}

pub struct VkStream {
    entry: Entry,
    instance: Instance,
    device: Device,
    queue: vk::Queue,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    phys: vk::PhysicalDevice,
    mem_props: vk::PhysicalDeviceMemoryProperties,

    width: u32,
    height: u32,
    clip: (f32, f32, f32, f32),

    color: vk::Image,
    color_view: vk::ImageView,
    color_mem: vk::DeviceMemory,
    depth: vk::Image,
    depth_view: vk::ImageView,
    depth_mem: vk::DeviceMemory,
    /// G16：MSAA resolve 目标，或 SSAA 的 1× 下采样目标（单采样）。
    resolve: Option<(vk::Image, vk::ImageView, vk::DeviceMemory)>,
    pass: vk::RenderPass,
    fb: vk::Framebuffer,
    /// G16：实际采样数 / 是否 SSAA（请求档与比例由构造返回的 AaActual 承载）。
    samples: u32,
    ssaa: bool,
    /// SSAA 下采样目标是否已完成首次布局转换（UNDEFINED→TRANSFER_DST）。
    resolve_inited: bool,

    desc_layout: vk::DescriptorSetLayout,
    desc_pool: vk::DescriptorPool,
    layout: vk::PipelineLayout,
    p_main: vk::Pipeline,
    p_main_nd: vk::Pipeline,
    p_outline: vk::Pipeline,
    p_add: vk::Pipeline,
    sampler_cache: HashMap<(i32, i32), vk::Sampler>,

    ubo: Buffer,
    ubo_set: vk::DescriptorSet,
    ubo_layout: vk::DescriptorSetLayout,
    first_frame: bool,

    vbuf: Buffer,
    vcap: u64,
    verts: Vec<VkVert>,
    runs: Vec<Run>,

    readback: Buffer,
    read_ready: bool,

    textures: HashMap<u64, TexSlot>,
    white: u64,
    label: String,
    frames: u64,
    tris: u64,

    /// 帧内致命错误（device lost 等）：置位后不再向已死设备提交，等待应用回退。
    failed: bool,
    fatal: Option<String>,

    /// 当前几何是否为正交投影（正交下 `clip.w` 恒为 1）。
    /// 深度口径见自由函数 [`screen_depth`]，由 `GpuRaster::set_ortho_projection` 下发。
    ortho: bool,
    /// 深度测试开关（2D 正交视图 / 精灵画序段关闭）。VK 管线深度状态在创建时固化，
    /// 关闭时主三角一律改走既有 `Pipe::MainNoDepth`（不写深度），不新建管线。
    depth_test: bool,
}

impl VkStream {
    /// 旧入口：默认 msaa4、渲染比例 1.0。
    pub fn new(width: u32, height: u32) -> Result<VkStream, String> {
        Self::new_with_aa(width, height, AaMode::default(), 1.0).map(|(s, _)| s)
    }

    /// G16：按请求 AA 档建离屏目标。返回实际协商结果（MSAA 采样数 / SSAA 标记）。
    pub fn new_with_aa(
        width: u32,
        height: u32,
        aa_mode: AaMode,
        render_scale: f32,
    ) -> Result<(VkStream, AaActual), String> {
        // render_scale 由应用层写入 AaReport；VK 的离屏尺寸已由调用方按比例传入，
        // 此处不额外缩放（SSAA 倍数由 aa_mode 决定）。
        unsafe { Self::new_inner(width, height, aa_mode, render_scale) }
    }

    unsafe fn new_inner(
        width: u32,
        height: u32,
        aa_mode: AaMode,
        render_scale: f32,
    ) -> Result<(VkStream, AaActual), String> {
        let _ = render_scale;
        let entry = Entry::load().map_err(|e| format!("加载 vulkan-1.dll: {e}"))?;
        let app_name = CString::new("becf").unwrap();
        let app = vk::ApplicationInfo::default()
            .application_name(app_name.as_c_str())
            .api_version(vk::make_api_version(0, 1, 1, 0));
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app);
        let instance = entry.create_instance(&inst_info, None).map_err(|e| format!("vk 建实例: {e}"))?;

        let phys_all = instance
            .enumerate_physical_devices()
            .map_err(|e| format!("vk 枚举物理设备: {e}"))?;
        let mut chosen = None;
        for p in phys_all {
            let props = instance.get_physical_device_properties(p);
            let families = instance.get_physical_device_queue_family_properties(p);
            let gfx = families
                .iter()
                .position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS));
            if let Some(q) = gfx {
                chosen = Some((p, q as u32, props.device_name_as_c_str().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()));
                // 独显优先：设备类型是 DISCRETE_GPU 就直接用。
                if props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU {
                    break;
                }
            }
        }
        let (physical, qfam, dev_name) = chosen.ok_or_else(|| "vk 没有可用图形队列".to_string())?;

        let priorities = [1.0f32];
        let qinfo = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(qfam)
            .queue_priorities(&priorities)];
        let dev_info = vk::DeviceCreateInfo::default().queue_create_infos(&qinfo);
        let device = instance.create_device(physical, &dev_info, None).map_err(|e| format!("vk 建设备: {e}"))?;
        let queue = device.get_device_queue(qfam, 0);

        let pool_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(qfam)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let pool = device.create_command_pool(&pool_info, None).map_err(|e| format!("vk 建命令池: {e}"))?;
        let cmd = device
            .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).level(vk::CommandBufferLevel::PRIMARY).command_buffer_count(1))
            .map_err(|e| format!("vk 分配命令缓冲: {e}"))?[0];
        let fence = device.create_fence(&vk::FenceCreateInfo::default(), None).map_err(|e| format!("vk 建栅栏: {e}"))?;
        let mem_props = instance.get_physical_device_memory_properties(physical);

        // G16：决定 MSAA / SSAA。MSAA 采样数取物理设备颜色+深度公共支持位；
        // 驱动不支持请求档时退 2× SSAA（GPU blit 下采样），绝不静默降级成无 AA。
        let mut ssaa = aa_mode.is_ssaa();
        let mut samples = 1u32;
        let mut note: Option<String> = None;
        if aa_mode.requested_samples() > 0 {
            let limits = instance.get_physical_device_properties(physical).limits;
            match choose_msaa_samples(
                limits.framebuffer_color_sample_counts,
                limits.framebuffer_depth_sample_counts,
                aa_mode.requested_samples(),
            ) {
                Some(n) => samples = n,
                None => {
                    ssaa = true;
                    note = Some(format!(
                        "VK 驱动不支持 {}x MSAA（颜色/深度采样位不足）；按 G16 退 2× SSAA",
                        aa_mode.requested_samples()
                    ));
                }
            }
        }
        if aa_mode.is_ssaa() {
            note = Some("显式 ssaa2：2× 离屏渲染 + GPU blit 线性下采样".to_string());
        }
        let factor = if ssaa { SSAA_FACTOR } else { 1 };
        let rw = width * factor;
        let rh = height * factor;
        let sample_flags = match samples {
            8 => vk::SampleCountFlags::TYPE_8,
            4 => vk::SampleCountFlags::TYPE_4,
            2 => vk::SampleCountFlags::TYPE_2,
            _ => vk::SampleCountFlags::TYPE_1,
        };
        let msaa = samples > 1;

        // 颜色/深度渲染目标：SSAA 时为 2× 单采样；MSAA 时为多采样。
        let color_usage = if msaa {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
        } else {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
        };
        let color = make_image(
            &device, &mem_props, rw, rh, COLOR_FORMAT, color_usage, sample_flags,
        )?;
        let color_view = make_view(&device, color.0, COLOR_FORMAT, vk::ImageAspectFlags::COLOR)?;
        let depth = make_image(
            &device, &mem_props, rw, rh, DEPTH_FORMAT,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT, sample_flags,
        )?;
        let depth_view = make_view(&device, depth.0, DEPTH_FORMAT, vk::ImageAspectFlags::DEPTH)?;

        // MSAA resolve 目标（render pass 附件）或 SSAA 的 1× 下采样目标（blit 目的地）。
        let resolve = if msaa || ssaa {
            let usage = if msaa {
                vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC
            } else {
                vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC
            };
            let img = make_image(
                &device, &mem_props, width, height, COLOR_FORMAT, usage,
                vk::SampleCountFlags::TYPE_1,
            )?;
            let view = make_view(&device, img.0, COLOR_FORMAT, vk::ImageAspectFlags::COLOR)?;
            Some((img.0, view, img.1))
        } else {
            None
        };

        let pass = make_pass(&device, COLOR_FORMAT, DEPTH_FORMAT, sample_flags, msaa)?;
        let mut attachments: Vec<vk::ImageView> = vec![color_view, depth_view];
        if let Some((_, rv, _)) = resolve {
            attachments.push(rv);
        }
        let fb = device.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
                .render_pass(pass)
                .attachments(&attachments)
                .width(rw)
                .height(rh)
                .layers(1),
            None,
        ).map_err(|e| format!("vk 建 framebuffer: {e}"))?;

        // set0：贴图（分离 SAMPLED_IMAGE@0 + SAMPLER@1）；set1：每帧 uniform(w,h)。
        let tex_bindings = [
            vk::DescriptorSetLayoutBinding::default()
                .binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
            vk::DescriptorSetLayoutBinding::default()
                .binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .descriptor_count(1)
                .stage_flags(vk::ShaderStageFlags::FRAGMENT),
        ];
        let desc_layout = device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&tex_bindings), None,
        ).map_err(|e| format!("vk 建贴图描述符布局: {e}"))?;
        let ubo_binding = [vk::DescriptorSetLayoutBinding::default().binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::VERTEX)];
        let ubo_layout = device.create_descriptor_set_layout(
            &vk::DescriptorSetLayoutCreateInfo::default().bindings(&ubo_binding), None,
        ).map_err(|e| format!("vk 建 uniform 描述符布局: {e}"))?;
        let pool_sizes = [
            vk::DescriptorPoolSize::default().ty(vk::DescriptorType::SAMPLED_IMAGE).descriptor_count(256),
            vk::DescriptorPoolSize::default().ty(vk::DescriptorType::SAMPLER).descriptor_count(256),
            vk::DescriptorPoolSize::default().ty(vk::DescriptorType::UNIFORM_BUFFER).descriptor_count(8),
        ];
        let desc_pool = device.create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default().max_sets(260).pool_sizes(&pool_sizes), None,
        ).map_err(|e| format!("vk 建描述符池: {e}"))?;

        let ubo = Buffer::create(&device, &mem_props, 8, vk::BufferUsageFlags::UNIFORM_BUFFER)?;
        let sets = device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default().descriptor_pool(desc_pool).set_layouts(&[ubo_layout]),
        ).map_err(|e| format!("vk 分配 uniform 描述符集: {e}"))?;
        let ubo_set = sets[0];

        let layout = device.create_pipeline_layout(
            &vk::PipelineLayoutCreateInfo::default().set_layouts(&[desc_layout, ubo_layout]), None,
        ).map_err(|e| format!("vk 建管线布局: {e}"))?;

        let words = compile_wgsl(SHADER)?;
        let vs = make_module(&device, &words)?;
        let fs = make_module(&device, &words)?;

        let pipes = [
            (vk::CullModeFlags::NONE, true, false, false, vk::CompareOp::GREATER),
            (vk::CullModeFlags::NONE, false, false, false, vk::CompareOp::GREATER),
            (vk::CullModeFlags::FRONT, true, false, false, vk::CompareOp::GREATER),
            (vk::CullModeFlags::NONE, false, true, true, vk::CompareOp::GREATER_OR_EQUAL),
        ];
        let mut out = [vk::Pipeline::null(); 4];
        for (i, (cull, dw, add_blend, blend_one, cmp)) in pipes.iter().enumerate() {
            out[i] = make_pipeline(
                &device, pass, layout, vs, fs, *cull, *dw, *add_blend, *blend_one, *cmp,
                sample_flags,
            )?;
        }
        device.destroy_shader_module(vs, None);
        device.destroy_shader_module(fs, None);

        let vcap = 1024 * 1024;
        let vbuf = Buffer::create(&device, &mem_props, vcap, vk::BufferUsageFlags::VERTEX_BUFFER)?;
        let readback = Buffer::create_readback(&device, &mem_props, (width * height * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST)?;

        let mut s = VkStream {
            entry, instance, device, queue, pool, cmd, fence, phys: physical, mem_props,
            width, height, clip: (0.0, 0.0, width as f32, height as f32),
            color: color.0, color_view, color_mem: color.1, depth: depth.0, depth_view, depth_mem: depth.1,
            resolve,
            pass, fb, desc_layout, desc_pool, layout,
            samples, ssaa, resolve_inited: false,
            p_main: out[0], p_main_nd: out[1], p_outline: out[2], p_add: out[3],
            sampler_cache: HashMap::new(),
            ubo, ubo_set, ubo_layout, first_frame: true,
            vbuf, vcap, verts: Vec::new(), runs: Vec::new(),
            readback, read_ready: true,
            textures: HashMap::new(), white: 0, label: format!("gpu-vk({dev_name})"),
            frames: 0, tris: 0, failed: false, fatal: None,
            ortho: false, depth_test: true,
        };
        // 1x1 白贴图：`tri_flat3`（无贴图三角形）与描边/加光层都用它。
        let white_rgba = vec![255u8, 255, 255, 255];
        let white_tex = Texture::new(1, 1, white_rgba).map_err(|e| format!("白贴图: {e}"))?;
        s.white = white_tex.id;
        let id = white_tex.id;
        s.upload_texture(&white_tex, id)?;

        let active = if ssaa {
            AaMode::Ssaa2
        } else if samples >= 8 {
            AaMode::Msaa8
        } else if samples >= 4 {
            AaMode::Msaa4
        } else {
            AaMode::Off
        };
        let actual = AaActual {
            active,
            // SSAA 不通过默认帧缓冲 MSAA，采样数报 0（与 GL 一致）；深度由超采样提供。
            samples: if ssaa { 0 } else { samples },
            depth_samples: if ssaa { 1 } else { samples },
            ssaa,
            note,
        };
        Ok((s, actual))
    }

    /// 裁剪空间顶点 `[x,y,z,w]` → 屏幕像素 `[sx,sy,inv]`，与 GL
    /// `gl_fixed::to_screen` / CPU `tri_clip_g` 逐项一致。
    /// 颜色 alpha 由调用方按 GL 口径归一化（纯色/uv3 强制 255）。
    fn push(&mut self, pipe: Pipe, tex: u64, a: [f32; 4], b: [f32; 4], c: [f32; 4],
            ua: f32, va: f32, ub: f32, vb: f32, uc: f32, vc: f32,
            c0: u32, c1: u32, c2: u32) {
        if self.failed {
            return;
        }
        let eps = 1e-4f32;
        if a[3] < eps || b[3] < eps || c[3] < eps {
            return;
        }
        let w = self.width as f32;
        let h = self.height as f32;
        let ortho = self.ortho;
        let to_screen = |p: [f32; 4]| -> [f32; 3] {
            let iw = 1.0 / p[3];
            [
                (p[0] * iw * 0.5 + 0.5) * w,
                (1.0 - (p[1] * iw * 0.5 + 0.5)) * h,
                // 透视 1/w；正交 0.5-0.5*(z/w)，相机背后压 0（见 screen_depth）。
                screen_depth(p, ortho),
            ]
        };
        let (sa, sb, sc) = (to_screen(a), to_screen(b), to_screen(c));
        let first = self.verts.len() as u32;
        for (p, uv, col) in [(sa, (ua, va), c0), (sb, (ub, vb), c1), (sc, (uc, vc), c2)] {
            self.verts.push(VkVert {
                pos: p,
                uv: [uv.0, uv.1],
                color: [(col >> 16) as u8, (col >> 8) as u8, col as u8, (col >> 24) as u8],
            });
        }
        if let Some(last) = self.runs.last_mut() {
            if last.tex == tex && last.pipe == pipe && last.first + last.count == first {
                last.count += 3;
                return;
            }
        }
        self.runs.push(Run { tex, pipe, first, count: 3 });
    }

    unsafe fn upload_texture(&mut self, tex: &Texture, id: u64) -> Result<(), String> {
        let size = (tex.width.max(1), tex.height.max(1));
        let (image, mem) = make_image(&self.device, &self.mem_props, size.0, size.1, COLOR_FORMAT,
            vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
            vk::SampleCountFlags::TYPE_1)?;
        let view = make_view(&self.device, image, COLOR_FORMAT, vk::ImageAspectFlags::COLOR)?;
        let sampler = self.sampler_for(tex.filter, tex.wrap)?;
        let set = self.device.allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.desc_pool).set_layouts(&[self.desc_layout]),
        ).map_err(|e| format!("vk 分配贴图描述符: {e}"))?[0];
        // 分离式描述符：binding0 只绑 image，binding1 只绑 sampler。
        let img_info = [vk::DescriptorImageInfo::default()
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
            .image_view(view)];
        let samp_info = [vk::DescriptorImageInfo::default().sampler(sampler)];
        let writes = [
            vk::WriteDescriptorSet::default()
                .dst_set(set).dst_binding(0)
                .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                .image_info(&img_info),
            vk::WriteDescriptorSet::default()
                .dst_set(set).dst_binding(1)
                .descriptor_type(vk::DescriptorType::SAMPLER)
                .image_info(&samp_info),
        ];
        self.device.update_descriptor_sets(&writes, &[]);

        // 上传：staging 缓冲 → image
        let bytes = (size.0 * size.1 * 4) as u64;
        let staging = Buffer::create(&self.device, &self.mem_props, bytes, vk::BufferUsageFlags::TRANSFER_SRC)?;
        std::ptr::copy_nonoverlapping(tex.rgba.as_ptr(), staging.ptr, bytes as usize);

        self.device.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty()).map_err(|e| format!("vk 重置命令: {e}"))?;
        self.device.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default()).map_err(|e| format!("vk 开始命令: {e}"))?;
        transition(&self.device, self.cmd, image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_WRITE, vk::ImageAspectFlags::COLOR);
        self.device.cmd_copy_buffer_to_image(self.cmd, staging.buf, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[vk::BufferImageCopy::default().image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1)).image_extent(vk::Extent3D { width: size.0, height: size.1, depth: 1 })]);
        transition(&self.device, self.cmd, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::SHADER_READ, vk::ImageAspectFlags::COLOR);
        self.device.end_command_buffer(self.cmd).map_err(|e| format!("vk 结束命令: {e}"))?;
        let cbs = [self.cmd];
        let submit = vk::SubmitInfo::default().command_buffers(&cbs);
        self.device.reset_fences(&[self.fence]).map_err(|e| format!("vk 重置栅栏: {e}"))?;
        self.device.queue_submit(self.queue, &[submit], self.fence).map_err(|e| format!("vk 提交贴图: {e}"))?;
        self.device.wait_for_fences(&[self.fence], true, u64::MAX).map_err(|e| format!("vk 等贴图: {e}"))?;
        self.device.destroy_buffer(staging.buf, None);
        self.device.free_memory(staging.mem, None);

        self.textures.insert(id, TexSlot { image, view, mem, set, size });
        Ok(())
    }

    unsafe fn sampler_for(&mut self, filter: FilterMode, wrap: WrapMode) -> Result<vk::Sampler, String> {
        let key = (filter as i32, wrap as i32);
        if let Some(s) = self.sampler_cache.get(&key) {
            return Ok(*s);
        }
        let f = match filter {
            FilterMode::Nearest => vk::Filter::NEAREST,
            FilterMode::Linear => vk::Filter::LINEAR,
        };
        let addr = match wrap {
            WrapMode::Clamp => vk::SamplerAddressMode::CLAMP_TO_EDGE,
            WrapMode::Repeat => vk::SamplerAddressMode::REPEAT,
        };
        let info = vk::SamplerCreateInfo::default()
            .mag_filter(f).min_filter(f).address_mode_u(addr).address_mode_v(addr).address_mode_w(addr)
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST);
        let s = self.device.create_sampler(&info, None).map_err(|e| format!("vk 建采样器: {e}"))?;
        self.sampler_cache.insert(key, s);
        Ok(s)
    }

    unsafe fn ensure_texture(&mut self, tex: &Texture) {
        if self.textures.contains_key(&tex.id) {
            return;
        }
        let r = self.upload_texture(tex, tex.id);
        if let Err(e) = r {
            eprintln!("[vk] 贴图上传失败 id={}: {e}", tex.id);
        }
    }

    unsafe fn record_and_read(&mut self, pixels: &mut [u32]) -> RfStats {
        let t0 = std::time::Instant::now();
        if self.failed {
            return RfStats::default();
        }
        // 顶点落盘
        let bytes = (self.verts.len() * VERT_STRIDE as usize) as u64;
        if bytes > self.vcap {
            self.device.destroy_buffer(self.vbuf.buf, None);
            self.device.free_memory(self.vbuf.mem, None);
            let cap = bytes.next_power_of_two();
            self.vbuf = match Buffer::create(&self.device, &self.mem_props, cap, vk::BufferUsageFlags::VERTEX_BUFFER) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("[vk] 顶点缓冲扩容失败: {e}");
                    return RfStats::default();
                }
            };
            self.vcap = cap;
        }
        std::ptr::copy_nonoverlapping(self.verts.as_ptr() as *const u8, self.vbuf.ptr, bytes as usize);
        // 宽高写入 UBO
        let wh = [self.width as f32, self.height as f32];
        std::ptr::copy_nonoverlapping(wh.as_ptr() as *const u8, self.ubo.ptr, 8);
        let ubo_info = vk::DescriptorBufferInfo::default().buffer(self.ubo.buf).range(8);
        let ubos = [ubo_info];
        let ubo_write = [vk::WriteDescriptorSet::default().dst_set(self.ubo_set).dst_binding(0).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&ubos)];
        self.device.update_descriptor_sets(&ubo_write, &[]);

        // 录制
        self.device.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty()).ok();
        let bi = vk::CommandBufferBeginInfo::default();
        if let Err(e) = self.device.begin_command_buffer(self.cmd, &bi) {
            self.fail(format!("begin_command_buffer: {e:?}"));
            return RfStats::default();
        }

        // 第一帧两张图都是 UNDEFINED：颜色→渲染目标，深度→深度附件。
        // 非 MSAA：帧末颜色被转到 TRANSFER_SRC 回读，下一帧再转回 ATTACHMENT。
        // MSAA：颜色是多采样附件，render pass 终态保持 COLOR_ATTACHMENT（resolve 走单独目标），
        // 因此后续帧不需要、也不能做 TRANSFER_SRC→ATTACHMENT 转换。
        if self.first_frame {
            transition(&self.device, self.cmd, self.color, vk::ImageLayout::UNDEFINED, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::ImageAspectFlags::COLOR);
            transition(&self.device, self.cmd, self.depth, vk::ImageLayout::UNDEFINED, vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::DEPTH_STENCIL_ATTACHMENT_WRITE, vk::ImageAspectFlags::DEPTH);
            self.first_frame = false;
        } else if self.samples <= 1 {
            transition(&self.device, self.cmd, self.color, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::ImageAspectFlags::COLOR);
        }

        // SSAA：渲染目标是逻辑尺寸的 factor 倍；UBO/顶点仍用逻辑 w/h（NDC 与视口无关）。
        let factor = if self.ssaa { SSAA_FACTOR } else { 1 };
        let rw = self.width * factor;
        let rh = self.height * factor;

        let mut clears = vec![
            vk::ClearValue { color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 0.0] } },
            vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 } },
        ];
        // MSAA resolve 附件 loadOp=DONT_CARE，给一个占位 clear 值以匹配附件数。
        if self.samples > 1 {
            clears.push(vk::ClearValue {
                color: vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 0.0] },
            });
        }
        let rp = vk::RenderPassBeginInfo::default()
            .render_pass(self.pass)
            .framebuffer(self.fb)
            .render_area(vk::Rect2D { offset: vk::Offset2D { x: 0, y: 0 }, extent: vk::Extent2D { width: rw, height: rh } })
            .clear_values(&clears);
        self.device.cmd_begin_render_pass(self.cmd, &rp, vk::SubpassContents::INLINE);

        let vp = vk::Viewport { x: 0.0, y: 0.0, width: rw as f32, height: rh as f32, min_depth: 0.0, max_depth: 1.0 };
        self.device.cmd_set_viewport(self.cmd, 0, &[vp]);
        // 裁剪矩形是逻辑像素矩形（可负、可超界）；x0/y0 与 x1/y1 分别夹到 [0,W]/[0,H]，
        // 与 gl_fixed::begin 的 scissor 计算一致。VK 原点在左上，y 不翻转。
        // SSAA 时偏移/尺寸乘 factor。
        let (cx0, cy0, cx1, cy1) = self.clip;
        let sx = (cx0.max(0.0).round() * factor as f32) as i32;
        let sy = (cy0.max(0.0).round() * factor as f32) as i32;
        let ex = (cx1.min(self.width as f32).round() * factor as f32) as i32;
        let ey = (cy1.min(self.height as f32).round() * factor as f32) as i32;
        if ex > sx && ey > sy {
            self.device.cmd_set_scissor(
                self.cmd, 0,
                &[vk::Rect2D {
                    offset: vk::Offset2D { x: sx, y: sy },
                    extent: vk::Extent2D { width: (ex - sx) as u32, height: (ey - sy) as u32 },
                }],
            );
        }

        let mut bound: Option<(Pipe, u64)> = None;
        for run in &self.runs {
            let key = (run.pipe, run.tex);
            if bound != Some(key) {
                let pipe = match run.pipe {
                    Pipe::Main => self.p_main,
                    Pipe::MainNoDepth => self.p_main_nd,
                    Pipe::Outline => self.p_outline,
                    Pipe::Add => self.p_add,
                };
                self.device.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, pipe);
                let set = self.textures.get(&run.tex).map(|t| t.set).unwrap_or_else(|| self.textures.get(&self.white).map(|t| t.set).unwrap());
                self.device.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[set, self.ubo_set], &[]);
                let off = run.first * VERT_STRIDE;
                let bufs = [self.vbuf.buf];
                self.device.cmd_bind_vertex_buffers(self.cmd, 0, &bufs, &[off as u64]);
                bound = Some(key);
            }
            self.device.cmd_draw(self.cmd, run.count, 1, 0, 0);
        }
        self.device.cmd_end_render_pass(self.cmd);

        // 回读源：MSAA 用 render pass 自动 resolve 后的单采样目标；SSAA 先 GPU 线性
        // blit 到 1× 下采样目标；普通路径直接回读颜色附件。三者都在 GPU 完成缩放，
        // 禁止 CPU 下采样。
        let read_src = if self.samples > 1 {
            // resolve 附件终态由 render pass 声明为 TRANSFER_SRC_OPTIMAL。
            self.resolve.as_ref().map(|(img, _, _)| *img).unwrap_or(self.color)
        } else if self.ssaa {
            let down = self.resolve.as_ref().map(|(img, _, _)| *img).unwrap_or(self.color);
            transition(
                &self.device, self.cmd, self.color,
                vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::ImageAspectFlags::COLOR,
            );
            let old_layout = if self.resolve_inited {
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL
            } else {
                vk::ImageLayout::UNDEFINED
            };
            transition(
                &self.device, self.cmd, down, old_layout,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::AccessFlags::TRANSFER_READ,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::ImageAspectFlags::COLOR,
            );
            let blit = vk::ImageBlit::default()
                .src_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .src_offsets([
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D { x: rw as i32, y: rh as i32, z: 1 },
                ])
                .dst_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .dst_offsets([
                    vk::Offset3D { x: 0, y: 0, z: 0 },
                    vk::Offset3D { x: self.width as i32, y: self.height as i32, z: 1 },
                ]);
            self.device.cmd_blit_image(
                self.cmd, self.color, vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                down, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[blit], vk::Filter::LINEAR,
            );
            transition(
                &self.device, self.cmd, down,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                vk::AccessFlags::TRANSFER_WRITE,
                vk::AccessFlags::TRANSFER_READ,
                vk::ImageAspectFlags::COLOR,
            );
            self.resolve_inited = true;
            down
        } else {
            transition(&self.device, self.cmd, self.color, vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::COLOR_ATTACHMENT_WRITE, vk::AccessFlags::TRANSFER_READ, vk::ImageAspectFlags::COLOR);
            self.color
        };

        self.device.cmd_copy_image_to_buffer(
            self.cmd, read_src, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, self.readback.buf,
            &[vk::BufferImageCopy::default().image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1)).image_extent(vk::Extent3D { width: self.width, height: self.height, depth: 1 })],
        );
        if let Err(e) = self.device.end_command_buffer(self.cmd) {
            self.fail(format!("end_command_buffer: {e:?}"));
            return RfStats::default();
        }
        let cbs = [self.cmd];
        let submit = vk::SubmitInfo::default().command_buffers(&cbs);
        // 提交前必须把上一帧已 signal 的 fence 复位（VUID-vkQueueSubmit-fence-00064：
        // 对已 signal 的 fence 提交会触发 device lost）。
        if let Err(e) = self.device.reset_fences(&[self.fence]) {
            self.fail(format!("reset_fences: {e:?}"));
            return RfStats::default();
        }
        if let Err(e) = self.device.queue_submit(self.queue, &[submit], self.fence) {
            self.fail(format!("queue_submit: {e:?}"));
            return RfStats::default();
        }
        if let Err(e) = self.device.wait_for_fences(&[self.fence], true, u64::MAX) {
            // ERROR_DEVICE_LOST 会在这里返回；打印具体码，不吞。
            self.fail(format!("wait_for_fences: {e:?}"));
            return RfStats::default();
        }
        // 非 coherent 的 cached 回读内存：GPU 写完后、CPU 读前必须 invalidate，
        // 否则可能读到旧缓存行（表现为整帧/局部陈旧像素）。
        if !self.readback.coherent {
            let range = vk::MappedMemoryRange::default()
                .memory(self.readback.mem)
                .offset(0)
                .size(vk::WHOLE_SIZE);
            if let Err(e) = self.device.invalidate_mapped_memory_ranges(&[range]) {
                self.fail(format!("invalidate 回读内存: {e:?}"));
                return RfStats::default();
            }
        }

        // 回读：VK 图第 0 行就是屏幕顶行，不使用 GL 那套翻行
        let w = self.width as usize;
        let h = self.height as usize;
        let src = std::slice::from_raw_parts(self.readback.ptr, w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let si = (y * w + x) * 4;
                let di = y * w + x;
                if di >= pixels.len() {
                    break;
                }
                if src[si + 3] == 0 {
                    continue;
                }
                pixels[di] = ((src[si] as u32) << 16) | ((src[si + 1] as u32) << 8) | src[si + 2] as u32;
            }
        }

        let us = t0.elapsed().as_micros() as u64;
        self.frames += 1;
        let tris = self.verts.len() as u64 / 3;
        self.tris += tris;
        RfStats {
            tris,
            pixels: (w * h) as u64,
            us,
            threads: 1,
            _pad: 0,
        }
    }
}

/// framebuffer 纯色三角把 alpha 掩码成 0；GL 固定管线把它当不透明 255。
fn force_opaque(col: u32) -> u32 {
    if (col >> 24) & 0xFF == 0 {
        col | 0xFF00_0000
    } else {
        col
    }
}

/// 裁剪空间顶点 `[x,y,z,w]` 的屏幕深度（越大越近），与 GL 固定管线
/// `gl_fixed` 各 `to_screen` 分支逐项一致：
/// * 透视（`ortho=false`）：`1/w`；
/// * 正交（`ortho=true`）：`0.5 - 0.5*(z/w)`（近→1、远→0）；
///   `z/w > 1`（相机背后，正交不做近平面裁剪）统一压到最远 `0.0`，
///   避免天空穹顶后半被当成“最近”而把后续几何整块判掉。
fn screen_depth(p: [f32; 4], ortho: bool) -> f32 {
    if ortho {
        let ndc = if p[3].abs() > 1e-6 { p[2] / p[3] } else { 0.0 };
        if ndc > 1.0 {
            0.0
        } else {
            (0.5 - 0.5 * ndc).clamp(0.0, 1.0)
        }
    } else {
        1.0 / p[3]
    }
}

impl GpuRaster for VkStream {
    fn name(&self) -> &str {
        &self.label
    }

    fn kind(&self) -> &'static str {
        "vk"
    }

    /// 正交/透视切换：只影响 `push` 里的深度构造（见 [`screen_depth`]）。
    fn set_ortho_projection(&mut self, on: bool) {
        self.ortho = on;
    }

    /// 深度测试开关。VK 深度状态在管线创建时固化（无运行期 depth-test 动态状态），
    /// 因此关闭时在各 `tri_*` 选管阶段改走既有 `Pipe::MainNoDepth`（不写深度）；
    /// 不新建管线、不改 render pass/附件配置。
    fn set_depth_test(&mut self, on: bool) {
        self.depth_test = on;
    }

    fn fatal_error(&mut self) -> Option<String> {
        self.fatal.clone()
    }

    fn begin(&mut self, width: i32, height: i32, _pixels: &[u32], clip: (f32, f32, f32, f32)) {
        if self.failed {
            return;
        }
        let w = width.max(1) as u32;
        let h = height.max(1) as u32;
        if w != self.width || h != self.height {
            // 离屏颜色/深度/帧缓冲/回读尺寸固定，窗口或内部分辨率变化时必须重建，
            // 否则 render area 超过 framebuffer 会触发校验错误甚至 device lost。
            if let Err(e) = unsafe { self.ensure_targets(w, h) } {
                self.fail(format!("重建离屏目标 {w}x{h} 失败: {e}"));
                return;
            }
        }
        self.clip = clip;
        self.verts.clear();
        self.runs.clear();
    }

    fn tri_flat3(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], c0: u32, c1: u32, c2: u32) {
        let w = self.white;
        // 深度测试关闭（2D 正交/精灵段）时不写深度，画序即层级。
        let pipe = if self.depth_test { Pipe::Main } else { Pipe::MainNoDepth };
        self.push(
            pipe, w, a, b, c, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0,
            force_opaque(c0), force_opaque(c1), force_opaque(c2),
        );
    }

    fn tri_uv(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], ua: f32, va: f32, ub: f32, vb: f32, uc: f32, vc: f32, tex: &Texture, tint: u32) {
        if self.failed {
            return;
        }
        unsafe { self.ensure_texture(tex) };
        // 与 GL tri_uv 完全一致：alpha=0 视为不透明但不写深度；
        // 仅 alpha==255 写深度；0<alpha<255 走混合且不写深度。
        let alpha = (tint >> 24) & 0xFF;
        let eff = if alpha == 0 { 255 } else { alpha };
        let col = (tint & 0x00FF_FFFF) | (eff << 24);
        // 与 GL 一致：仅不透明且深度测试开启时写深度；alpha<255 混合段不写深度。
        // depth_test=false（2D 精灵/正交）时一律走 MainNoDepth。
        let pipe = if self.depth_test && alpha == 255 {
            Pipe::Main
        } else {
            Pipe::MainNoDepth
        };
        self.push(pipe, tex.id, a, b, c, ua, va, ub, vb, uc, vc, col, col, col);
    }

    fn tri_uv3(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], ua: f32, va: f32, ub: f32, vb: f32, uc: f32, vc: f32, tex: &Texture, c0: u32, c1: u32, c2: u32, depth_write: bool) {
        if self.failed {
            return;
        }
        unsafe { self.ensure_texture(tex) };
        let (c0, c1, c2) = (force_opaque(c0), force_opaque(c1), force_opaque(c2));
        // depth_test=false 时忽略调用方的 depth_write，统一走不写深度的既有管线。
        let pipe = if self.depth_test && depth_write {
            Pipe::Main
        } else {
            Pipe::MainNoDepth
        };
        self.push(
            pipe, tex.id, a, b, c, ua, va, ub, vb, uc, vc, c0, c1, c2,
        );
    }

    fn tri_flat3_outline(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], color: u32) {
        let w = self.white;
        self.push(Pipe::Outline, w, a, b, c, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, color, color, color);
    }

    fn tri_flat3_add(&mut self, a: [f32; 4], b: [f32; 4], c: [f32; 4], color: u32) {
        let w = self.white;
        self.push(Pipe::Add, w, a, b, c, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, color, color, color);
    }

    fn end_frame(&mut self, pixels: &mut [u32]) -> RfStats {
        if self.failed || self.verts.is_empty() {
            self.verts.clear();
            self.runs.clear();
            return RfStats::default();
        }
        unsafe {
            let stats = self.record_and_read(pixels);
            self.verts.clear();
            self.runs.clear();
            stats
        }
    }
}

impl VkStream {
    /// 记录致命错误（device lost 等）：打印具体 VkResult 并置位，后续帧不再提交。
    fn fail(&mut self, msg: String) {
        eprintln!("[vk] 致命错误：{msg}");
        self.failed = true;
        if self.fatal.is_none() {
            self.fatal = Some(msg);
        }
    }

    /// 重建颜色/深度/resolve/帧缓冲/回读缓冲以匹配新逻辑尺寸（调用时无录制中的命令缓冲）。
    /// render pass 与管线按固定采样数/格式创建，尺寸变化时仍兼容，无需重建。
    unsafe fn ensure_targets(&mut self, w: u32, h: u32) -> Result<(), String> {
        let _ = self.device.device_wait_idle();
        self.device.destroy_framebuffer(self.fb, None);
        self.device.destroy_image_view(self.color_view, None);
        self.device.destroy_image_view(self.depth_view, None);
        self.device.destroy_image(self.color, None);
        self.device.free_memory(self.color_mem, None);
        self.device.destroy_image(self.depth, None);
        self.device.free_memory(self.depth_mem, None);
        if let Some((img, view, mem)) = self.resolve.take() {
            self.device.destroy_image_view(view, None);
            self.device.destroy_image(img, None);
            self.device.free_memory(mem, None);
        }
        self.device.destroy_buffer(self.readback.buf, None);
        self.device.free_memory(self.readback.mem, None);

        let factor = if self.ssaa { SSAA_FACTOR } else { 1 };
        let rw = w * factor;
        let rh = h * factor;
        let sample_flags = match self.samples {
            8 => vk::SampleCountFlags::TYPE_8,
            4 => vk::SampleCountFlags::TYPE_4,
            2 => vk::SampleCountFlags::TYPE_2,
            _ => vk::SampleCountFlags::TYPE_1,
        };
        let msaa = self.samples > 1;

        let color_usage = if msaa {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
        } else {
            vk::ImageUsageFlags::COLOR_ATTACHMENT
                | vk::ImageUsageFlags::TRANSFER_SRC
                | vk::ImageUsageFlags::TRANSFER_DST
        };
        let color = make_image(&self.device, &self.mem_props, rw, rh, COLOR_FORMAT, color_usage, sample_flags)?;
        let color_view = make_view(&self.device, color.0, COLOR_FORMAT, vk::ImageAspectFlags::COLOR)?;
        let depth = make_image(&self.device, &self.mem_props, rw, rh, DEPTH_FORMAT,
            vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT, sample_flags)?;
        let depth_view = make_view(&self.device, depth.0, DEPTH_FORMAT, vk::ImageAspectFlags::DEPTH)?;

        let resolve = if msaa || self.ssaa {
            let usage = if msaa {
                vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC
            } else {
                vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC
            };
            let img = make_image(&self.device, &self.mem_props, w, h, COLOR_FORMAT, usage,
                vk::SampleCountFlags::TYPE_1)?;
            let view = make_view(&self.device, img.0, COLOR_FORMAT, vk::ImageAspectFlags::COLOR)?;
            Some((img.0, view, img.1))
        } else {
            None
        };

        let mut attachments: Vec<vk::ImageView> = vec![color_view, depth_view];
        if let Some((_, rv, _)) = resolve {
            attachments.push(rv);
        }
        let fb = self.device.create_framebuffer(
            &vk::FramebufferCreateInfo::default()
                .render_pass(self.pass)
                .attachments(&attachments)
                .width(rw).height(rh).layers(1),
            None,
        ).map_err(|e| format!("vk 建 framebuffer: {e:?}"))?;
        let readback = Buffer::create_readback(&self.device, &self.mem_props, (w * h * 4) as u64,
            vk::BufferUsageFlags::TRANSFER_DST)?;

        self.color = color.0;
        self.color_view = color_view;
        self.color_mem = color.1;
        self.depth = depth.0;
        self.depth_view = depth_view;
        self.depth_mem = depth.1;
        self.resolve = resolve;
        self.fb = fb;
        self.readback = readback;
        self.width = w;
        self.height = h;
        self.first_frame = true;
        self.resolve_inited = false;
        Ok(())
    }
}

unsafe fn make_image(
    dev: &Device,
    props: &vk::PhysicalDeviceMemoryProperties,
    w: u32,
    h: u32,
    fmt: vk::Format,
    usage: vk::ImageUsageFlags,
    samples: vk::SampleCountFlags,
) -> Result<(vk::Image, vk::DeviceMemory), String> {
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(fmt)
        .extent(vk::Extent3D { width: w, height: h, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(samples)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(usage)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED);
    let img = dev.create_image(&info, None).map_err(|e| format!("vk 建图像: {e}"))?;
    let req = dev.get_image_memory_requirements(img);
    let ty = find_memory_type(props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)
        .or_else(|| find_memory_type(props, req.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE))
        .ok_or_else(|| "vk 找不到图像内存类型".to_string())?;
    let mem = dev.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None)
        .map_err(|e| format!("vk 分配图像内存: {e}"))?;
    dev.bind_image_memory(img, mem, 0).map_err(|e| format!("vk 绑定图像内存: {e}"))?;
    Ok((img, mem))
}

unsafe fn make_view(dev: &Device, img: vk::Image, fmt: vk::Format, aspect: vk::ImageAspectFlags) -> Result<vk::ImageView, String> {
    dev.create_image_view(
        &vk::ImageViewCreateInfo::default().image(img).view_type(vk::ImageViewType::TYPE_2D).format(fmt)
            .subresource_range(vk::ImageSubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 }),
        None,
    ).map_err(|e| format!("vk 建视图: {e}"))
}

unsafe fn make_pass(
    dev: &Device,
    color: vk::Format,
    depth: vk::Format,
    samples: vk::SampleCountFlags,
    msaa_resolve: bool,
) -> Result<vk::RenderPass, String> {
    // 附件 0=颜色（MSAA 时多采样、store DONT_CARE，由 resolve 附件落盘）；
    // 附件 1=深度（MSAA 时多采样）；附件 2=resolve（仅 MSAA，单采样，终态 TRANSFER_SRC）。
    let mut atts = vec![
        vk::AttachmentDescription::default().format(color).samples(samples)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(if msaa_resolve {
                vk::AttachmentStoreOp::DONT_CARE
            } else {
                vk::AttachmentStoreOp::STORE
            })
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL),
        vk::AttachmentDescription::default().format(depth).samples(samples)
            .load_op(vk::AttachmentLoadOp::CLEAR).store_op(vk::AttachmentStoreOp::DONT_CARE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE).stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL),
    ];
    if msaa_resolve {
        atts.push(
            vk::AttachmentDescription::default()
                .format(color)
                .samples(vk::SampleCountFlags::TYPE_1)
                .load_op(vk::AttachmentLoadOp::DONT_CARE)
                .store_op(vk::AttachmentStoreOp::STORE)
                .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
                .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .final_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL),
        );
    }

    let color_ref = [vk::AttachmentReference::default()
        .attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
    let depth_ref = vk::AttachmentReference::default()
        .attachment(1).layout(vk::ImageLayout::DEPTH_STENCIL_ATTACHMENT_OPTIMAL);
    let resolve_ref = if msaa_resolve {
        Some(vk::AttachmentReference::default()
            .attachment(2).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL))
    } else {
        None
    };
    let mut sub = vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color_ref)
        .depth_stencil_attachment(&depth_ref);
    if let Some(r) = &resolve_ref {
        sub = sub.resolve_attachments(std::slice::from_ref(r));
    }
    let dep = [vk::SubpassDependency::default()
        .src_subpass(vk::SUBPASS_EXTERNAL).dst_subpass(0)
        .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS)
        .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::EARLY_FRAGMENT_TESTS)];
    dev.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&atts).subpasses(&[sub]).dependencies(&dep), None)
        .map_err(|e| format!("vk 建渲染通道: {e}"))
}

unsafe fn make_module(dev: &Device, words: &[u32]) -> Result<vk::ShaderModule, String> {
    dev.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(words), None)
        .map_err(|e| format!("vk 建着色器模块: {e}"))
}

fn compile_wgsl(src: &str) -> Result<Vec<u32>, String> {
    use naga::back::spv;
    use naga::valid::{Capabilities, ValidationFlags, Validator};
    let module = naga::front::wgsl::parse_str(src).map_err(|e| format!("WGSL 解析: {e}"))?;
    let mut validator = Validator::new(ValidationFlags::all(), Capabilities::all());
    let info = validator.validate(&module).map_err(|e| format!("WGSL 校验: {e}"))?;
    let mut options = spv::Options::default();
    options.flags = spv::WriterFlags::empty();
    options.lang_version = (1, 3);
    spv::write_vec(&module, &info, &options, None).map_err(|e| format!("SPIR-V 生成: {e}"))
}

#[allow(clippy::too_many_arguments)]
unsafe fn make_pipeline(
    dev: &Device,
    pass: vk::RenderPass,
    layout: vk::PipelineLayout,
    vs: vk::ShaderModule,
    fs: vk::ShaderModule,
    cull: vk::CullModeFlags,
    depth_write: bool,
    add_blend: bool,
    blend_one: bool,
    cmp: vk::CompareOp,
    samples: vk::SampleCountFlags,
) -> Result<vk::Pipeline, String> {
    let vs_name = CString::new("vs").unwrap();
    let fs_name = CString::new("fs").unwrap();
    let stages = [
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(vs_name.as_c_str()),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(fs).name(fs_name.as_c_str()),
    ];
    let binding = [vk::VertexInputBindingDescription::default().binding(0).stride(VERT_STRIDE).input_rate(vk::VertexInputRate::VERTEX)];
    let attrs = [
        vk::VertexInputAttributeDescription::default().location(0).binding(0).format(vk::Format::R32G32B32_SFLOAT).offset(0),
        vk::VertexInputAttributeDescription::default().location(1).binding(0).format(vk::Format::R32G32_SFLOAT).offset(12),
        vk::VertexInputAttributeDescription::default().location(2).binding(0).format(vk::Format::R8G8B8A8_UNORM).offset(20),
    ];
    let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&binding).vertex_attribute_descriptions(&attrs);
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
    let vp_state = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
    let rs = vk::PipelineRasterizationStateCreateInfo::default()
        .polygon_mode(vk::PolygonMode::FILL).cull_mode(cull)
        .front_face(vk::FrontFace::COUNTER_CLOCKWISE).line_width(1.0);
    // G16：管线光栅化采样数必须与 MSAA 附件一致，否则校验错误/无抗锯齿。
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(samples);
    let ds = vk::PipelineDepthStencilStateCreateInfo::default()
        .depth_test_enable(true).depth_write_enable(depth_write).depth_compare_op(cmp).depth_bounds_test_enable(false);
    let blend = if add_blend {
        vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE).dst_color_blend_factor(vk::BlendFactor::ONE).color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE).dst_alpha_blend_factor(vk::BlendFactor::ONE).alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)
    } else if blend_one {
        vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)
    } else {
        vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::SRC_ALPHA).dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA).color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE).dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA).alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)
    };
    let cb = [blend];
    let cbs = vk::PipelineColorBlendStateCreateInfo::default().attachments(&cb);
    let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let dyn_state = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages).vertex_input_state(&vi).input_assembly_state(&ia)
        .viewport_state(&vp_state).rasterization_state(&rs).multisample_state(&ms)
        .depth_stencil_state(&ds).color_blend_state(&cbs).dynamic_state(&dyn_state)
        .render_pass(pass).subpass(0)
        .layout(layout);
    dev.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None)
        .map(|v| v[0])
        .map_err(|(_, e)| format!("vk 建管线: {e}"))
}

unsafe fn transition(
    dev: &Device,
    cmd: vk::CommandBuffer,
    img: vk::Image,
    from: vk::ImageLayout,
    to: vk::ImageLayout,
    src_access: vk::AccessFlags,
    dst_access: vk::AccessFlags,
    aspect: vk::ImageAspectFlags,
) {
    let barrier = vk::ImageMemoryBarrier::default()
        .old_layout(from).new_layout(to)
        .src_access_mask(src_access).dst_access_mask(dst_access)
        .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED).dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
        .image(img)
        .subresource_range(vk::ImageSubresourceRange { aspect_mask: aspect, base_mip_level: 0, level_count: 1, base_array_layer: 0, layer_count: 1 });
    dev.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::ALL_COMMANDS, vk::DependencyFlags::empty(), &[], &[], &[barrier]);
}

impl Drop for VkStream {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            self.device.destroy_pipeline(self.p_main, None);
            self.device.destroy_pipeline(self.p_main_nd, None);
            self.device.destroy_pipeline(self.p_outline, None);
            self.device.destroy_pipeline(self.p_add, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            for (_, t) in self.textures.drain() {
                self.device.destroy_image_view(t.view, None);
                self.device.destroy_image(t.image, None);
                self.device.free_memory(t.mem, None);
            }
            for (_, s) in self.sampler_cache.drain() {
                self.device.destroy_sampler(s, None);
            }
            self.device.destroy_framebuffer(self.fb, None);
            self.device.destroy_render_pass(self.pass, None);
            self.device.destroy_image_view(self.color_view, None);
            self.device.destroy_image_view(self.depth_view, None);
            self.device.destroy_image(self.color, None);
            self.device.destroy_image(self.depth, None);
            self.device.free_memory(self.color_mem, None);
            self.device.free_memory(self.depth_mem, None);
            if let Some((img, view, mem)) = self.resolve.take() {
                self.device.destroy_image_view(view, None);
                self.device.destroy_image(img, None);
                self.device.free_memory(mem, None);
            }
            self.device.destroy_buffer(self.vbuf.buf, None);
            self.device.free_memory(self.vbuf.mem, None);
            self.device.destroy_buffer(self.ubo.buf, None);
            self.device.free_memory(self.ubo.mem, None);
            self.device.destroy_buffer(self.readback.buf, None);
            self.device.free_memory(self.readback.mem, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_descriptor_set_layout(self.desc_layout, None);
            self.device.destroy_descriptor_set_layout(self.ubo_layout, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
            let _ = &self.entry;
            let _ = &self.phys;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msaa_picks_requested_when_both_attachments_support() {
        let bits = vk::SampleCountFlags::TYPE_1
            | vk::SampleCountFlags::TYPE_2
            | vk::SampleCountFlags::TYPE_4
            | vk::SampleCountFlags::TYPE_8;
        assert_eq!(choose_msaa_samples(bits, bits, 4), Some(4));
        assert_eq!(choose_msaa_samples(bits, bits, 8), Some(8));
    }

    #[test]
    fn msaa_downgrades_to_highest_common() {
        // 颜色支持 8，深度只到 4：请求 8 时降到 4。
        let color = vk::SampleCountFlags::TYPE_1
            | vk::SampleCountFlags::TYPE_2
            | vk::SampleCountFlags::TYPE_4
            | vk::SampleCountFlags::TYPE_8;
        let depth = vk::SampleCountFlags::TYPE_1
            | vk::SampleCountFlags::TYPE_2
            | vk::SampleCountFlags::TYPE_4;
        assert_eq!(choose_msaa_samples(color, depth, 8), Some(4));
        // 只支持 2 时请求 4 降到 2。
        let only2 = vk::SampleCountFlags::TYPE_1 | vk::SampleCountFlags::TYPE_2;
        assert_eq!(choose_msaa_samples(only2, only2, 4), Some(2));
    }

    #[test]
    fn msaa_none_when_only_single_sample() {
        let one = vk::SampleCountFlags::TYPE_1;
        assert_eq!(choose_msaa_samples(one, one, 4), None);
    }

    #[test]
    fn screen_depth_perspective_is_inv_w() {
        // 透视口径：深度恒为 1/w（越大越近），与 GL 一致。
        assert_eq!(screen_depth([0.0, 0.0, 0.0, 2.0], false), 0.5);
        assert_eq!(screen_depth([0.0, 0.0, 0.0, 4.0], false), 0.25);
        // 正交下 w=1 时透视旧口径会退化成常量 1，这里仅作对照：正交走 z 口径。
        assert_eq!(screen_depth([0.0, 0.0, 0.3, 1.0], false), 1.0);
    }

    #[test]
    fn screen_depth_ortho_monotonic_and_behind_camera_zero() {
        // 正交：z/w 越大（越远）深度越小，近→远单调递减；近平面 z/w=-1 → 1。
        let near = screen_depth([0.0, 0.0, -1.0, 1.0], true);
        let mid = screen_depth([0.0, 0.0, 0.0, 1.0], true);
        let far = screen_depth([0.0, 0.0, 0.5, 1.0], true);
        assert!((near - 1.0).abs() < 1e-6, "near={near}");
        assert!((mid - 0.5).abs() < 1e-6, "mid={mid}");
        assert!((far - 0.25).abs() < 1e-6, "far={far}");
        assert!(near > mid && mid > far, "正交深度必须随 z/w 单调递减");

        // 相机背后 z/w > 1：统一压到最远 0.0（不能被当成最近）。
        assert_eq!(screen_depth([0.0, 0.0, 1.0001, 1.0], true), 0.0);
        assert_eq!(screen_depth([0.0, 0.0, 10.0, 1.0], true), 0.0);

        // w 近零（异常输入）时按 z/w=0 处理，不产生 NaN/Inf。
        let deg = screen_depth([0.0, 0.0, 0.0, 0.0], true);
        assert!((deg - 0.5).abs() < 1e-6, "deg={deg}");
    }
}
