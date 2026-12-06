//! Wayland 表面缩放几何与 `wp_viewporter` 裁剪参数计算

/// Wayland 缓冲提交几何参数
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitGeometry {
    /// 实际提交的共享内存缓冲宽度（像素）
    pub buffer_width: u32,
    /// 实际提交的共享内存缓冲高度（像素）
    pub buffer_height: u32,
    /// 通过 `wl_surface.set_buffer_scale` 上报的缓冲缩放倍率
    pub buffer_scale: i32,
    /// 呈现到合成器的逻辑宽度（用于 `wp_viewport.set_destination` 与 `damage`）
    pub logical_width: i32,
    /// 呈现到合成器的逻辑高度（用于 `wp_viewport.set_destination` 与 `damage`）
    pub logical_height: i32,
}

/// 计算候选框提交至 Wayland 合成器时的缓冲尺寸与逻辑尺寸
///
/// # 设计原理
/// - 当合成器支持 `wp_viewporter` 时，保持 `buffer_scale = 1`，直接提交原始高分物理缓冲
///   并通过 `wp_viewport.set_destination(logical_w, logical_h)` 实现精确分数缩放（如 125%、150%）。
/// - 当合成器缺失 `wp_viewporter` 时，安全降级为整数 `set_buffer_scale`，并确保缓冲尺寸按倍率整除对齐。
pub fn compute_commit_geometry(
    width: u32,
    height: u32,
    int_scale: i32,
    fractional_scale: f32,
    has_viewport: bool,
) -> CommitGeometry {
    let w = width.max(1);
    let h = height.max(1);

    if has_viewport {
        let s = if fractional_scale.is_finite() {
            fractional_scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        let logical_w = ((w as f32) / s).round().max(1.0) as i32;
        let logical_h = ((h as f32) / s).round().max(1.0) as i32;
        return CommitGeometry {
            buffer_width: w,
            buffer_height: h,
            buffer_scale: 1,
            logical_width: logical_w,
            logical_height: logical_h,
        };
    }

    let scale = int_scale.max(1);
    let scale_u = scale as u32;
    let (effective_scale, aligned_w, aligned_h) = if w >= scale_u && h >= scale_u {
        (
            scale,
            (w / scale_u).saturating_mul(scale_u),
            (h / scale_u).saturating_mul(scale_u),
        )
    } else {
        (1, w, h)
    };
    let effective_scale_u = effective_scale as u32;
    CommitGeometry {
        buffer_width: aligned_w,
        buffer_height: aligned_h,
        buffer_scale: effective_scale,
        logical_width: (aligned_w / effective_scale_u).max(1) as i32,
        logical_height: (aligned_h / effective_scale_u).max(1) as i32,
    }
}
