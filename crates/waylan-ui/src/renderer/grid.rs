//! 5 行网格大候选词面板渲染与布局模块
//!
//! 负责大面板展开状态下的 5 行 × 6 列网格候选词、右侧垂直滚动条、
//! 向上折叠箭头按钮的矢量绘制以及鼠标可点击区域计算。

use super::draw::{
    CardBackgroundParams, CollapseArrowParams, RoundedRectParams, ScrollbarParams,
    draw_card_background_at, draw_collapse_arrow, draw_rounded_rect, draw_scrollbar,
};
use super::grid_cache::{GridBaseCache, build_grid_cache_key};
use super::grid_layout::{
    GRID_COLS, GridDimensions, GridScrollbarParams, MAX_GRID_CAPACITY, compute_grid_col_starts,
    compute_grid_dimensions, compute_grid_scrollbar,
};
use super::layout::{CandidateHitTarget, HitRegion, HitRegionParams};
use super::{CandidateBoxRenderer, DrawTextOptions};
use crate::theme::{Color, UiTheme};
use tiny_skia::Pixmap;
use waylan_core::Candidate;

/// 单个网格候选项的绘制参数
struct GridItemDrawParams<'a> {
    cand: &'a Candidate,
    col: usize,
    item_x: f32,
    item_y: f32,
    item_w: f32,
    item_h: f32,
    baseline_y: f32,
    is_selected: bool,
    is_selected_row: bool,
    font_size: f32,
    scale: f32,
}

/// 网格项序号前缀绘制参数
struct GridIndexDrawParams<'a> {
    num_str: &'a str,
    x: f32,
    baseline_y: f32,
    font_size: f32,
    color: Color,
    scale: f32,
}

/// 网格折叠按钮几何参数
struct GridCollapseButtonParams {
    center_x: f32,
    top_y: f32,
    scale: f32,
}

/// 渲染 5 行展开大候选词网格面板（支持静态底图分层缓存与增量高亮叠绘）
pub fn render_grid_expanded_panel(
    renderer: &mut CandidateBoxRenderer,
    candidates: &[Candidate],
    selected_index: usize,
    regions: &mut Vec<HitRegion>,
) -> Option<Pixmap> {
    let s = renderer.scale.max(0.5);
    if candidates.is_empty() {
        return None;
    }

    let cache_key = build_grid_cache_key(renderer, candidates, selected_index);
    let (mut pixmap, dims) = if let Some(cached) = renderer.grid_base_cache.take()
        && cached.key == cache_key
    {
        let mut pixmap = renderer.allocate_pixmap(cached.canvas_w, cached.canvas_h)?;
        pixmap.data_mut().copy_from_slice(&cached.base_pixels);
        regions.extend_from_slice(&cached.base_regions);
        let dims = cached.dims;
        renderer.grid_base_cache = Some(cached);
        (pixmap, dims)
    } else {
        let dims = compute_grid_dimensions(renderer, candidates, selected_index, s);
        let align = (s.round() as u32).max(1);
        let clamped_w = dims.total_width.ceil().clamp(1.0, 4096.0) as u32;
        let clamped_h = dims.total_height.ceil().clamp(1.0, 2048.0) as u32;
        let canvas_w = clamped_w.div_ceil(align).saturating_mul(align);
        let canvas_h = clamped_h.div_ceil(align).saturating_mul(align);
        let mut pixmap = renderer.allocate_pixmap(canvas_w, canvas_h)?;

        // 绘制大面板圆角卡片背景
        draw_card_background_at(
            &mut pixmap,
            &renderer.theme,
            CardBackgroundParams {
                x: 0.0,
                y: 0.0,
                width: canvas_w as f32,
                height: canvas_h as f32,
                radius: renderer.theme.corner_radius.max(6.0) * s,
                stroke_width: 1.0 * s,
            },
        );

        let base_start = regions.len();
        render_grid_items(
            renderer,
            &mut pixmap,
            GridRenderContext {
                selected_index: usize::MAX,
                candidates,
                dims: &dims,
                regions,
            },
        );
        render_grid_controls(renderer, &mut pixmap, &dims, regions);

        renderer.grid_base_cache = Some(GridBaseCache {
            key: cache_key,
            dims,
            canvas_w,
            canvas_h,
            base_pixels: pixmap.data().to_vec(),
            base_regions: regions[base_start..].to_vec(),
        });
        (pixmap, dims)
    };

    draw_selected_grid_cell(renderer, &mut pixmap, candidates, selected_index, &dims);
    Some(pixmap)
}

