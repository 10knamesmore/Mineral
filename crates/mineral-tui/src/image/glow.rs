//! 主封面的局部边缘光。封面只采样一次，动画只改变外圈各格的混色权重。

use image::imageops::{sample_bilinear, thumbnail};
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use mineral_model::MediaUrl;
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Position, Rect};
use ratatui::style::Color;

use super::ImageEngine;
use super::geometry::fitted_area;
use crate::config::CoverGlowPageConfig;
use crate::render::anim::{Transition, lerp_u16, ticks16_from_ms};
use crate::render::color::{lerp_byte, lerp_color};
use crate::render::theme::permille_of;

#[derive(Clone, PartialEq)]
pub(super) struct EdgeColors(RgbaImage);

impl EdgeColors {
    /// 每个色块平均 5×5 个采样点，保留长方形封面四边的相对位置。
    pub(super) fn sample(image: &DynamicImage) -> Self {
        let grid = RgbaImage::from_fn(20, 20, |x, y| {
            image.get_pixel(
                (2 * x + 1) * image.width() / 40,
                (2 * y + 1) * image.height() / 40,
            )
        });
        Self(thumbnail(&grid, 4, 4))
    }
}

/// 只保存外框和 4×4 采样色，原封面逐出后仍可继续过渡。
#[derive(Clone, PartialEq)]
struct GlowFrame {
    rect: Rect,

    edges: EdgeColors,
}

struct Fade {
    from: Option<GlowFrame>,

    to: Option<GlowFrame>,

    anim: Transition,
}

impl GlowFrame {
    fn blend(from: Option<&Self>, to: Option<&Self>, t: u16) -> Option<Self> {
        let (Some(from), Some(to)) = (from, to) else {
            let mut frame = from.or(to)?.clone();
            let opacity = if to.is_some() { t } else { 1000 - t };
            for Rgba([_, _, _, alpha]) in frame.edges.0.pixels_mut() {
                *alpha = lerp_byte(0, *alpha, u64::from(opacity), 1000);
            }
            return Some(frame);
        };
        let mut frame = from.clone();
        frame.move_toward(to.rect, t);
        for (start, end) in frame.edges.0.iter_mut().zip(to.edges.0.iter()) {
            *start = lerp_byte(*start, *end, u64::from(t), 1000);
        }
        Some(frame)
    }

    fn move_toward(&mut self, to: Rect, t: u16) {
        let rect = &mut self.rect;
        rect.x = lerp_u16(rect.x, to.x, t);
        rect.y = lerp_u16(rect.y, to.y, t);
        rect.width = lerp_u16(rect.width, to.width, t);
        rect.height = lerp_u16(rect.height, to.height, t);
    }
}

/// 曲库和全屏分别持有一份。切换目标只读取上次已显示的颜色。
#[derive(Default)]
pub(crate) struct GlowFade {
    visible: Option<GlowFrame>,

    fade: Option<Fade>,
}

impl GlowFade {
    pub(crate) fn progress(&self) -> Option<u16> {
        self.fade.as_ref().map(|fade| fade.anim.raw())
    }

    /// 仅一端有光时，透明度随页面切换，外框仍跟随封面飞行。
    pub(crate) fn flight(
        &self,
        full: &Self,
        source: Rect,
        destination: Rect,
        progress: u16,
    ) -> Self {
        let mut visible = GlowFrame::blend(self.visible.as_ref(), full.visible.as_ref(), progress);
        if let Some(frame) = &mut visible {
            if full.visible.is_none() {
                frame.move_toward(destination, progress);
            } else if self.visible.is_none() {
                frame.move_toward(source, 1000 - progress);
            }
        }
        Self {
            visible,
            fade: None,
        }
    }

    pub(super) fn prepare(
        &mut self,
        images: &ImageEngine,
        area: Rect,
        url: Option<&MediaUrl>,
        duration_ms: Option<u32>,
        advance: bool,
    ) {
        let Some(duration_ms) = duration_ms.filter(|_| *images.glow_config().enabled()) else {
            *self = Self::default();
            return;
        };
        let destination = self.fade.as_ref().map_or(&self.visible, |fade| &fade.to);
        let target = if let Some(url) = url {
            let (Some(image), Some(edges)) = (images.cache.get(url), images.cache.edges(url))
            else {
                // 等待新图时停在当前颜色，解码回填后再起步。
                self.fade = None;
                return;
            };
            let Ok(rect) = fitted_area(images.square_area(area), image, images.cell_pixels())
            else {
                return;
            };
            Some((rect, edges))
        } else {
            None
        };
        let ticks = ticks16_from_ms(duration_ms, images.frame_tick_ms());
        if destination.as_ref().map(|frame| (frame.rect, &frame.edges)) != target {
            let to = target.map(|(rect, edges)| GlowFrame {
                rect,
                edges: edges.clone(),
            });
            self.fade = Some(Fade {
                from: self.visible.clone(),
                to,
                anim: Transition::expanding(ticks),
            });
        }
        if (advance || duration_ms == 0)
            && let Some(fade) = &mut self.fade
        {
            fade.anim.retempo(ticks);
            fade.anim.tick();
            if fade.anim.at_max() {
                self.visible = fade.to.take();
                self.fade = None;
            } else {
                self.visible = GlowFrame::blend(
                    fade.from.as_ref(),
                    fade.to.as_ref(),
                    fade.anim.eased_in_out(),
                );
            }
        }
    }
}

