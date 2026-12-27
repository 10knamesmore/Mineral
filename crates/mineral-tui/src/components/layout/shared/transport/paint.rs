//! 五行 Transport 面板:上边框状态 / 曲名 / 元数据 / 进度 / 下边框时间与控件。

use super::feedback::{ButtonAppearance, ControlButton, Heading, TransportBar};
use super::progress;
use super::view::TransportInput;

use mineral_model::AudioFormat;
use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::components::frame::FrameEnv;
use crate::components::layout::shared::marquee::MarqueeCtx;
use crate::components::layout::shared::text::{alias_span, center_bg, char_width, display_width};
use crate::render::color::lerp_color;
use crate::render::control_press::background as button_background;
use crate::render::theme::{Ink, Theme};
use crate::runtime::format::{format_ms, format_ms_opt};
use crate::runtime::playback::{Playback, PlaybackOrigin, PrefetchStage};

/// 标题窗口在绘制前确定，重复绘制不会重置跑马灯。
impl crate::components::lifecycle::Prepare for TransportBar {
    type Input<'a> = &'a Playback;

    /// 根据当前播放标题与布局更新自己的滚动起点。
    fn prepare(
        &mut self,
        area: Rect,
        playback: &Playback,
        cx: &mut crate::components::frame::PrepareCx<'_>,
    ) {
        let inner = Block::new().borders(Borders::ALL).inner(area);
        if !inner.is_empty()
            && let Some(song) = playback.track.as_ref()
        {
            crate::components::layout::shared::marquee::prepare_song(
                &mut self.title,
                song,
                inner.width,
                cx.frame.now,
            );
        }
    }
}

/// 渲染 Transport 面板到给定 [`Rect`]。
pub(crate) fn draw(
    frame: &mut Frame<'_>,
    area: Rect,
    input: TransportInput<'_>,
    feedback: &TransportBar,
    marquee: &MarqueeCtx<'_>,
    env: FrameEnv<'_>,
) {
    let pb = input.playback;
    let theme = env.theme;
    if area.width == 0 || area.height == 0 {
        return;
    }
    // 弱化色阶按实际背景现算:氛围场上贴场色保持成比例对比;无人铺 bg 的面采到
    // Reset 按 base 混合(text_alpha 不依赖氛围背景),ANSI 主题回落静态 token。
    let bg = center_bg(frame, area);
    let ink = theme.ink_over(bg);
    let border = lerp_color(
        fade_background(bg, theme),
        ink.faint,
        u64::from(input.border_opacity),
        1000,
    );
    let block = Block::new()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border));
    let inner = block.inner(area);
    if input.border_opacity > 0 {
        frame.render_widget(block, area);
    }

    paint_heading(frame, area, input, feedback, theme, ink);
    if area.height >= 2 {
        let control_bounds = paint_footer(frame, area, input, feedback, theme, ink);
        paint_controls(frame, area, pb, feedback, control_bounds, theme, ink);
    }

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let [now, meta, prog, _filler] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .areas(inner);

    paint_now(frame, now, pb, marquee, theme, ink);
    paint_meta(frame, meta, pb, ink);
    progress::draw(frame, prog, pb, env);
}

/// 按终端列宽裁切，留得下一列时用省略号提示；不切断宽字符。
fn clip_label(text: &str, limit: u16) -> String {
    if display_width(text) <= limit {
        return text.to_owned();
    }
    let mut clipped = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = char_width(ch);
        if used + width > limit.saturating_sub(1) {
            break;
        }
        clipped.push(ch);
        used += width;
    }
    if limit > 0 {
        clipped.push('…');
    }
    clipped
}

