//! 频谱面板呈现：绘制外框，并按配置风格选择内区画法。

use crate::config::SpectrumStyle;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::widgets::{Block, BorderType, Borders};

use super::super::{SpectrumPreparation, SpectrumState};
use super::{bars, scope, terrain, waterfall};
use crate::components::layout::shared::text::center_bg;
use crate::render::color::lerp_color;
use crate::render::theme::Theme;

fn spectrum_area(area: Rect, border_opacity: u16) -> Rect {
    if border_opacity == 0 {
        area
    } else {
        Block::new().borders(Borders::ALL).inner(area)
    }
}

/// 渲染频谱到给定 [`Rect`]。
pub fn draw(frame: &mut Frame<'_>, area: Rect, state: &SpectrumState, theme: &Theme) {
    let inner = spectrum_area(area, state.border_opacity);
    if state.border_opacity > 0 {
        let bg = center_bg(frame, area);
        let style = |fg| Style::new().fg(lerp_color(bg, fg, u64::from(state.border_opacity), 1000));
        let block = Block::new()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(style(theme.surface1))
            .title(Line::from(" spectrum ").style(style(theme.subtext)));
        frame.render_widget(block, area);
    }

    if inner.height == 0 || inner.width == 0 {
        return;
    }

    match state.cfg().style() {
        SpectrumStyle::Scope => scope::paint(frame, inner, state, theme),
        SpectrumStyle::Waterfall => waterfall::paint(frame, inner, state, theme),
        SpectrumStyle::Terrain => terrain::paint(frame, inner, state, theme),
        SpectrumStyle::Bars => bars::paint(frame, inner, state, theme),
    }
}

impl crate::components::lifecycle::Prepare for SpectrumState {
    type Input<'a> = SpectrumPreparation;

    /// 按面板内宽同步柱条状态，首帧与尺寸变化无需等待音频更新。
    /// 内区为空时暂停取频谱，保留上次布局的轮廓。
    fn prepare(
        &mut self,
        area: Rect,
        input: SpectrumPreparation,
        cx: &mut crate::components::frame::PrepareCx<'_>,
    ) {
        self.border_opacity = cx.frame.config.layout().border_opacity(input.fullscreen);
        self.outro_gain = input.outro_gain;
        let inner = spectrum_area(area, self.border_opacity);
        if inner.is_empty() {
            self.hide();
        } else {
            self.resize_bars(usize::from(inner.width));
        }
    }
}
