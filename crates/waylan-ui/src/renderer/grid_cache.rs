//! 5 行网格展开面板静态底图分层缓存
//!
//! # 设计原理
//! - **实现初衷**：大面板最多包含 30 个候选项与滚动条，左右方向键在同行内切换选中项时，
//!   整张底图（卡片背景、所有未选中词条与序号、折叠按钮、滚动条）完全不变；
//!   此前每移动一次光标都全量重绘 30 格字形，造成不必要的高频光栅化开销。
//! - **核心优势**：按 `(候选摘要, 选中行, 主题, 样式, 字号, 缩放)` 缓存静态底图，
//!   同页同行内移动仅拷贝底图并重绘 1 个高亮单元格，大幅降低展开态交互延迟。
//! - **代价与局限**：额外常驻一张展开态画布像素副本（展开态闭合或切换主题/缩放时自动失效覆盖）。

use super::CandidateBoxRenderer;
use super::grid_layout::{GRID_COLS, GridDimensions, MAX_GRID_CAPACITY};
use super::layout::HitRegion;
use super::snapshot::compute_theme_hash;
use super::style::RendererStyle;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use waylan_core::Candidate;

/// 5 行网格展开面板静态底图缓存键
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct GridBaseCacheKey {
    pub candidates_hash: (u64, u64),
    pub selected_row: usize,
    pub theme_hash: u64,
    pub style: RendererStyle,
    pub font_size_bits: u32,
    pub scale_bits: u32,
}

/// 5 行网格展开面板静态底图缓存条目
pub(super) struct GridBaseCache {
    pub key: GridBaseCacheKey,
    pub dims: GridDimensions,
    pub canvas_w: u32,
    pub canvas_h: u32,
    /// 不含选中高亮块的静态底图 RGBA/Premultiplied 像素缓冲区
    pub base_pixels: Vec<u8>,
    pub base_regions: Vec<HitRegion>,
}

/// 计算网格候选切片（最多 30 项）的双独立 64 位摘要
fn compute_grid_candidates_hash(candidates: &[Candidate]) -> (u64, u64) {
    let mut h1 = DefaultHasher::new();
    let mut h2: u64 = 0xcbf2_9ce4_8422_2325;
    let slice = &candidates[..candidates.len().min(MAX_GRID_CAPACITY)];
    slice.len().hash(&mut h1);
    h2 = (h2 ^ slice.len() as u64).wrapping_mul(0x0100_0000_01b3);

    for cand in slice {
        cand.text.hash(&mut h1);
        cand.comment.hash(&mut h1);
        for &b in cand.text.as_bytes() {
            h2 = (h2 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
        }
        if let Some(ref c) = cand.comment {
            for &b in c.as_bytes() {
                h2 = (h2 ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
            }
        }
        h2 = (h2 ^ 0xff).wrapping_mul(0x0100_0000_01b3);
    }
    (h1.finish(), h2)
}

/// 基于当前渲染器配置与候选状态构建静态底图缓存键
pub(super) fn build_grid_cache_key(
    renderer: &CandidateBoxRenderer,
    candidates: &[Candidate],
    selected_index: usize,
) -> GridBaseCacheKey {
    GridBaseCacheKey {
        candidates_hash: compute_grid_candidates_hash(candidates),
        selected_row: selected_index / GRID_COLS,
        theme_hash: compute_theme_hash(&renderer.theme),
        style: renderer.style,
        font_size_bits: renderer.font_size.to_bits(),
        scale_bits: renderer.scale.to_bits(),
    }
}
