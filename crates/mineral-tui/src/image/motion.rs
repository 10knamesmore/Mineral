//! Kitty 主图转场复用两端的稳态成品。单图只变更 placement，合成帧只保留到下一帧提交。

use image::imageops::replace;
use image::{DynamicImage, RgbaImage};
use mineral_common::revision::Revision;
use mineral_model::MediaUrl;
use mineral_protocol::AdvanceKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::geometry::fitted_area;
use super::graphics::GraphicsProtocol;
use super::key::{ImageIdentity, PixelSize, TerminalImageKey};
use super::kitty::KittyImage;
use super::prepared_image::{self, PreparedImage};
use super::render::{blend_layers, slide_offsets};
use super::resize::{self, resize_transparent};
use super::{BlendStyle, ImageEngine};

#[derive(PartialEq)]
pub(crate) struct MotionRequest {
    pub(super) from: Option<(MediaUrl, Rect)>,

    pub(super) to: Option<(MediaUrl, Rect)>,

    /// 当前帧的窗口；两端的 Rect 始终是稳态布局。
    pub(super) viewport: Rect,

    pub(super) progress: u16,

    pub(super) style: BlendStyle,

    pub(super) advance: Option<AdvanceKind>,
}

struct Endpoint {
    key: TerminalImageKey,

    revision: Revision,

    rect: Rect,
}

enum Picture {
    Cached(TerminalImageKey, Rect),

    Composite(KittyImage),
}

struct Frame {
    request: MotionRequest,

    revisions: [Option<Revision>; 2],

    picture: Picture,
}

#[derive(Default)]
pub(super) struct CoverMotion {
    frame: Option<Frame>,

    requested: bool,
}

impl CoverMotion {
    pub(super) fn begin(&mut self) {
        self.requested = false;
    }

    pub(super) fn finish(&mut self) {
        if !self.requested {
            self.frame = None;
        }
    }

    pub(super) fn placement_command(&mut self) -> Option<String> {
        let frame = self.frame.as_mut()?;
        match &mut frame.picture {
            Picture::Composite(image) => image.placement_command(frame.request.viewport),
            Picture::Cached(..) => None,
        }
    }
}

impl ImageEngine {
    fn motion_endpoint(&mut self, end: &(MediaUrl, Rect), viewport: Rect) -> Option<Endpoint> {
        let (url, area) = end;
        let image = self.cache.get(url)?;
        let size = fitted_area(self.square_area(*area), image, self.cell_pixels()).ok()?;
        let rect = fitted_area(viewport, image, self.cell_pixels()).ok()?;
        let key = self.terminal_key(ImageIdentity::Url(url.clone()), size);
        self.terminal_images.observe(&key);
        let revision = self.terminal_images.revision(&key)?;
        Some(Endpoint {
            key,
            revision,
            rect,
        })
    }

    pub(super) fn prepare_motion(&mut self, request: MotionRequest) {
        let viewport = request.viewport;
        if self.graphics_protocol() != GraphicsProtocol::Kitty || viewport.is_empty() {
            return;
        }
        let from = request
            .from
            .as_ref()
            .and_then(|end| self.motion_endpoint(end, viewport));
        let to = request
            .to
            .as_ref()
            .and_then(|end| self.motion_endpoint(end, viewport));
        let revisions = [
            from.as_ref().map(|e| e.revision),
            to.as_ref().map(|e| e.revision),
        ];
        let reusable = self
            .motion
            .frame
            .as_ref()
            .is_some_and(|frame| frame.request == request && frame.revisions == revisions);
        if !reusable {
            let picture = match (&from, &to) {
                (None, None) => return,
                (Some(end), None) | (None, Some(end))
                    if request.from.is_some() && request.to.is_some() =>
                {
                    // 另一端还在编码时让就绪端跟随窗口移动。
                    Picture::Cached(end.key.clone(), end.rect)
                }
                (Some(a), Some(b)) if a.key.identity() == b.key.identity() => {
                    let end = if request.progress < 500 { a } else { b };
                    Picture::Cached(end.key.clone(), end.rect)
                }
                _ => match self.compose_motion(&request, from.as_ref(), to.as_ref()) {
                    Ok(image) => Picture::Composite(image),
                    Err(error) => {
                        mineral_log::warn!(target: "cover", error = mineral_log::chain(&error), "Kitty cover transition failed");
                        return;
                    }
                },
            };
            self.motion.frame = Some(Frame {
                request,
                revisions,
                picture,
            });
        }
        if let Some(Frame {
            picture: Picture::Cached(key, rect),
            ..
        }) = &self.motion.frame
        {
            self.graphics_placements.push((key.clone(), *rect));
        }
        self.motion.requested = true;
    }

