//! 在封面自身的像素外框内处理边缘。透明度留给终端或 halfblock 与当前背景合成。

use image::imageops::fast_blur;
use image::{Rgba, RgbaImage};

use crate::config::{CoverEdgeConfig, CoverEdgeMode};
use crate::render::color::lerp_byte;
use crate::render::theme::permille_of;

/// 短边千分比与预览的 0.1% 步长一致，也用于区分热更前后的缓存成品。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct EdgeFilter {
    width: u16,

    blur: u16,

    radius: u16,

    feather: bool,
}

impl EdgeFilter {
    pub(super) fn from_config(cfg: &CoverEdgeConfig) -> Option<Self> {
        if !cfg.enabled() {
            return None;
        }
        let pct = |value: f32| permille_of(value.clamp(0.0, 50.0) / 100.0);
        let width = pct(*cfg.width_pct());
        let radius = pct(*cfg.radius_pct());
        let feather = width > 0
            && matches!(
                cfg.mode(),
                CoverEdgeMode::Feather | CoverEdgeMode::BlurFeather
            );
        let blur = if width > 0
            && matches!(cfg.mode(), CoverEdgeMode::Blur | CoverEdgeMode::BlurFeather)
        {
            pct(*cfg.blur_pct())
        } else {
            0
        };
        (radius > 0 || feather || blur > 0).then_some(Self {
            width,
            blur,
            radius,
            feather,
        })
    }

    #[allow(clippy::as_conversions)]
    pub(super) fn blurred(self, pixels: &RgbaImage) -> Option<RgbaImage> {
        let side = pixels.width().min(pixels.height()) as f32;
        let sigma = f32::from(self.blur) * side / 1000.0;
        (sigma > 0.0).then(|| blur_premultiplied(pixels, sigma))
    }

    /// `x` 是图片左边缘相对窗口的偏移。沿可见轮廓处理一次，保留源图的透明度。
    #[allow(clippy::as_conversions)] // 像素坐标转浮点计算距离，输出分量由 u8 饱和取整。
    pub(super) fn apply_visible(
        self,
        pixels: &mut RgbaImage,
        blurred: Option<&RgbaImage>,
        x: i64,
        viewport_width: u32,
    ) {
        let (w, h) = pixels.dimensions();
        let left = u32::try_from((-x).max(0)).unwrap_or(w);
        let right = u32::try_from((i64::from(viewport_width) - x).min(i64::from(w))).unwrap_or(0);
        if left >= right {
            return;
        }
        let unit = w.min(h) as f32 / 1000.0;
        let radius = f32::from(self.radius) * unit;
        let width = f32::from(self.width) * unit;
        let ramp = |distance: f32| {
            let t = (distance / width.max(1.0)).clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let extent = (radius.max(width) + 0.5).ceil() as u32;
        for y in 0..h {
            let dy = y.min(h - 1 - y) as f32 + 0.5;
            // 中间各行只需处理左右两条窄边；进出窗口时两条边可能重叠。
            let split = if dy < extent as f32 {
                right
            } else {
                (left + extent).min(right)
            };
            let resume = right.saturating_sub(extent).max(split);
            for x in (left..split).chain(resume..right) {
                let pixel = pixels.get_pixel_mut(x, y);
                let dx = (x - left).min(right - 1 - x) as f32 + 0.5;
                let distance = if dx < radius && dy < radius {
                    radius - (radius - dx).hypot(radius - dy)
                } else {
                    dx.min(dy)
                };
                let sharp = if radius > 0.0 {
                    ramp(distance)
                } else {
                    ramp(dx - 0.5) * ramp(dy - 0.5)
                };
                let Rgba([r, g, b, a]) = pixel;
                if let Some(blur) = blurred
                    && sharp < 1.0
                {
                    let Rgba([red, green, blue, alpha]) = *blur.get_pixel(x, y);
                    if alpha > 0 {
                        for (dst, src) in [(r, red), (g, green), (b, blue)] {
                            let soft = f32::from(src) * 255.0 / f32::from(alpha);
                            *dst = (soft + (f32::from(*dst) - soft) * sharp).round() as u8;
                        }
                    }
                }
                let coverage = (distance + 0.5).clamp(0.0, 1.0);
                let alpha = if self.feather {
                    coverage * sharp
                } else {
                    coverage
                };
                *a = (f32::from(*a) * alpha).round() as u8;
            }
        }
    }
}

/// 防止透明 PNG 中不可见的 RGB 分量渗入边缘。
fn blur_premultiplied(pixels: &RgbaImage, sigma: f32) -> RgbaImage {
    if pixels.pixels().all(|p| p.0[3] == 255) {
        return fast_blur(pixels, sigma);
    }
    let mut premultiplied = pixels.clone();
    for Rgba([r, g, b, a]) in premultiplied.pixels_mut() {
        for channel in [r, g, b] {
            *channel = lerp_byte(0, *channel, u64::from(*a), 255);
        }
    }
    fast_blur(&premultiplied, sigma)
}
