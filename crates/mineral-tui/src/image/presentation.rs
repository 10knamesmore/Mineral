//! 组件使用的只读图片与需求收集；任务和协议状态由图片管线独占。

use mineral_model::MediaUrl;
use ratatui::{buffer::Buffer, layout::Rect};

use super::geometry::fitted_area;
use super::graphics::GraphicsProtocol;
use super::key::ImageIdentity;
use super::motion::MotionRequest;
use super::{BlendStyle, GlowFade, ImageContent, ImageEngine, ImageRenderPhase, InlineImage};
use crate::render::anim::{Transition, ticks16_from_ms};
use crate::render::memo::Dependencies;

/// 浏览和全屏分别保留最后实际显示的封面。首次加载完成后从背景淡入。
#[derive(Default)]
pub(crate) enum CoverSlot {
    #[default]
    Empty,

    Loading,

    Showing {
        url: MediaUrl,

        reveal: Option<Transition>,
    },
}

impl CoverSlot {
    pub(crate) fn url(&self) -> Option<&MediaUrl> {
        match self {
            Self::Showing { url, .. } => Some(url),
            _ => None,
        }
    }

    pub(crate) fn progress(&self) -> Option<u16> {
        match self {
            Self::Showing {
                reveal: Some(anim), ..
            } => Some(anim.eased_in_out()),
            _ => None,
        }
    }

    /// 旧封面只在新图加载期间保留。没有封面或加载失败时立即清空。
    pub(crate) fn select(
        &mut self,
        images: ReadyImages<'_>,
        area: Rect,
        requested: Option<&MediaUrl>,
        fade_ms: Option<u32>,
        advance: bool,
    ) {
        let Some(url) = requested else {
            *self = Self::Empty;
            return;
        };
        if images.is_kitty() {
            let engine = images.engine;
            let key = engine.cache.get(url).and_then(|image| {
                let rect =
                    fitted_area(images.square_area(area), image, engine.cell_pixels()).ok()?;
                Some(engine.terminal_key(ImageIdentity::Url(url.clone()), rect))
            });
            if !key
                .as_ref()
                .is_some_and(|key| engine.terminal_images.contains(key))
            {
                if engine.cover_failed(url, key.as_ref()) {
                    *self = Self::Empty;
                } else if self.url().is_none() || self.url() == Some(url) {
                    *self = Self::Loading;
                }
                return;
            }
        }
        if self.url() != Some(url) {
            let reveal = fade_ms.filter(|_| matches!(self, Self::Loading)).map(|ms| {
                Transition::expanding(ticks16_from_ms(ms, images.engine.frame_tick_ms()))
            });
            *self = Self::Showing {
                url: url.clone(),
                reveal,
            };
        }
        if let Self::Showing { reveal, .. } = self
            && let Some(anim) = reveal
            && advance
        {
            anim.tick();
            if anim.at_max() || fade_ms.is_none() {
                *reveal = None;
            }
        }
    }

    pub(crate) fn prepare(
        &self,
        images: &mut ImageNeeds<'_>,
        requested: Option<&MediaUrl>,
        area: Rect,
        phase: ImageRenderPhase,
    ) {
        if let Some(url) = self.url()
            && Some(url) == requested
            && let Some(progress) = self.progress()
        {
            images.visible(url);
            images.cover_fade(
                None,
                Some((url, area)),
                images.ready().square_area(area),
                progress,
            );
            return;
        }
        images.display(requested, area, phase);
        if let Some(url) = self.url().filter(|url| Some(*url) != requested) {
            images.display(Some(url), area, ImageRenderPhase::Scrolling);
        }
    }
}

/// 只读借用本次已就绪资源，不提供调度、预算或输出提交能力。
#[derive(Clone, Copy)]
pub(crate) struct ReadyImages<'a> {
    /// 图片管线的只读资源入口。
    engine: &'a ImageEngine,
}

