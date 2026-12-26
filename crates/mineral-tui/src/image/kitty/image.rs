//! Kitty 终端图片成品：shared memory 资源、image id 与 Unicode placement。

use std::sync::Arc;

use image::{DynamicImage, RgbaImage};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

use super::command::{create_virtual_placement, transmit_shared_memory};
use super::lifetime::KittyImageHandle;
use super::pixels::PixelData;
use super::shared_memory::SharedMemory;
use crate::image::graphics::{TerminalGraphics, TerminalRelay};

/// 一张经 POSIX shared memory 发送一次、可按不同 placement 尺寸显示的 Kitty 图片。
pub(crate) struct KittyImage {
    /// 缓存成品与转场共享的终端图片引用。
    handle: Arc<KittyImageHandle>,

    /// 首次 placement 前尚未写给终端的 shared memory 传输命令。
    transmission: Option<String>,

    /// 最近排入输出的 placement；cell 尺寸变化时重建,图片像素继续复用。
    placement: Option<u32>,

    /// shared memory 资源句柄，保留到终端读取或缓存成品逐出。
    resource: SharedMemory,

    /// 主封面保留合成输入。缩略图和一次性动画帧不需要回读像素。
    pub(in crate::image) raster: Option<CoverRaster>,

    /// 图形控制序列的终端 relay 形态。
    relay: TerminalRelay,
}

pub(in crate::image) struct CoverRaster {
    pub(in crate::image) fitted: RgbaImage,

    pub(in crate::image) blurred: Option<RgbaImage>,
}

impl KittyImage {
    /// 把解码原图写入 shared memory 并创建 Kitty 成品。
    ///
    /// # Params:
    ///   - `source`: 已解码原图
    ///   - `graphics`: image id 分配、传输形态与生命周期事件发送端
    ///
    /// # Return:
    ///   持有本次像素源的 Kitty 成品；主封面原样模式跨尺寸复用，截边／拉伸按目标尺寸缓存
    ///
    /// # Error:
    ///   shared memory 创建或写入失败时返回错误
    pub(crate) fn encode(
        source: &DynamicImage,
        graphics: &TerminalGraphics,
    ) -> Result<Self, super::shared_memory::Error> {
        let image_id = graphics.allocate_kitty_image_id();
        let relay = graphics.relay();
        let pixels = PixelData::from_image(source);
        let resource = SharedMemory::create(image_id, &pixels.bytes)?;
        let transmission = transmit_shared_memory(
            image_id,
            (source.width(), source.height()),
            pixels.format,
            resource.name(),
            relay,
        );
        mineral_log::debug!(target: "cover", image_id,
            width = source.width(), height = source.height(),
            pixel_format = ?pixels.format, payload_bytes = resource.resident_bytes(),
            "Kitty image prepared");
        Ok(Self {
            handle: Arc::new(KittyImageHandle::new(
                image_id,
                graphics.kitty_image_events(),
            )),
            transmission: Some(transmission),
            placement: None,
            resource,
            raster: None,
            relay,
        })
    }

    /// 转场快照持有此引用，缓存项被替换或清空后仍能使用已上传图片。
    pub(crate) fn handle(&self) -> Arc<KittyImageHandle> {
        Arc::clone(&self.handle)
    }

    /// 只生成占位字符，上传与 placement 状态由输出提交维护。
    pub(crate) fn render_inline(&self, area: Rect, buffer: &mut Buffer) {
        super::placement::render_inline(area, buffer, self.handle.id());
    }

    pub(in crate::image) fn render_shifted(
        &self,
        area: Rect,
        viewport: Rect,
        dx: i32,
        buffer: &mut Buffer,
    ) {
        super::placement::render_shifted(area, viewport, dx, buffer, self.handle.id());
    }

    /// 在实际输出前生成首次上传及尺寸变化所需的 placement 指令。
    pub(crate) fn placement_command(&mut self, area: Rect) -> Option<String> {
        if area.is_empty() {
            return None;
        }
        let cells = super::placement::clamp_cells((area.width, area.height));
        let placement_id = super::placement::placement_id(cells.0, cells.1);
        if self.placement == Some(placement_id) {
            return None;
        }
        self.placement = Some(placement_id);
        let mut command = if let Some(transmission) = self.transmission.take() {
            self.handle.uploaded(self.relay);
            transmission
        } else {
            String::new()
        };
        command.push_str(&create_virtual_placement(
            self.handle.id(),
            placement_id,
            cells,
            self.relay,
        ));
        Some(command)
    }

    /// 统计共享内存、转场输入和待发送的控制序列。
    pub(crate) fn resident_bytes(&self) -> u64 {
        let raster = self.raster.as_ref().map_or(0, |raster| {
            let bytes = raster.fitted.as_raw().len().saturating_add(
                raster
                    .blurred
                    .as_ref()
                    .map_or(0, |blur| blur.as_raw().len()),
            );
            u64::try_from(bytes).unwrap_or(u64::MAX)
        });
        self.resource
            .resident_bytes()
            .saturating_add(raster)
            .saturating_add(self.transmission.as_ref().map_or(0, |command| {
                u64::try_from(command.capacity()).unwrap_or(u64::MAX)
            }))
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use image::{DynamicImage, GrayAlphaImage, LumaA, Rgb, RgbImage, Rgba, RgbaImage};
    use nix::fcntl::OFlag;
    use nix::sys::mman::shm_open;
    use nix::sys::stat::{Mode, fstat};

    use super::KittyImage;
    use crate::image::graphics::TerminalGraphics;

    /// 终端声明的格式、shared memory 实际长度和缓存字节数必须一致。
    #[test]
    fn transmission_matches_shared_memory_layout() -> color_eyre::Result<()> {
        let graphics = TerminalGraphics::fixed_kitty();
        // RGB / RGBA payload 均按 64 KiB 对齐，避免 fstat 的页对齐长度混入像素记账断言。
        for (source, format, payload_bytes) in [
            (
                DynamicImage::ImageRgb8(RgbImage::from_pixel(256, 256, Rgb([10, 20, 30]))),
                ",f=24,",
                256 * 256 * 3_u64,
            ),
            (
                DynamicImage::ImageRgba8(RgbaImage::from_pixel(256, 256, Rgba([10, 20, 30, 128]))),
                ",f=32,",
                256 * 256 * 4,
            ),
            (
                DynamicImage::ImageLumaA8(GrayAlphaImage::from_pixel(256, 256, LumaA([42, 64]))),
                ",f=32,",
                256 * 256 * 4,
            ),
        ] {
            let image = KittyImage::encode(&source, &graphics)?;
            let transmission = image
                .transmission
                .as_ref()
                .ok_or_else(|| color_eyre::eyre::eyre!("missing Kitty transmission"))?;
            assert!(transmission.contains(format), "{transmission:?}");
            let fd = shm_open(image.resource.name(), OFlag::O_RDONLY, Mode::empty())?;
            assert_eq!(
                u64::try_from(fstat(fd.as_raw_fd())?.st_size)?,
                payload_bytes
            );
            assert_eq!(image.resource.resident_bytes(), payload_bytes);
            assert_eq!(
                image.resident_bytes(),
                payload_bytes + u64::try_from(transmission.capacity())?,
            );
        }
        Ok(())
    }
}