/// 两端信息共用边框内宽：音质靠右，标题只占左侧剩余列，不覆盖角或对方文字。
fn paint_heading(
    frame: &mut Frame<'_>,
    area: Rect,
    input: TransportInput<'_>,
    feedback: &TransportBar,
    theme: &Theme,
    ink: Ink,
) {
    let pb = input.playback;
    let available = area.width.saturating_sub(2);
    if available == 0 {
        return;
    }
    let (heading, opacity) = feedback.heading();
    let volume_opacity = if heading == Heading::Volume {
        opacity
    } else {
        0
    };
    let info_opacity = input
        .border_opacity
        .max(feedback.controls_opacity())
        .max(volume_opacity);
    if info_opacity == 0 {
        return;
    }
    let (heading_text, opacity) = match heading {
        Heading::Transport => (" transport ".to_owned(), opacity.min(input.border_opacity)),
        Heading::Volume => (format!(" vol {:>3}% ", pb.volume_pct), opacity),
    };
    let (badge, badge_color) = pb.play_origin.map_or(("fmt", ink.muted), |origin| {
        origin_badge(origin, theme, ink)
    });
    let (spec, spec_color) = media_spec(pb, theme, ink);
    let badge_width = display_width(badge);
    let minimum_right = badge_width + 1;
    let heading_width =
        display_width(" transport ").min(available.saturating_sub(minimum_right + 1));
    if heading_width > 0 && opacity > 0 {
        let heading_area = Rect::new(area.x.saturating_add(1), area.y, heading_width, 1);
        let bg = fade_background(center_bg(frame, heading_area), theme);
        frame.render_widget(
            Paragraph::new(clip_label(&heading_text, heading_width))
                .style(Style::new().fg(lerp_color(bg, theme.text, u64::from(opacity), 1000))),
            heading_area,
        );
    }

    let gap = u16::from(heading_width > 0);
    let right_width = available.saturating_sub(heading_width + gap);
    if right_width < badge_width {
        return;
    }
    let trailing = u16::from(right_width > badge_width + 1);
    let spec_width = right_width.saturating_sub(badge_width + 1 + trailing);
    let right_area = Rect::new(area.right() - 1 - right_width, area.y, right_width, 1);
    let bg = fade_background(center_bg(frame, right_area), theme);
    let style = |fg| Style::new().fg(lerp_color(bg, fg, u64::from(info_opacity), 1000));
    let right = Line::from(vec![
        Span::styled(badge, style(badge_color)),
        Span::raw(" "),
        Span::styled(clip_label(&spec, spec_width), style(spec_color)),
        Span::raw(" ".repeat(usize::from(trailing))),
    ]);
    frame.render_widget(
        Paragraph::new(right).alignment(Alignment::Right),
        right_area,
    );
}

/// 真彩背景直接混合，终端默认或 ANSI 背景沿用主题 base 的既有假设。
fn fade_background(sampled: Color, theme: &Theme) -> Color {
    if matches!(sampled, Color::Rgb(..)) {
        sampled
    } else {
        theme.base
    }
}

/// transport 顶行:居中显示当前曲名(无歌时 `—`),带别名时后缀暗色 ` (alias)`;
/// 溢出按 marquee 相位循环滚动(溢出时切片恰满行宽,居中对齐退化为贴满)。
fn paint_now(
    frame: &mut Frame<'_>,
    area: Rect,
    pb: &Playback,
    marquee: &MarqueeCtx<'_>,
    theme: &Theme,
    ink: Ink,
) {
    if area.height == 0 {
        return;
    }
    let name_style = Style::new().fg(theme.text).add_modifier(Modifier::BOLD);
    let line = match pb.track.as_ref() {
        None => Line::from(Span::styled("—", name_style)),
        Some(t) => {
            let mut spans = vec![Span::styled(t.name.clone(), name_style)];
            spans.extend(alias_span(t.alias.as_deref(), ink.muted));
            marquee.line(spans, &t.id.qualified(), area.width)
        }
    };
    frame.render_widget(Paragraph::new(line).alignment(Alignment::Center), area);
}

/// transport 第二行:`artist · album` 居中(弱化斜体)。
fn paint_meta(frame: &mut Frame<'_>, area: Rect, pb: &Playback, ink: Ink) {
    if area.height == 0 {
        return;
    }
    let artist = pb
        .track
        .as_ref()
        .and_then(|t| t.artists.first())
        .map_or("", |a| a.name.as_str());
    let album = pb
        .track
        .as_ref()
        .and_then(|t| t.album.as_ref())
        .map_or("", |a| a.name.as_str());
    let line = Line::from(clip_label(&format!("{artist} · {album}"), area.width))
        .style(Style::new().fg(ink.strong).add_modifier(Modifier::ITALIC));
    frame.render_widget(Paragraph::new(line).alignment(Alignment::Center), area);
}