/// 在静态底图之上叠绘当前选中单元格的高亮圆角背景与反白文字
fn draw_selected_grid_cell(
    renderer: &mut CandidateBoxRenderer,
    pixmap: &mut Pixmap,
    candidates: &[Candidate],
    selected_index: usize,
    dims: &GridDimensions,
) {
    let Some(cand) = candidates.get(selected_index) else {
        return;
    };
    if selected_index >= MAX_GRID_CAPACITY {
        return;
    }
    let s = dims.s;
    let font_size = renderer.font_size * s;
    let col_starts = compute_grid_col_starts(dims.padding_h, &dims.col_widths, 8.0 * s);
    let row = selected_index / GRID_COLS;
    let col = selected_index % GRID_COLS;
    let item_x = col_starts[col];
    let item_y = dims.padding_v + row as f32 * dims.row_height;
    let item_w = dims.col_widths[col];
    let item_h = dims.row_height;
    let baseline_y = item_y + (item_h + font_size * 0.72) / 2.0;

    // 若主题高亮底色存在半透明，先用背景色覆盖单元格，避免静态底图上的未选中文字透出重影
    if renderer.theme.highlight_badge.a < 0.99 {
        draw_rounded_rect(
            pixmap,
            RoundedRectParams {
                x: item_x,
                y: item_y + 2.0 * s,
                w: item_w,
                h: item_h - 4.0 * s,
                r: 4.0 * s,
            },
            renderer.theme.background,
        );
    }

    draw_grid_item(
        renderer,
        pixmap,
        &GridItemDrawParams {
            cand,
            col,
            item_x,
            item_y,
            item_w,
            item_h,
            baseline_y,
            is_selected: true,
            is_selected_row: row == dims.selected_row,
            font_size,
            scale: s,
        },
    );
}

/// 网格项渲染上下文参数对象
struct GridRenderContext<'a, 'b> {
    selected_index: usize,
    candidates: &'a [Candidate],
    dims: &'a GridDimensions,
    regions: &'b mut Vec<HitRegion>,
}

/// 渲染网格内所有候选词项
fn render_grid_items(
    renderer: &mut CandidateBoxRenderer,
    pixmap: &mut Pixmap,
    ctx: GridRenderContext<'_, '_>,
) {
    let s = ctx.dims.s;
    let font_size = renderer.font_size * s;
    let col_gap = 8.0 * s;

    let col_starts = compute_grid_col_starts(ctx.dims.padding_h, &ctx.dims.col_widths, col_gap);

    for (idx, cand) in ctx.candidates.iter().take(MAX_GRID_CAPACITY).enumerate() {
        let row = idx / GRID_COLS;
        let col = idx % GRID_COLS;
        let item_x = col_starts[col];
        let item_y = ctx.dims.padding_v + row as f32 * ctx.dims.row_height;
        let item_w = ctx.dims.col_widths[col];
        let item_h = ctx.dims.row_height;

        let is_selected = idx == ctx.selected_index;
        let baseline_y = item_y + (item_h + font_size * 0.72) / 2.0;
        draw_grid_item(
            renderer,
            pixmap,
            &GridItemDrawParams {
                cand,
                col,
                item_x,
                item_y,
                item_w,
                item_h,
                baseline_y,
                is_selected,
                is_selected_row: row == ctx.dims.selected_row,
                font_size,
                scale: s,
            },
        );

        ctx.regions.push(HitRegion::new(HitRegionParams {
            x: item_x,
            y: item_y,
            width: item_w,
            height: item_h,
            target: CandidateHitTarget::Select(idx),
        }));
    }
}

