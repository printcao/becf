//! 最小物理集：AABB 重叠查询（机关 / 触发区判定）。
//!
//! 只做轴对齐盒体的相交测试，不做刚体动力学；角色移动碰撞由游戏层按
//! 自身半径与场景 AABB 解析（见 becf-engine）。这样 SF 不承载玩法，
//! 只提供可被私有语句 / C ABI 复用的通用几何原语。

/// 两个角点定义的 AABB：`min` 与 `max` 各 3 个分量（x,y,z）。
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SfAabb {
    pub min: [f32; 3],
    pub max: [f32; 3],
}

impl SfAabb {
    pub fn new(min: [f32; 3], max: [f32; 3]) -> Self {
        Self { min, max }
    }

    /// 点是否在盒内（含边界）。
    pub fn contains_point(&self, p: [f32; 3]) -> bool {
        p[0] >= self.min[0]
            && p[0] <= self.max[0]
            && p[1] >= self.min[1]
            && p[1] <= self.max[1]
            && p[2] >= self.min[2]
            && p[2] <= self.max[2]
    }
}

/// 两个 AABB 是否重叠。入参为 6 分量数组 `[min.x,min.y,min.z,max.x,max.y,max.z]`。
/// 任一轴严格分离即不重叠；边界相接算重叠。
pub fn aabb_overlap(a: &[f32; 6], b: &[f32; 6]) -> bool {
    a[0] <= b[3]
        && a[3] >= b[0]
        && a[1] <= b[4]
        && a[4] >= b[1]
        && a[2] <= b[5]
        && a[5] >= b[2]
}

/// C ABI：1=重叠，0=不重叠；空指针返回 -1。
#[no_mangle]
pub extern "C" fn sf_physics_aabb_overlap(a: *const SfAabb, b: *const SfAabb) -> i32 {
    if a.is_null() || b.is_null() {
        return -1;
    }
    let (a, b) = unsafe { (&*a, &*b) };
    let aa = [a.min[0], a.min[1], a.min[2], a.max[0], a.max[1], a.max[2]];
    let bb = [b.min[0], b.min[1], b.min[2], b.max[0], b.max[1], b.max[2]];
    if aabb_overlap(&aa, &bb) {
        1
    } else {
        0
    }
}
