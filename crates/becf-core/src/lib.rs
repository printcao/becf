//! becf-core：引擎的数学、像素、文字与 3D 基础层。
//! 这一层不依赖窗口、不依赖平台，可被编辑器 / 运行时 / 工具共用。

pub mod color;
pub mod dpi_layout;
pub mod framebuffer;
pub mod math;
pub mod mesh;
pub mod raster_ext;
pub mod render_report;
pub mod text;
pub mod text_sdf;
pub mod texture;

pub mod prelude {
    pub use crate::color::*;
    pub use crate::framebuffer::Framebuffer;
    pub use crate::math::*;
    pub use crate::mesh::{Camera, Mesh};
    pub use crate::text::FontSet;
    pub use crate::texture::{FilterMode, Texture, WrapMode};
}

/// 引擎版本，写进日志和 exe 属性。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// becf 的引擎标识（打包清单里用）。
pub const ENGINE_ID: &str = "becf";

/// 开发态目录解析：**禁止把构建机绝对路径编进二进制**。
///
/// 禁止手写构建机绝对路径，也避免 `env!("CARGO_MANIFEST_DIR")` 把编译期路径展开进
/// 二进制、在正式包 `.rdata` 里留下构建机指纹。这里统一走运行期相对解析，顺序：
/// 1. 显式环境变量（调用方传入的那个，如 `BECF_LOG_DIR`）；
/// 2. `<cwd>/<rel>` 存在则用；
/// 3. `<exe_dir>/<rel>` 存在则用；
/// 4. 兜底 `<exe_dir>/<rel>`（不存在也不编死路径，让调用方自己处理）。
pub fn dev_dir(env_var: Option<&str>, rel: &str) -> std::path::PathBuf {
    use std::path::PathBuf;
    if let Some(name) = env_var {
        if let Some(v) = std::env::var_os(name) {
            return PathBuf::from(v);
        }
    }
    let relp = PathBuf::from(rel);
    if relp.is_dir() {
        return relp;
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join(&relp);
            if cand.is_dir() {
                return cand;
            }
            // 逐级上溯，兼容 target\release\becf.exe 这种深层布局。
            let mut cur = Some(dir);
            while let Some(d) = cur {
                let c = d.join(&relp);
                if c.is_dir() {
                    return c;
                }
                cur = d.parent();
            }
            return dir.join(&relp);
        }
    }
    relp
}

/// 引擎显示名。
pub const ENGINE_NAME: &str = "b引擎 (BECF)";