struct Glow<'a> {
    rect: Rect,

    edges: &'a EdgeColors,

    falloff: f32,
}

impl Glow<'_> {
    fn color_at(&self, pos: Position, cell: (u16, u16), intensity: f32, base: Color) -> Color {
        let axis = |coord, start, length, pixels| {
            let offset = f32::from(coord) + 0.5 - f32::from(start);
            let fraction = (offset / f32::from(length)).clamp(0.0, 1.0);
            (
                fraction,
                (offset - fraction * f32::from(length)) * f32::from(pixels),
            )
        };
        let (u, dx) = axis(pos.x, self.rect.x, self.rect.width, cell.0);
        let (v, dy) = axis(pos.y, self.rect.y, self.rect.height, cell.1);
        let weight = intensity * (-(dx * dx + dy * dy) * self.falloff).exp();
        if permille_of(weight) == 0 {
            return base;
        }
        let Some(Rgba([r, g, b, alpha])) = sample_bilinear(&self.edges.0, u, v) else {
            return base;
        };
        let amount = permille_of(weight * f32::from(alpha) / 255.0);
        lerp_color(base, Color::Rgb(r, g, b), u64::from(amount), 1000)
    }
}

impl ImageEngine {
    /// 图片准备、页面飞行端点和绘制共用同一个留边后的矩形。
    pub(super) fn main_cover_area(&self, slot: Rect, page: &CoverGlowPageConfig) -> Rect {
        let cfg = self.glow_config();
        if !*cfg.enabled() || !*page.enabled() {
            return slot;
        }
        let side = self.square_area(slot).height;
        let padding = permille_of(cfg.padding().clamp(0.0, 0.5));
        let rows = u16::try_from(u32::from(side) * u32::from(padding) / 1000)
            .unwrap_or(side / 2)
            .min(side.saturating_sub(1) / 2);
        let (cw, ch) = self.cell_pixels();
        let columns = u32::from(rows) * u32::from(ch) / u32::from(cw.max(1));
        let mut area = slot.inner(Margin {
            horizontal: u16::try_from(columns).unwrap_or(slot.width / 2),
            vertical: rows,
        });
        let height = self.square_area(area).height;
        area.y += (area.height - height) / 2;
        area.height = height;
        area
    }

    pub(super) fn paint_glow(
        &self,
        glow: &GlowFade,
        slot: Rect,
        buf: &mut Buffer,
        pulse: Option<u16>,
        spread: f32,
    ) {
        let cfg = self.glow_config();
        let Some(frame) = &glow.visible else {
            return;
        };
        if !*cfg.enabled() || frame.rect.is_empty() {
            return;
        }
        let level = pulse
            .filter(|_| *cfg.pulse().enabled())
            .map_or(0.0, |value| f32::from(value) / 1000.0);
        let depth = cfg.pulse();
        let intensity = cfg.intensity() + level * depth.intensity();
        let sigma = cfg.sigma() * spread * (1.0 + level * depth.sigma());
        if sigma <= 0.0 || intensity <= 0.0 {
            return;
        }
        let pixels = self.cell_pixels();
        let width = f32::from(frame.rect.width) * f32::from(pixels.0);
        let height = f32::from(frame.rect.height) * f32::from(pixels.1);
        let radius = width.min(height) * sigma;
        let current = Glow {
            rect: frame.rect,
            edges: &frame.edges,
            falloff: 1.0 / (radius * radius),
        };
        let cover_rect = glow
            .fade
            .as_ref()
            .and_then(|fade| fade.to.as_ref())
            .map_or(frame.rect, |target| target.rect);
        for pos in slot.intersection(buf.area).positions() {
            if !*cfg.under_cover() && cover_rect.contains(pos) {
                continue;
            }
            let Some(cell) = buf.cell_mut(pos) else {
                continue;
            };
            let base @ Color::Rgb(..) = cell.bg else {
                continue;
            };
            cell.set_bg(current.color_at(pos, pixels, intensity, base));
        }
    }
}
