//! 在固定封面区域交叉渐变歌单与选中曲目图片，并预热两端稳定尺寸；两端本来就是同一
//! 张封面时没有可看的渐变，直接沿用稳态成品图。

use mineral_model::MediaUrl;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;

use super::NowPlayingView;
use crate::image::{BlendStyle, ImageContent, ImageRenderPhase};
use crate::render::color::lerp_color;
use crate::render::theme::Theme;

use super::main_cover;

/// 绘制视图切换中的主封面。页面飞行层接管时，调用方必须跳过本函数。
///
/// # Params:
///   - `area`: 详情面板完整区域
///   - `progress`: 与左栏共用的缓动千分比，0 为歌单、1000 为曲目，不随方向交换
pub(super) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &NowPlayingView<'_>,
    theme: &Theme,
    progress: u16,
) {
    let Some([cover_area, _, _]) = main_cover::sections(area) else {
        return;
    };
    let from = &state.input.collection_cover;
    let to = state
        .input
        .track
        .and_then(|track| track.data.song.cover_url.as_ref());
    // 两端本来就是同一张封面(URL 相同,或 Netease 那种同图多 URL 的内容指纹相同)时没有
    // 可看的交叉渐变:按稳态贴成品图,免得中途把已经清晰的图退回 halfblock 再闪回来。
    if same_picture(state, from.as_ref(), to) {
        state.images.render_main_cover(
            ImageContent::Display { url: from.as_ref() },
            cover_area,
            frame.buffer_mut(),
            ImageRenderPhase::Stable,
            &state.panel.glow,
            None,
        );
        return;
    }

    if let (Some(from), Some(to)) = (&from, &to)
        && state.images.contains_decoded(from)
        && state.images.contains_decoded(to)
    {
        state.images.render_main_cover(
            ImageContent::Blend {
                from,
                to,
                progress,
                style: BlendStyle::Fade,
                // 视图切换没有推进档位:两端是同一首歌 / 两张不同选中项的封面。
                advance: None,
            },
            cover_area,
            frame.buffer_mut(),
            ImageRenderPhase::Stable,
            &state.panel.glow,
            None,
        );
    } else {
        // Blend 缺一张完整图时会直接显示目标图；分开绘制可保留真实 preview，
        // 并让没有可用像素的一端渐变到当前背景。
        state
            .images
            .paint_glow(&state.panel.glow, cover_area, frame.buffer_mut(), None, 1.0);
        let cover_area = state.images.browse_cover_area(cover_area);
        let square = state.images.square_area(cover_area);
        if state.images.is_kitty() {
            state.images.render_motion(square, frame.buffer_mut());
            return;
        }
        let from = cover_cells(state, cover_area, from.as_ref());
        let to = cover_cells(state, cover_area, to);
        fade_available_cells(frame.buffer_mut(), square, &from, &to, progress, theme);
    }
}

/// 两端是不是同一张封面:都没有、URL 相同,或已解码像素判为同一张图。
pub(super) fn same_picture(
    state: &NowPlayingView<'_>,
    from: Option<&MediaUrl>,
    to: Option<&MediaUrl>,
) -> bool {
    match (from, to) {
        (None, None) => true,
        (Some(from), Some(to)) => *from == *to || state.images.same_picture(from, to),
        _ => false,
    }
}

/// 使用与稳态一致的几何获取真实图片或 preview；无图保持空 cell。
fn cover_cells(state: &NowPlayingView<'_>, area: Rect, url: Option<&MediaUrl>) -> Buffer {
    let mut cells = Buffer::empty(area);
    state.images.render(
        ImageContent::Display { url },
        area,
        &mut cells,
        ImageRenderPhase::Resizing,
    );
    cells
}

/// 对图片引擎产出的 halfblock 上下像素分别插值；两端都没画图的格子保留背景。
fn fade_available_cells(
    target: &mut Buffer,
    area: Rect,
    from: &Buffer,
    to: &Buffer,
    progress: u16,
    theme: &Theme,
) {
    let area = area.intersection(target.area);
    for y in area.top()..area.bottom() {
        for x in area.left()..area.right() {
            let from = from.cell((x, y)).filter(|cell| cell.symbol() == "▀");
            let to = to.cell((x, y)).filter(|cell| cell.symbol() == "▀");
            if from.is_none() && to.is_none() {
                continue;
            }
            let Some(cell) = target.cell_mut((x, y)) else {
                continue;
            };
            let background = match cell.bg {
                Color::Reset => theme.base,
                color => color,
            };
            let (from_top, from_bottom) = from.map_or((background, background), |c| (c.fg, c.bg));
            let (to_top, to_bottom) = to.map_or((background, background), |c| (c.fg, c.bg));
            cell.set_symbol("▀")
                .set_fg(lerp_color(from_top, to_top, u64::from(progress), 1000))
                .set_bg(lerp_color(
                    from_bottom,
                    to_bottom,
                    u64::from(progress),
                    1000,
                ));
        }
    }
}
