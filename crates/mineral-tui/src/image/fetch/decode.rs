//! 后台解码：显示图按配置尺寸生成并取色，导出图保持源图尺寸。

use std::sync::Arc;

use crate::config::{CoverConfig, CoverDecodePixelsConfig};
use image::{DynamicImage, RgbaImage};
use isahc::HttpClient;
use mineral_model::{MediaUrl, SourceKind};
use mineral_persist::CacheIndex;
use mineral_runtime::Spawner;

use crate::image::CoverFingerprint;
use crate::image::colors::extract_palette;
use crate::render::palette::CoverPalette;

use super::source::load_source;
use super::types::OriginalImageError;

/// 复用源文件缓存，后台解码未经显示缩放或裁切的 RGBA 图像。
pub(super) async fn fetch_original(
    source: SourceKind,
    url: &MediaUrl,
    client: &HttpClient,
    cache: Option<&Arc<CacheIndex>>,
    spawner: &Spawner,
) -> Result<RgbaImage, OriginalImageError> {
    let bytes = load_source(source, url, client, cache)
        .await
        .ok_or(OriginalImageError::Source)?;
    let image = spawner
        .spawn_blocking("tui.cover.original", move || {
            image::load_from_memory(&bytes).map(DynamicImage::into_rgba8)
        })
        .await??;
    Ok(image)
}

/// 解码产物:内存图 + 内容指纹 + 尽力而为的频谱色板。一次 `spawn_blocking` 内算完(都是 CPU 活儿)。
pub(super) struct DecodedCover {
    /// 解码后的内存图。
    pub(super) image: DynamicImage,

    /// 图片内容指纹(同一张图的不同 URL 靠它相认)。
    pub(super) fingerprint: CoverFingerprint,

    /// 从图提取的频谱色板(取色失败为 `None`)。
    pub(super) palette: Option<CoverPalette>,
}

/// 取一张封面并解码成内存图,优先磁盘缓存。
///
/// 命中:读盘原始压缩字节 → 解码。未命中(仅 Remote):下载 → 解码，并把下载字节写回
/// 缓存(`<source>/<hash>.<ext>`)。解码是 CPU 密集活儿，经
/// [`Spawner::spawn_blocking`] 落 blocking 池，
/// 不占 runtime worker。Local:直接读盘解码,不进缓存。
///
/// # Params:
///   - `source`: 来源(决定缓存子目录)
///   - `url`: 封面来源 URL
///   - `client`: isahc 客户端(Remote 走它)
///   - `cache`: 磁盘缓存(可缺;`None` 直连不缓存)
///   - `cfg`: 封面段配置(kmeans)
///   - `pixels`: 提交请求时的解码目标
///   - `spawner`: 下载 worker 所在的 runtime
///
/// # Return:
///   解码后的图 + 色板;任一步失败返回 `None`。
pub(super) async fn fetch_and_decode(
    source: SourceKind,
    url: &MediaUrl,
    client: &HttpClient,
    cache: Option<&Arc<CacheIndex>>,
    cfg: &Arc<CoverConfig>,
    pixels: CoverDecodePixelsConfig,
    spawner: &Spawner,
) -> Option<DecodedCover> {
    let source_bytes = load_source(source, url, client, cache).await?;
    let cfg = Arc::clone(cfg);

    let decoded = spawner.spawn_blocking(
        "tui.cover.decode",
        move || -> Result<DecodedCover, crate::image::decode::Error> {
            let image = crate::image::decode::display(&source_bytes, &pixels)?;
            mineral_log::debug!(target: "cover",
                    target_width = pixels.width().get(), target_height = pixels.height().get(),
                    decoded_width = image.width(), decoded_height = image.height(),
                    decoded_bytes = image.as_bytes().len(), "display cover decoded");
            let palette = extract_palette(&image, cfg.kmeans());
            let fingerprint = CoverFingerprint::of(&image)?;
            Ok(DecodedCover {
                image,
                fingerprint,
                palette,
            })
        },
    );

    match decoded.await {
        Ok(Ok(decoded)) => Some(decoded),
        Ok(Err(e)) => {
            mineral_log::warn!(target: "cover", url = %url, error = mineral_log::chain(&e), "decode failed");
            None
        }
        Err(e) => {
            mineral_log::warn!(target: "cover", url = %url, error = mineral_log::chain(&e), "decode task join failed");
            None
        }
    }
}