    pub(super) fn render_motion(&self, viewport: Rect, buf: &mut Buffer) -> bool {
        let Some(frame) = &self.motion.frame else {
            return false;
        };
        if frame.request.viewport != viewport {
            return false;
        }
        match &frame.picture {
            Picture::Composite(image) => image.render_inline(viewport, buf),
            Picture::Cached(key, rect) => {
                let Some(image) = self.terminal_images.get(key) else {
                    return false;
                };
                image.render(*rect, buf);
            }
        }
        true
    }

    fn paint_endpoint(
        &self,
        dst: &mut RgbaImage,
        view: Rect,
        end: &Endpoint,
        dx: i32,
    ) -> Result<(), resize::Error> {
        let (cw, ch) = self.cell_pixels();
        let x = (i64::from(end.rect.x - view.x) + i64::from(dx)) * i64::from(cw);
        let y = i64::from(end.rect.y - view.y) * i64::from(ch);
        let bounds = PixelSize::from_cells((end.rect.width, end.rect.height), (cw, ch));
        if x >= i64::from(dst.width()) || x + i64::from(bounds.width()) <= 0 {
            return Ok(());
        }
        let Some(PreparedImage::Kitty(kitty)) = self.terminal_images.get(&end.key) else {
            return Ok(());
        };
        let fitted;
        let source = if let Some(raster) = &kitty.raster {
            let mut pixels = raster.fitted.clone();
            if let Some(edge) = self.edge_filter() {
                // contain 的成品保留原始分辨率，裁切窗口也要换算到同一像素坐标系。
                let to_source = |v: i64| v * i64::from(pixels.width()) / i64::from(bounds.width());
                let offset = to_source(x);
                let width =
                    u32::try_from(to_source(i64::from(dst.width()))).unwrap_or(pixels.width());
                edge.apply_visible(&mut pixels, raster.blurred.as_ref(), offset, width);
            }
            fitted = DynamicImage::ImageRgba8(pixels);
            &fitted
        } else {
            let ImageIdentity::Url(url) = end.key.identity();
            let Some(image) = self.cache.get(url) else {
                return Ok(());
            };
            image.as_ref()
        };
        let scaled;
        let image = if source.width() == bounds.width() && source.height() == bounds.height() {
            source
        } else {
            scaled = resize_transparent(source, bounds.width(), bounds.height())?;
            &scaled
        };
        if let Some(rgba) = image.as_rgba8() {
            replace(dst, rgba, x, y);
        } else {
            replace(dst, image, x, y);
        }
        Ok(())
    }

    fn compose_motion(
        &self,
        request: &MotionRequest,
        from: Option<&Endpoint>,
        to: Option<&Endpoint>,
    ) -> Result<KittyImage, prepared_image::Error> {
        let view = request.viewport;
        let (cw, ch) = self.cell_pixels();
        let size = PixelSize::from_cells((view.width, view.height), (cw, ch));
        let canvas = || RgbaImage::new(size.width(), size.height());
        let mut pixels = canvas();
        let paint = |dst: &mut RgbaImage, end: Option<&Endpoint>, dx| {
            end.map_or(Ok(()), |end| self.paint_endpoint(dst, view, end, dx))
        };
        match request.style {
            BlendStyle::Slide { gap } => {
                let (a, b) = slide_offsets(view.width, gap, request.progress, request.advance);
                paint(&mut pixels, from, a)?;
                paint(&mut pixels, to, b)?;
            }
            BlendStyle::Fade if from.is_none() || to.is_none() => {
                paint(&mut pixels, from.or(to), 0)?;
                let opacity = if from.is_none() {
                    request.progress
                } else {
                    1000 - request.progress
                };
                for pixel in pixels.pixels_mut() {
                    let alpha = (u32::from(pixel[3]) * u32::from(opacity) + 500) / 1000;
                    pixel[3] = u8::try_from(alpha).unwrap_or(u8::MAX);
                }
            }
            style => {
                let mut next = canvas();
                paint(&mut pixels, from, 0)?;
                paint(&mut next, to, 0)?;
                pixels = blend_layers(pixels, &next, style, request.progress, request.advance);
            }
        }
        Ok(KittyImage::encode(
            &DynamicImage::ImageRgba8(pixels),
            &self.graphics,
        )?)
    }
}
