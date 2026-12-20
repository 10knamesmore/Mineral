//! 登录与 daemon 启动共用各来源的配置转换。只有 daemon 创建曲库与播放实例。

use std::error::Error as StdError;
use std::sync::Arc;
use std::time::Duration;

use mineral_channel_apple_music::{
    AlbumCacheConfig as AppleMusicAlbumCacheConfig, AppleMusicChannel, AppleMusicConfig,
    Result as AppleMusicResult, load_stored as load_apple_music,
};
use mineral_channel_bilibili::{
    BilibiliChannel, BilibiliConfig, Result as BilibiliResult, load_stored as load_bilibili,
};
use mineral_channel_core::MusicChannel;
use mineral_channel_local::LocalLibrary;
use mineral_channel_mineral::MineralChannel;
use mineral_channel_netease::config::{AlbumCacheConfig, PlaylistFetchConfig, RequestsConfig};
use mineral_channel_netease::{
    NeteaseChannel, NeteaseConfig, Result as NeteaseResult, load_stored as load_netease,
};
use mineral_model::SourceKind;
use mineral_playback::{PlaybackProvider, PlaybackRegistry};
use mineral_server::config::SourcesConfig;
use mineral_server::{ServerStore, SourceBackends};

use crate::error::Result;

/// 目录查询和播放共用同一来源实例。单个来源初始化失败时，其他来源仍可用。
pub(crate) fn build(persist: &ServerStore, sources: &SourcesConfig) -> Result<SourceBackends> {
    let mut channels = Vec::<Arc<dyn MusicChannel>>::new();
    let mut providers = Vec::<Arc<dyn PlaybackProvider>>::new();
    // 聚合收藏排在歌单列表首位，曲目由各自的来源播放。
    channels.push(Arc::new(MineralChannel::new(Arc::new(persist.clone()))));
    match mineral_paths::data_dir() {
        Ok(data_dir) => {
            let library = Arc::new(LocalLibrary::new(
                Arc::new(persist.scope(SourceKind::LOCAL)),
                data_dir.join("local-covers"),
                sources.local().roots().clone(),
            ));
            channels.push(library.clone());
            providers.push(library);
        }
        Err(error) => warn_source_skipped("local", &error),
    }
    match build_apple_music(persist, sources) {
        Ok(Some(apple)) => {
            channels.push(apple.clone());
            providers.push(apple);
        }
        Ok(None) => {}
        Err(error) => warn_source_skipped("Apple Music", &error),
    }
    match build_netease(persist, sources) {
        Ok(Some(netease)) => {
            channels.push(netease.clone());
            providers.push(netease);
        }
        Ok(None) => mineral_log::info!(target: "channel", "netease 未登录,跳过"),
        Err(error) => warn_source_skipped("netease", &error),
    }
    match build_bilibili(persist, sources) {
        Ok(bilibili) => {
            channels.push(bilibili.clone());
            providers.push(bilibili);
        }
        Err(error) => warn_source_skipped("bilibili", &error),
    }
    Ok(SourceBackends::builder()
        .channels(channels)
        .playback(PlaybackRegistry::new(providers)?)
        .build())
}

/// 底层错误链可能含有凭证内容，只报告来源和外层错误。
fn warn_source_skipped(source: &str, error: &dyn StdError) {
    mineral_log::warn!(target: "channel", source, %error, "音乐来源初始化失败，已跳过");
    eprintln!("{source} 初始化失败，已跳过：{error}");
}

/// 仅传递播放设备文件路径，登录和启动时均不打开该文件。
pub(crate) fn apple_music_config(sources: &SourcesConfig) -> AppleMusicConfig {
    let section = sources.am();
    AppleMusicConfig::builder()
        .proxy(section.proxy().clone())
        .timeout_secs(*section.timeout_secs())
        .developer_token_cache_ttl(Duration::from_secs(
            u64::from(section.developer_token_cache_ttl_days().get()) * 24 * 60 * 60,
        ))
        .lyrics_translation_language(section.lyrics_translation_language().clone())
        .lyrics_romanization_script(section.lyrics_romanization_script().clone())
        .album_cache(
            AppleMusicAlbumCacheConfig::builder()
                .ttl_days(*section.album_cache().ttl_days())
                .ttl_jitter_days(*section.album_cache().ttl_jitter_days())
                .build(),
        )
        .device_file(section.device_file().clone())
        .media_concurrency(*section.media_concurrency())
        .startup_buffer(Duration::from_secs(u64::from(
            section.startup_buffer_secs().get(),
        )))
        .fragment_header_prefetch_bytes(*section.fragment_header_prefetch_bytes())
        .build()
}

fn build_apple_music(
    persist: &ServerStore,
    sources: &SourcesConfig,
) -> AppleMusicResult<Option<Arc<AppleMusicChannel>>> {
    let Some(auth) = load_apple_music()? else {
        return Ok(None);
    };
    let channel = AppleMusicChannel::with_credential(
        &apple_music_config(sources),
        auth,
        Some(Arc::new(persist.scope(SourceKind::APPLE_MUSIC))),
    )?;
    Ok(Some(Arc::new(channel)))
}

pub(crate) fn netease_config(sources: &SourcesConfig) -> NeteaseConfig {
    let section = sources.netease();
    NeteaseConfig::builder()
        .album_cache(
            AlbumCacheConfig::builder()
                .ttl_days(*section.album_cache().ttl_days())
                .ttl_jitter_days(*section.album_cache().ttl_jitter_days())
                .build(),
        )
        .playlist_fetch(
            PlaylistFetchConfig::builder()
                .batch_size(*section.playlist_fetch().batch_size())
                .max_concurrent(*section.playlist_fetch().max_concurrent())
                .build(),
        )
        .requests(
            RequestsConfig::builder()
                .album_detail_requests_per_second(
                    *section.requests().album_detail_requests_per_second(),
                )
                .retry_delays(
                    section
                        .requests()
                        .retry_delays_ms()
                        .iter()
                        .map(|delay| Duration::from_millis(delay.get()))
                        .collect(),
                )
                .build(),
        )
        .max_connections(*section.max_connections())
        .proxy(section.proxy().clone())
        .timeout_secs(*section.timeout_secs())
        .build()
}

fn build_netease(
    persist: &ServerStore,
    sources: &SourcesConfig,
) -> NeteaseResult<Option<Arc<NeteaseChannel>>> {
    let Some(auth) = load_netease()? else {
        return Ok(None);
    };
    let channel = NeteaseChannel::with_credential(
        &netease_config(sources),
        &auth.music_u,
        auth.user_id,
        Some(Arc::new(persist.scope(SourceKind::NETEASE))),
    )?;
    Ok(Some(Arc::new(channel)))
}

pub(crate) fn bilibili_config(sources: &SourcesConfig) -> BilibiliConfig {
    let section = sources.bilibili();
    BilibiliConfig::builder()
        .max_connections(*section.max_connections())
        .proxy(section.proxy().clone())
        .timeout_secs(*section.timeout_secs())
        .build()
}

/// 未登录时使用 guest 模式，仍可搜索、浏览和播放公开内容。
fn build_bilibili(
    persist: &ServerStore,
    sources: &SourcesConfig,
) -> BilibiliResult<Arc<BilibiliChannel>> {
    let config = bilibili_config(sources);
    let channel = match load_bilibili()? {
        Some(auth) => BilibiliChannel::with_credential(
            &config,
            &auth,
            Some(Arc::new(persist.scope(SourceKind::BILIBILI))),
        )?,
        None => BilibiliChannel::new(&config)?,
    };
    Ok(Arc::new(channel))
}