/// 时间和预取状态随边框淡出，空出的列可供播放控件使用。
fn paint_footer(
    frame: &mut Frame<'_>,
    area: Rect,
    input: TransportInput<'_>,
    feedback: &TransportBar,
    theme: &Theme,
    ink: Ink,
) -> Option<(u16, u16)> {
    if input.border_opacity == 0 {
        return None;
    }
    let pb = input.playback;
    let elapsed = format!(" {} ", format_ms(pb.position_ms));
    let total = format!(" {} ", format_ms_opt(pb.duration_ms()));
    let left_width = u16::try_from(elapsed.len()).ok()?;
    let right_width = u16::try_from(total.len()).ok()?;
    let inner_width = area.width.saturating_sub(2);
    if inner_width < left_width + right_width + 1 {
        return None;
    }
    let bottom = area.bottom() - 1;
    let right_start = area.width - 1 - right_width;
    let elapsed_area = Rect::new(area.x + 1, bottom, left_width, 1);
    let opacity = u64::from(input.border_opacity);
    let tint = |frame: &mut Frame<'_>, rect, fg| {
        let bg = fade_background(center_bg(frame, rect), theme);
        Style::new().fg(lerp_color(bg, fg, opacity, 1000))
    };
    let mut elapsed_style = tint(frame, elapsed_area, theme.accent);
    let press_strength = feedback.elapsed_press_strength();
    if press_strength > 0 {
        elapsed_style = elapsed_style.bg(button_background(
            center_bg(frame, elapsed_area),
            press_strength,
            theme,
        ));
    }
    frame.render_widget(Paragraph::new(elapsed).style(elapsed_style), elapsed_area);
    let total_area = Rect::new(area.x + right_start, bottom, right_width, 1);
    let total_style = tint(frame, total_area, ink.strong);
    frame.render_widget(Paragraph::new(total).style(total_style), total_area);
    let mut left_limit = 1 + left_width + 1;
    let right_limit = right_start.saturating_sub(1);
    if let Some((glyph, color)) = prefetch_marker(pb.prefetch.stage(), theme, ink) {
        let play_start = ((area.width - 1) / 2).saturating_sub(1);
        let width = display_width(glyph) + 1;
        // 图标和尾随空格不占用居中播放键；两侧导航键按剩余空间显示。
        if play_start.saturating_sub(left_limit) >= width {
            let marker = Rect::new(area.x + left_limit, bottom, width, 1);
            let style = tint(frame, marker, color);
            frame.render_widget(Paragraph::new(format!("{glyph} ")).style(style), marker);
            left_limit += width;
        }
    }
    Some((left_limit, right_limit))
}

/// 四个按钮占下边框的局部列；播放图标始终落在面板几何中心附近。
/// 中间相位先让原边框退到背景，再让整组按钮从同一背景浮现。
fn paint_controls(
    frame: &mut Frame<'_>,
    area: Rect,
    pb: &Playback,
    feedback: &TransportBar,
    control_bounds: Option<(u16, u16)>,
    theme: &Theme,
    ink: Ink,
) {
    let opacity = feedback.controls_opacity();
    if !feedback.has_visible_buttons() || area.width < 3 {
        return;
    }
    let center = (area.width - 1) / 2;
    let bottom = area.bottom() - 1;
    let right_corner = area.width - 1;
    let (left_limit, right_limit) = control_bounds.unwrap_or((1, right_corner));
    let play_glyph = if pb.playing { "⏸" } else { "▶" };
    if center == 0 || center >= right_corner {
        return;
    }
    // 极窄面板只保留播放状态，不把括号或相邻按钮压在角上。
    if center <= 1
        || center + 1 >= right_corner
        || center - 1 < left_limit
        || center + 2 > right_limit
    {
        if center < left_limit || center >= right_limit {
            return;
        }
        paint_button(
            frame,
            Rect::new(area.x + center, bottom, 1, 1),
            Line::from(play_glyph),
            feedback.button(ControlButton::PlayPause),
            theme,
        );
        return;
    }
    let play_start = center - 1;
    if play_start > left_limit {
        paint_gap(
            frame,
            Rect::new(area.x + play_start - 1, bottom, 1, 1),
            opacity,
            theme,
        );
    }
    if play_start + 3 < right_limit {
        paint_gap(
            frame,
            Rect::new(area.x + play_start + 3, bottom, 1, 1),
            opacity,
            theme,
        );
    }
    paint_button(
        frame,
        Rect::new(area.x + play_start, bottom, 3, 1),
        Line::from(format!("[{play_glyph}]")),
        feedback.button(ControlButton::PlayPause),
        theme,
    );

    let gap = if area.width >= 60 {
        3
    } else if area.width >= 48 {
        2
    } else {
        1
    };
    let Some(prev_start) = play_start.checked_sub(3 + gap) else {
        return;
    };
    let next_start = play_start + 3 + gap;
    if prev_start < left_limit || next_start + 3 > right_limit {
        return;
    }
    if prev_start > left_limit {
        paint_gap(
            frame,
            Rect::new(area.x + prev_start - 1, bottom, 1, 1),
            opacity,
            theme,
        );
    }
    paint_gap(
        frame,
        Rect::new(area.x + prev_start + 3, bottom, gap, 1),
        opacity,
        theme,
    );
    paint_gap(
        frame,
        Rect::new(area.x + play_start + 3, bottom, gap, 1),
        opacity,
        theme,
    );
    for (start, label, button) in [
        (prev_start, "[⏮]", ControlButton::Previous),
        (next_start, "[⏭]", ControlButton::Next),
    ] {
        paint_button(
            frame,
            Rect::new(area.x + start, bottom, 3, 1),
            Line::from(Span::styled(label, Style::new().fg(ink.strong))),
            feedback.button(button),
            theme,
        );
    }
    let mode_start = next_start + 3 + gap;
    if next_start + 3 < right_limit {
        paint_gap(
            frame,
            Rect::new(
                area.x + next_start + 3,
                bottom,
                gap.min(right_limit - (next_start + 3)),
                1,
            ),
            opacity,
            theme,
        );
    }

    let room = right_limit.saturating_sub(mode_start);
    if room < 3 {
        return;
    }
    let (caption, reveal_progress, content_columns) = feedback.mode_caption();
    let glyph = caption.mode.glyph();
    let glyph_columns = display_width(glyph);
    let columns = content_columns.min(room - 2);
    if columns < glyph_columns {
        return;
    }
    let mode_area = Rect::new(area.x + mode_start, bottom, columns + 2, 1);
    if mode_start + mode_area.width < right_limit {
        paint_gap(
            frame,
            Rect::new(mode_area.right(), bottom, 1, 1),
            opacity,
            theme,
        );
    }
    let appearance = feedback.button(ControlButton::Mode);
    let bg = button_background(
        center_bg(frame, mode_area),
        appearance.press_strength,
        theme,
    );
    let mut spans = vec![Span::raw("["), Span::raw(glyph)];
    let mut used = glyph_columns;
    if caption.expanded && used < columns {
        spans.push(Span::raw(" "));
        used += 1;
        // 宽度动画只裁去未露出的列，不用省略号替换正在显现的文字。
        for (column, ch) in (0u16..).zip(caption.label().chars()) {
            if used >= columns {
                break;
            }
            let alpha = caption.label_opacity(column, reveal_progress);
            spans.push(Span::styled(
                ch.to_string(),
                Style::new().fg(lerp_color(bg, theme.text, u64::from(alpha), 1000)),
            ));
            used += 1;
        }
    }
    spans.push(Span::raw(" ".repeat(usize::from(columns - used))));
    spans.push(Span::raw("]"));
    paint_button(frame, mode_area, Line::from(spans), appearance, theme);
}