impl ReadyImages<'_> {
    pub(crate) fn is_kitty(self) -> bool {
        self.engine.graphics_protocol() == GraphicsProtocol::Kitty
    }

    /// 行内只绘制终端缩略图；同一封面的其他尺寸和提色结果无需使列表失效。
    pub(crate) fn thumbnail_dependency(
        self,
        inputs: &mut crate::render::memo::Dependencies<'_>,
        url: Option<&MediaUrl>,
    ) {
        if self.supports_thumbnails() {
            let revision = url.and_then(|url| {
                self.engine
                    .terminal_images
                    .revision(&self.engine.thumbnail_preview_key(url))
            });
            inputs.observe(&revision);
        }
    }

    pub(crate) fn has_source(self, url: &MediaUrl) -> bool {
        self.engine.has_source(url)
    }

    /// 声明本组件实际使用的图片；其他图片的回填与 LRU 记账不使它失效。
    pub(crate) fn dependencies(
        self,
        inputs: &mut crate::render::memo::Dependencies<'_>,
        urls: impl IntoIterator<Item = Option<MediaUrl>>,
    ) {
        inputs.observe(&self.engine.cell_pixels());
        for url in urls {
            inputs.observe(&url);
            if let Some(url) = url {
                let identity = ImageIdentity::Url(url.clone());
                inputs.observe(&self.engine.cache.revision(&url));
                if !self.is_kitty() {
                    inputs.observe(&self.engine.preview_images.revisions(&identity));
                }
                inputs.observe(&self.engine.terminal_images.revisions(&identity));
            }
        }
    }

    /// 绘制已经完成的图片或预览。
    pub(crate) fn render(
        self,
        content: ImageContent<'_>,
        area: Rect,
        target: &mut Buffer,
        phase: ImageRenderPhase,
    ) {
        self.engine.render(content, area, target, phase);
    }

    /// 两个身份是否对应同一份已解码像素。
    pub(crate) fn same_picture(self, from: &MediaUrl, to: &MediaUrl) -> bool {
        self.engine.same_picture(from, to)
    }

    pub(crate) fn browse_cover_area(self, slot: Rect) -> Rect {
        self.engine
            .main_cover_area(slot, self.engine.glow_config().browse())
    }

    pub(crate) fn fullscreen_cover_area(self, slot: Rect) -> Rect {
        self.engine
            .main_cover_area(slot, self.engine.glow_config().fullscreen())
    }

    pub(crate) fn glow_dependencies(self, glow: &GlowFade, inputs: &mut Dependencies<'_>) {
        glow.dependencies(self.engine, inputs);
    }

    pub(crate) fn prepare_glow(
        self,
        glow: &mut GlowFade,
        area: Rect,
        url: Option<&MediaUrl>,
        duration_ms: Option<u32>,
        advance: bool,
    ) {
        glow.prepare(self.engine, area, url, duration_ms, advance);
    }

    pub(crate) fn paint_glow(
        self,
        glow: &GlowFade,
        slot: Rect,
        target: &mut Buffer,
        pulse: Option<u16>,
        spread: f32,
    ) {
        self.engine.paint_glow(glow, slot, target, pulse, spread);
    }

    /// 全屏传入响度千分比和光晕可扩散的区域，封面本身始终按 `slot` 排版。
    pub(crate) fn render_main_cover(
        self,
        content: ImageContent<'_>,
        slot: Rect,
        target: &mut Buffer,
        phase: ImageRenderPhase,
        glow: &GlowFade,
        fullscreen: Option<(u16, Rect)>,
    ) {
        let (area, pulse, clip) = match fullscreen {
            Some((pulse, clip)) => (self.fullscreen_cover_area(slot), Some(pulse), clip),
            None => (self.browse_cover_area(slot), None, slot),
        };
        if phase != ImageRenderPhase::Resizing || *self.engine.glow_config().flight().enabled() {
            self.paint_glow(glow, clip, target, pulse, 1.0);
        }
        if matches!(content, ImageContent::Display { .. })
            && self.render_motion(self.square_area(area), target)
        {
            return;
        }
        self.render(content, area, target, phase);
    }

    /// 按当前终端比例求封面的方形区域。
    pub(crate) fn square_area(self, area: Rect) -> Rect {
        self.engine.square_area(area)
    }

    pub(crate) fn render_motion(self, area: Rect, buf: &mut Buffer) -> bool {
        self.engine.render_motion(area, buf)
    }

    /// 是否已有完整解码像素，用于选择已完成的合成封面。
    pub(crate) fn contains_decoded(self, url: &MediaUrl) -> bool {
        self.engine.cache.contains_key(url)
    }

    /// 当前终端是否支持行内封面。
    pub(crate) fn supports_thumbnails(self) -> bool {
        self.engine.supports_thumbnails()
    }

    /// 把已有成品画到字符格；缺图时保留背景。
    pub(crate) fn render_thumbnail(self, url: Option<&MediaUrl>, area: Rect, target: &mut Buffer) {
        self.engine.render_thumbnail(url, area, target);
    }

    /// 保留已就绪图片的身份，供组件自己的离场输入持有。
    pub(crate) fn inline_image(self, url: &MediaUrl, area: Rect) -> Option<InlineImage> {
        self.engine.inline_image(url, area)
    }
}

