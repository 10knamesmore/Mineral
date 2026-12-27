//! 主图转场复用两端的稳态成品。滑动只改变可见列，Kitty 合成帧只保留到下一帧提交。

use image::imageops::replace;
use image::{DynamicImage, RgbaImage};
use mineral_common::revision::Revision;
use mineral_model::MediaUrl;
use mineral_protocol::AdvanceKind;
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};

use super::geometry::fitted_area;
use super::graphics::GraphicsProtocol;
use super::key::{ImageIdentity, PixelSize, TerminalImageKey};
use super::kitty::KittyImage;
use super::prepared_image::{self, PreparedImage};
use super::render::blend_layers;
use super::resize::{self, resize_transparent};
use super::{BlendStyle, ImageEngine};
use crate::render::anim::lerp_u16;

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

    Slide([SlidePart; 2]),

    Composite(KittyImage),
}

struct SlidePart {
    key: TerminalImageKey,

    area: Rect,

    dx: i32,

    visible: Rect,
}

impl SlidePart {
    fn new(end: &Endpoint, dx: i32, left: u16, right: u16) -> Self {
        let area = end.rect;
        let clip = |x: u16| {
            u16::try_from((i32::from(x) + dx).clamp(i32::from(left), i32::from(right)))
                .unwrap_or(right)
        };
        let x = clip(area.left());
        Self {
            key: end.key.clone(),
            area,
            dx,
            visible: Rect::new(x, area.y, clip(area.right()) - x, area.height),
        }
    }
}

/// 从两端真实图框量行程，避免把居中留白算进间距。不同宽度的图片共用移动的裁切窗口。
fn slide_parts(
    from: &Endpoint,
    to: &Endpoint,
    gap: u16,
    request: &MotionRequest,
) -> [SlidePart; 2] {
    let (a, b) = (from.rect, to.rect);
    let progress = request.progress.min(1000);
    let left = lerp_u16(a.left(), b.left(), progress);
    let right = lerp_u16(a.right(), b.right(), progress);
    let gap = i32::from(gap.min(a.width.min(b.width).saturating_sub(1)));
    let travel = if matches!(request.advance, Some(AdvanceKind::Prev)) {
        i32::from(b.right()) - i32::from(a.left()) + gap
    } else {
        i32::from(b.left()) - i32::from(a.right()) - gap
    };
    let offset = (travel.abs() * i32::from(progress) + 500) / 1000 * travel.signum();
    [
        SlidePart::new(from, offset, left, right),
        SlidePart::new(to, offset - travel, left, right),
    ]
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
    pub(super) fn covers(&self, pos: Position, steady: Rect) -> bool {
        match self.frame.as_ref().map(|frame| &frame.picture) {
            Some(Picture::Slide(parts)) => parts.iter().any(|part| part.visible.contains(pos)),
            _ => steady.contains(pos),
        }
    }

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
            Picture::Cached(..) | Picture::Slide(_) => None,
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
        if viewport.is_empty()
            || (self.graphics_protocol() != GraphicsProtocol::Kitty
                && !matches!(request.style, BlendStyle::Slide { .. }))
        {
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
            let picture = match (&from, &to, request.style) {
                (None, None, _) => return,
                (Some(end), None, _) | (None, Some(end), _)
                    if request.from.is_some() && request.to.is_some() =>
                {
                    // 另一端还在编码时让就绪端跟随窗口移动。
                    Picture::Cached(end.key.clone(), end.rect)
                }
                (Some(a), Some(b), _) if a.key.identity() == b.key.identity() => {
                    let end = if request.progress < 500 { a } else { b };
                    Picture::Cached(end.key.clone(), end.rect)
                }
                (Some(a), Some(b), BlendStyle::Slide { gap }) => {
                    Picture::Slide(slide_parts(a, b, gap, &request))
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
            Picture::Slide(parts) => {
                for part in parts {
                    if let Some(image) = self.terminal_images.get(&part.key) {
                        image.render_shifted(part.area, part.visible, part.dx, buf);
                    }
                }
            }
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
    ) -> Result<(), resize::Error> {
        let (cw, ch) = self.cell_pixels();
        let x = i64::from(end.rect.x - view.x) * i64::from(cw);
        let y = i64::from(end.rect.y - view.y) * i64::from(ch);
        let bounds = PixelSize::from_cells((end.rect.width, end.rect.height), (cw, ch));
        let Some(PreparedImage::Kitty(kitty)) = self.terminal_images.get(&end.key) else {
            return Ok(());
        };
        let source = if let Some(raster) = &kitty.raster {
            raster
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
        if let (Some(old), Some(new)) = (from, to) {
            let mut next = canvas();
            self.paint_endpoint(&mut pixels, view, old)?;
            self.paint_endpoint(&mut next, view, new)?;
            pixels = blend_layers(
                pixels,
                &next,
                request.style,
                request.progress,
                request.advance,
            );
        } else if let Some(end) = from.or(to) {
            self.paint_endpoint(&mut pixels, view, end)?;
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
        Ok(KittyImage::encode(
            &DynamicImage::ImageRgba8(pixels),
            &self.graphics,
        )?)
    }
}