/// 空白间隔与按钮共享显隐相位，覆盖底线但不改变整体宽度。
fn paint_gap(frame: &mut Frame<'_>, area: Rect, opacity: u16, theme: &Theme) {
    let bg = fade_background(center_bg(frame, area), theme);
    paint_button(
        frame,
        area,
        Line::from(Span::styled(
            " ".repeat(usize::from(area.width)),
            Style::new().fg(bg),
        )),
        ButtonAppearance {
            opacity,
            press_strength: 0,
        },
        theme,
    );
}

/// 只覆盖按钮自己的列；按压底色随本键脉冲变化，静止时不覆盖原背景。
fn paint_button(
    frame: &mut Frame<'_>,
    area: Rect,
    line: Line<'_>,
    appearance: ButtonAppearance,
    theme: &Theme,
) {
    let sampled_bg = center_bg(frame, area);
    let bg = fade_background(sampled_bg, theme);
    let opacity = appearance.opacity;
    if opacity <= 500 {
        for x in area.left()..area.right() {
            if let Some(cell) = frame.buffer_mut().cell_mut((x, area.y)) {
                cell.set_fg(lerp_color(cell.fg, bg, u64::from(opacity) * 2, 1000));
            }
        }
        return;
    }
    let line = Line::from(
        line.spans
            .into_iter()
            .map(|span| {
                let fg = span.style.fg.unwrap_or(theme.text);
                Span::styled(
                    span.content,
                    span.style
                        .fg(lerp_color(bg, fg, u64::from(opacity - 500) * 2, 1000)),
                )
            })
            .collect::<Vec<_>>(),
    );
    let mut paragraph = Paragraph::new(line);
    if appearance.press_strength > 0 {
        let pressed_bg = button_background(sampled_bg, appearance.press_strength, theme);
        paragraph = paragraph.style(Style::new().bg(lerp_color(
            bg,
            pressed_bg,
            u64::from(opacity - 500) * 2,
            1000,
        )));
    }
    frame.render_widget(paragraph, area);
}

