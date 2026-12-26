//! Kitty 行内封面只为稳定窗口内已登记来源的行请求低清像素。

use std::sync::Arc;

use image::DynamicImage;
use mineral_model::MediaUrl;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::encode::{EncodeIdentity, EncodeInput, EncodeRequest};
use super::graphics::GraphicsProtocol;
use super::key::{PreviewTarget, TerminalImageKey};
use super::kitty::KittyImageHandle;
use super::{ImageEngine, ImageRenderPhase};

/// 转场保留的行内图片输入；共享引用使终端图片存活到快照释放。
#[derive(Clone)]
pub(crate) struct InlineImage {
    /// 编码成品的缓存身份。
    key: TerminalImageKey,

    /// 已就绪的 Kitty 图片引用。
    image: Arc<KittyImageHandle>,

    /// 占位字符的原始区域。
    area: Rect,
}

impl InlineImage {
    /// 把固定身份写入缓冲，不触发加载或协议发送。
    pub(crate) fn paint(&self, target: &mut Buffer) {
        super::kitty::paint_inline(self.area, target, self.image.id());
    }
}

impl ImageEngine {
    /// 测试中模拟一次行内图片的准备和绘制。
    #[cfg(test)]
    pub(crate) fn prepare_and_render_thumbnail(
        &mut self,
        url: Option<&MediaUrl>,
        area: Rect,
        buf: &mut Buffer,
        phase: ImageRenderPhase,
    ) {
        self.begin_preparation();
        self.prepare_thumbnail(url, area, phase);
        self.finish_preparation();
        self.render_thumbnail(url, area, buf);
    }

    /// 保留当前已就绪缩略图的呈现输入；未就绪图片不进入旧端快照。
    pub(crate) fn inline_image(&self, url: &MediaUrl, area: Rect) -> Option<InlineImage> {
        let key = self.thumbnail_preview_key(url);
        let image = self.terminal_images.get(&key)?.inline_handle()?;
        Some(InlineImage { key, image, area })
    }

    /// 旧视图仍参与转场时保留其成品，并在实际提交时保证 placement 就绪。
    pub(crate) fn retain_inline(&mut self, image: &InlineImage) {
        self.terminal_images.observe(&image.key);
        self.graphics_placements
            .push((image.key.clone(), image.area));
    }

    /// 仅当前生效的 Kitty 协议支持名称前的行内封面。
    pub(crate) fn supports_thumbnails(&self) -> bool {
        self.graphics_protocol() == GraphicsProtocol::Kitty
    }

    /// 在表格高亮完成后绘制一行封面，未缓存时保留背景。
    ///
    /// 只读取已编码成品；逐格占位字符随文本一起平移和裁切。
    ///
    /// # Params:
    ///   - `url`: 该行封面；缺失时仍由表格保留图片列
    ///   - `area`: 表格分配的图片列区域,高度为一行
    ///   - `buf`: 已画完文本与选中高亮的屏幕缓冲
    pub(crate) fn render_thumbnail(&self, url: Option<&MediaUrl>, area: Rect, buf: &mut Buffer) {
        if !self.supports_thumbnails() || area.width == 0 || area.height != 1 {
            return;
        }
        if let Some(url) = url {
            let key = self.thumbnail_preview_key(url);
            if let Some(image) = self.terminal_images.get(&key) {
                image.render_inline(area, buf);
            }
        }
    }

    /// 为可见行复用现有像素，缺失时按缩略图尺寸请求。
    pub(crate) fn prepare_thumbnail(
        &mut self,
        url: Option<&MediaUrl>,
        area: Rect,
        phase: ImageRenderPhase,
    ) {
        if !self.supports_thumbnails() || area.width == 0 || area.height != 1 {
            return;
        }
        let Some(url) = url else {
            return;
        };
        let key = self.thumbnail_preview_key(url);
        self.terminal_images.observe(&key);
        if self.terminal_images.contains(&key) {
            self.graphics_placements.push((key, area));
            return;
        }
        if phase != ImageRenderPhase::Stable {
            return;
        }
        self.preview_images.observe(&key);
        let Some(input) = self.encode_input(&key) else {
            self.request_preview(url, PreviewTarget::thumbnail());
            return;
        };
        let identity = EncodeIdentity { key, input };
        if !self.should_encode(&identity) {
            return;
        }
        let image = match input {
            EncodeInput::Preview(_) => self
                .preview_images
                .get(&identity.key)
                .map(|preview| Arc::new(DynamicImage::ImageRgba8(preview.pixels().clone()))),
            EncodeInput::Decoded(_) => self.cache.get(url).cloned(),
        };
        if let Some(image) = image {
            mineral_log::debug!(target: "cover", url = %url, "prepare inline cover thumbnail");
            self.request_encode(EncodeRequest { identity, image });
        }
    }

    /// 消费本次实际提交所需的协议指令；重复绘制不会调用此入口。
    pub(crate) fn take_graphics_commands(&mut self) -> String {
        let mut commands = String::new();
        if let Some(command) = self.motion.placement_command() {
            commands.push_str(&command);
        }
        for (key, area) in &self.graphics_placements {
            if let Some(command) = self
                .terminal_images
                .get_mut(key)
                .and_then(|image| image.placement_command(*area))
            {
                commands.push_str(&command);
            }
        }
        commands
    }
}