/// 绘制单个网格候选词项（高亮底色、序号前缀与候选文本）
fn draw_grid_item(
    renderer: &mut CandidateBoxRenderer,
    pixmap: &mut Pixmap,
    params: &GridItemDrawParams<'_>,
) {
    let s = params.scale;

    if params.is_selected {
        draw_grid_item_highlight(pixmap, &renderer.theme, params);
    }

    let mut cur_x = params.item_x + 4.0 * s;

    if params.is_selected_row {
        cur_x = draw_grid_selected_row_index(renderer, pixmap, params, cur_x);
    }

    let text_color = resolve_grid_text_color(
        &renderer.theme,
        params.is_selected,
        renderer.theme.candidate_text,
    );
    let display_text = renderer.display_text(params.cand);
    renderer.draw_text(
        pixmap,
        DrawTextOptions {
            text: &display_text,
            x: cur_x,
            y: params.baseline_y,
            size: params.font_size,
            color: text_color,
        },
    );
}

/// 绘制网格当前选中行内的序号前缀，并返回候选文本的起始横坐标
fn draw_grid_selected_row_index(
    renderer: &mut CandidateBoxRenderer,
    pixmap: &mut Pixmap,
    params: &GridItemDrawParams<'_>,
    cur_x: f32,
) -> f32 {
    let num_str = renderer.index_label(params.col);
    let num_color = resolve_grid_text_color(
        &renderer.theme,
        params.is_selected,
        renderer.theme.index_text,
    );
    draw_grid_index(
        renderer,
        pixmap,
        &GridIndexDrawParams {
            num_str: &num_str,
            x: cur_x,
            baseline_y: params.baseline_y,
            font_size: params.font_size,
            color: num_color,
            scale: params.scale,
        },
    )
}

/// 绘制网格选中项的高亮圆角底色
fn draw_grid_item_highlight(pixmap: &mut Pixmap, theme: &UiTheme, params: &GridItemDrawParams<'_>) {
    draw_rounded_rect(
        pixmap,
        RoundedRectParams {
            x: params.item_x,
            y: params.item_y + 2.0 * params.scale,
            w: params.item_w,
            h: params.item_h - 4.0 * params.scale,
            r: 4.0 * params.scale,
        },
        theme.highlight_badge,
    );
}

/// 绘制网格项序号前缀并返回候选文本的起始横坐标
fn draw_grid_index(
    renderer: &mut CandidateBoxRenderer,
    pixmap: &mut Pixmap,
    params: &GridIndexDrawParams<'_>,
) -> f32 {
    if params.num_str.is_empty() {
        return params.x;
    }
    let num_w = renderer.measure_text(params.num_str, params.font_size * 0.85);
    renderer.draw_text(
        pixmap,
        DrawTextOptions {
            text: params.num_str,
            x: params.x,
            y: params.baseline_y,
            size: params.font_size * 0.85,
            color: params.color,
        },
    );
    params.x + num_w + 4.0 * params.scale
}

/// 依据选中态解析网格文本的前景色（选中高亮，否则使用常规配色）
fn resolve_grid_text_color(theme: &UiTheme, is_selected: bool, normal_color: Color) -> Color {
    if is_selected {
        theme.highlight_text
    } else {
        normal_color
    }
}

/// 渲染右侧折叠箭头、动态指示滚动条及上下翻页命中区域
fn render_grid_controls(
    renderer: &CandidateBoxRenderer,
    pixmap: &mut Pixmap,
    dims: &GridDimensions,
    regions: &mut Vec<HitRegion>,
) {
    let s = dims.s;
    let ctrl_center_x = dims.total_width - 14.0 * s;
    let ctrl_top_y = dims.padding_v + 12.0 * s;

    // 绘制向上折叠箭头并记录折叠按钮点击区域
    draw_grid_collapse_button(
        pixmap,
        &renderer.theme,
        &GridCollapseButtonParams {
            center_x: ctrl_center_x,
            top_y: ctrl_top_y,
            scale: s,
        },
        regions,
    );

    // 绘制右侧细长动态滚动条滑块
    let scrollbar = compute_grid_scrollbar(dims, ctrl_top_y, s);
    draw_grid_scrollbar(pixmap, &renderer.theme, &scrollbar);

    // 注册右侧上下滚动区域为上一页与下一页点击目标
    register_grid_scroll_regions(regions, &scrollbar, ctrl_center_x);
}