/// 一次准备所声明的图片需求；声明本身不启动工作。
pub(crate) struct ImageNeeds<'a> {
    /// 当前已就绪资源，仅用于选择尺寸和保留过渡输入。
    ready: ReadyImages<'a>,

    /// 布局确定后交回管线协调的需求。
    requests: Vec<ImageRequest>,
}

/// 由组件布局产生的资源操作，不包含组件种类或使用位置。
pub(crate) enum ImageRequest {
    /// 显示一个封面区域。
    Display {
        /// 图片身份；无图仍保留采样几何。
        url: Option<MediaUrl>,

        /// 布局分配的区域。
        area: Rect,

        /// 区域当前的稳定程度。
        phase: ImageRenderPhase,
    },

    /// 按稳定尺寸预热已解码的图片。
    Prewarm(MediaUrl, Rect),

    Motion(MotionRequest),

    /// 过渡仍在使用的源图片。
    Visible(MediaUrl),

    /// 一行可见封面，缺 URL 时仍声明低清采样尺寸。
    Thumbnail {
        /// 封面身份。
        url: Option<MediaUrl>,

        /// 终端字符格区域。
        area: Rect,

        /// 当前几何与滚动阶段。
        phase: ImageRenderPhase,
    },

    /// 仍参与过渡的已就绪图片。
    Retain(InlineImage),
}

impl<'a> ImageNeeds<'a> {
    /// 从本次资源快照开始收集，绘制次数不参与收集。
    pub(crate) fn new(ready: ReadyImages<'a>) -> Self {
        Self {
            ready,
            requests: Vec::new(),
        }
    }

    /// 只读借出当前成品，不能改变资源生命周期。
    pub(crate) fn ready(&self) -> ReadyImages<'a> {
        self.ready
    }

    /// 声明本次布局中的封面。
    pub(crate) fn display(&mut self, url: Option<&MediaUrl>, area: Rect, phase: ImageRenderPhase) {
        self.requests.push(ImageRequest::Display {
            url: url.cloned(),
            area,
            phase,
        });
    }

    /// 声明即将使用的稳定尺寸。
    pub(crate) fn prewarm(&mut self, url: &MediaUrl, area: Rect) {
        self.requests.push(ImageRequest::Prewarm(url.clone(), area));
    }

    pub(crate) fn cover_fade(
        &mut self,
        from: Option<(&MediaUrl, Rect)>,
        to: Option<(&MediaUrl, Rect)>,
        viewport: Rect,
        progress: u16,
    ) {
        let owned = |(url, area): (&MediaUrl, Rect)| (url.clone(), area);
        self.requests.push(ImageRequest::Motion(MotionRequest {
            from: from.map(owned),
            to: to.map(owned),
            viewport,
            progress,
            style: BlendStyle::Fade,
            advance: None,
        }));
    }

    /// 声明过渡仍需要该源图片。
    pub(crate) fn visible(&mut self, url: &MediaUrl) {
        self.requests.push(ImageRequest::Visible(url.clone()));
    }

    /// 声明一个可见缩略图。
    pub(crate) fn thumbnail(
        &mut self,
        url: Option<&MediaUrl>,
        area: Rect,
        phase: ImageRenderPhase,
    ) {
        self.requests.push(ImageRequest::Thumbnail {
            url: url.cloned(),
            area,
            phase,
        });
    }

    /// 声明一个过渡期间仍在使用的图片身份。
    pub(crate) fn retain(&mut self, image: &InlineImage) {
        self.requests.push(ImageRequest::Retain(image.clone()));
    }

    /// 结束只读借用，把需求交回图片管线。
    pub(crate) fn finish(self) -> Vec<ImageRequest> {
        self.requests
    }
}

impl ImageEngine {
    /// 借给绘制和布局的只读资源接口。
    pub(crate) fn ready(&self) -> ReadyImages<'_> {
        ReadyImages { engine: self }
    }

    /// 布局准备结束后统一协调资源；该入口独占管线的可变借用。
    pub(crate) fn reconcile(&mut self, requests: impl IntoIterator<Item = ImageRequest>) {
        for request in requests {
            match request {
                ImageRequest::Display { url, area, phase } => {
                    self.prepare_display(ImageContent::Display { url: url.as_ref() }, area, phase)
                }
                ImageRequest::Prewarm(url, area) => self.prepare(&url, area),
                ImageRequest::Motion(request) => self.prepare_motion(request),
                ImageRequest::Visible(url) => self.observe_visible(&url),
                ImageRequest::Thumbnail { url, area, phase } => {
                    self.prepare_thumbnail(url.as_ref(), area, phase)
                }
                ImageRequest::Retain(image) => self.retain_inline(&image),
            }
        }
    }
}