/// gapless prefetch 标记:字形 + 颜色;未预排 → `None`(不画)。
///
/// 拉取中用弱化的 `⇣`，就绪用绿色 `✓`；两个图标都占一列。
///
/// # Params:
///   - `stage`: 预排阶段(见 [`crate::runtime::playback::Prefetch::stage`])
///   - `theme`: 取色主题
///   - `ink`: 对实际背景现算的弱化色阶
///
/// # Return:
///   `(字形, 颜色)`;`Idle` 为 `None`。
fn prefetch_marker(stage: PrefetchStage, theme: &Theme, ink: Ink) -> Option<(&'static str, Color)> {
    match stage {
        PrefetchStage::Idle => None,
        PrefetchStage::Fetching => Some(("⇣", ink.muted)),
        PrefetchStage::Ready => Some(("✓", theme.green)),
    }
}

/// 当前音质文字与颜色；open 前展示未知值。
fn media_spec(pb: &Playback, theme: &Theme, ink: Ink) -> (String, Color) {
    pb.media_info
        .as_ref()
        .map(|info| {
            (
                fmt_spec_label(
                    info.format.as_ref(),
                    info.bit_depth,
                    pb.sample_rate_hz,
                    info.bitrate_bps,
                ),
                fmt_tier_color(
                    info.format.as_ref().is_some_and(AudioFormat::is_lossless),
                    info.bitrate_bps,
                    theme,
                    ink,
                ),
            )
        })
        .unwrap_or_else(|| ("—".to_owned(), ink.muted))
}

/// 把媒体格式、位深、采样率和码率拼成 fmt 段文本,如 `FLAC 24bit/96kHz 999kbps`。
fn fmt_spec_label(
    format: Option<&AudioFormat>,
    bit_depth: Option<u8>,
    sample_rate_hz: u32,
    bitrate_bps: Option<u32>,
) -> String {
    let mut parts = Vec::<String>::new();
    if let Some(f) = format {
        parts.push(f.to_string());
    }
    let mut specs = Vec::<String>::new();
    if let Some(bits) = bit_depth {
        specs.push(format!("{bits}bit"));
    }
    if let Some(khz) = fmt_sample_rate(sample_rate_hz) {
        specs.push(khz);
    }
    if !specs.is_empty() {
        parts.push(specs.join("/"));
    }
    if let Some(bps) = bitrate_bps {
        parts.push(format!("{}kbps", bps / 1000));
    }
    if parts.is_empty() {
        "—".to_owned()
    } else {
        parts.join(" ")
    }
}

/// 采样率(Hz)→ 紧凑 kHz 文本:`44100`→`44.1kHz`、`48000`→`48kHz`、`96000`→`96kHz`。
///
/// 整除 1000 显整数、否则留 1 位小数;`0`(未起播 / 未探出)→ `None`(调用方据此省略采样率段)。
///
/// # Params:
///   - `hz`: 采样率(Hz)
///
/// # Return:
///   kHz 文本,`0` 为 `None`。
fn fmt_sample_rate(hz: u32) -> Option<String> {
    if hz == 0 {
        return None;
    }
    let khz = f64::from(hz) / 1000.0;
    if hz.is_multiple_of(1000) {
        Some(format!("{khz:.0}kHz"))
    } else {
        Some(format!("{khz:.1}kHz"))
    }
}

/// 来源徽标:下载副本为绿色，临时缓存为蓝色；直接从本地或远端来源播放共用灰色圆圈。
///
/// # Params:
///   - `origin`: 当前在播音频的来源
///   - `theme`: 取色主题
///   - `ink`: 对实际背景现算的弱化色阶
///
/// # Return:
///   `(字形, 颜色)`。
fn origin_badge(origin: PlaybackOrigin, theme: &Theme, ink: Ink) -> (&'static str, Color) {
    match origin {
        PlaybackOrigin::Remote => ("○", ink.muted),
        PlaybackOrigin::Download => ("↓", theme.green),
        PlaybackOrigin::Cache => ("◆", theme.accent_2),
    }
}

/// 按 channel **实测**的格式(无损与否)+ 实际码率分 5 档配色。
///
/// 请求档位不表示实际媒体规格；展示只依据已知的格式与码率。
fn fmt_tier_color(lossless: bool, bitrate_bps: Option<u32>, theme: &Theme, ink: Ink) -> Color {
    match (lossless, bitrate_bps) {
        (true, Some(b)) if b >= 1_800_000 => theme.yellow, // Hi-Res 级无损(≈24bit/96k 起)
        (true, _) => theme.accent,                         // 无损(FLAC/WAV/APE/ALAC)
        (false, Some(b)) if b >= 320_000 => theme.green,   // 高码有损
        (false, Some(b)) if b >= 192_000 => theme.text,    // 中码
        _ => ink.muted,                                    // 低码 / 码率未知
    }
}