/// 绘制向上折叠箭头并登记折叠按钮命中区域
fn draw_grid_collapse_button(
    pixmap: &mut Pixmap,
    theme: &UiTheme,
    params: &GridCollapseButtonParams,
    regions: &mut Vec<HitRegion>,
) {
    draw_collapse_arrow(
        pixmap,
        &CollapseArrowParams {
            center_x: params.center_x,
            center_y: params.top_y,
            size: 10.0 * params.scale,
            color: theme.index_text,
        },
    );
    regions.push(HitRegion::new(HitRegionParams {
        x: params.center_x - 10.0 * params.scale,
        y: params.top_y - 10.0 * params.scale,
        width: 20.0 * params.scale,
        height: 20.0 * params.scale,
        target: CandidateHitTarget::ToggleExpand,
    }));
}

/// 绘制右侧细长动态滚动条滑块
fn draw_grid_scrollbar(pixmap: &mut Pixmap, theme: &UiTheme, params: &GridScrollbarParams) {
    draw_scrollbar(
        pixmap,
        ScrollbarParams {
            x: params.scroll_x,
            y: params.thumb_y,
            width: 3.0 * params.scale,
            height: params.thumb_h,
            radius: 1.5 * params.scale,
        },
        theme.border,
    );
}

/// 注册右侧上下滚动区域为上一页与下一页点击目标
fn register_grid_scroll_regions(
    regions: &mut Vec<HitRegion>,
    params: &GridScrollbarParams,
    ctrl_center_x: f32,
) {
    let half_scroll_h = params.scroll_h * 0.5;
    regions.push(HitRegion::new(HitRegionParams {
        x: ctrl_center_x - 10.0 * params.scale,
        y: params.scroll_y,
        width: 20.0 * params.scale,
        height: half_scroll_h,
        target: CandidateHitTarget::PrevPage,
    }));
    regions.push(HitRegion::new(HitRegionParams {
        x: ctrl_center_x - 10.0 * params.scale,
        y: params.scroll_y + half_scroll_h,
        width: 20.0 * params.scale,
        height: half_scroll_h,
        target: CandidateHitTarget::NextPage,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_grid_base_cache_hit_and_invalidation() {
        let mut renderer = CandidateBoxRenderer::new(UiTheme::light());
        let candidates: Vec<Candidate> = (0..12)
            .map(|i| Candidate::new(format!("词{i}"), "ci", 100 - i as u32))
            .collect();

        let mut regions1 = Vec::new();
        let p1 = render_grid_expanded_panel(&mut renderer, &candidates, 0, &mut regions1).unwrap();
        assert!(renderer.grid_base_cache.is_some());
        let cached_ptr = renderer
            .grid_base_cache
            .as_ref()
            .unwrap()
            .base_pixels
            .as_ptr();

        // 同页同行内移动 selected_index (0 -> 2)，应命中同一份静态底图缓冲且高亮像素发生变化
        let mut regions2 = Vec::new();
        let p2 = render_grid_expanded_panel(&mut renderer, &candidates, 2, &mut regions2).unwrap();
        assert_eq!(
            renderer
                .grid_base_cache
                .as_ref()
                .unwrap()
                .base_pixels
                .as_ptr(),
            cached_ptr
        );
        assert_eq!(regions1.len(), regions2.len());
        assert_ne!(p1.data(), p2.data(), "高亮单元格移动后像素应变化");

        // 更改缩放应立即失效静态底图缓存
        renderer.set_scale(1.5);
        assert!(renderer.grid_base_cache.is_none());
    }
}
