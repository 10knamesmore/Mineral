//! 右栏封面编码请求的去重与接管测试。

use std::sync::Arc;

use color_eyre::eyre::eyre;
use mineral_common::revision::Revision;
use mineral_model::MediaUrl;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;

use crate::render::theme::Theme;
use crate::runtime::state::{AppState, View};
use crate::test_support::{
    default_theme, entry_views, solid_cover, song, state_with_playlists, with_name,
};

use crate::view::now_playing::{draw, url_for_view};

/// 面板尺寸用于驱动真实编码请求。
const PANEL: Rect = Rect::new(4, 3, 40, 20);

/// 两端有不同标题和封面；曲目选择第二首，避免把入口曲误当成当前选中项。
fn state_with_covers(cache_playlist: bool, cache_track: bool) -> color_eyre::Result<AppState> {
    let mut state = state_with_playlists()?;
    let from = MediaUrl::remote("https://example.com/playlist.jpg")?;
    let to = MediaUrl::remote("https://example.com/selected-track.jpg")?;
    let playlist = state
        .models
        .library
        .playlists
        .first_mut()
        .ok_or_else(|| eyre!("缺少歌单"))?;
    playlist.data.name = "Playlist detail".to_owned();
    playlist.data.cover_url = Some(from.clone());
    let playlist_id = playlist.data.id.clone();
    let mut selected = with_name(song("selected"), "Track detail");
    selected.cover_url = Some(to.clone());
    state.ui.browse.nav.opened_collection = Some(playlist_id.clone().into());
    state.models.library.tracks.insert(
        playlist_id,
        crate::runtime::state::CollectionTracks {
            duration_ms: None,
            fresh: true,
            revision: Revision::default(),
            entries: entry_views(vec![song("entry"), selected]),
            complete: true,
        },
    );
    state.ui.browse.collections.select(0);
    state.ui.browse.tracks.select(1);
    state.ui.browse.view.retempo(4);
    if cache_playlist {
        state
            .resources
            .images
            .cache
            .insert_test(&from, Arc::new(solid_cover(200, 0, 0)))?;
    }
    if cache_track {
        state
            .resources
            .images
            .cache
            .insert_test(&to, Arc::new(solid_cover(0, 0, 200)))?;
    }
    Ok(state)
}

/// 通过生产入口绘制右栏以触发封面编码请求。
fn render(state: &mut AppState, theme: &Theme, cover_in_flight: bool) -> color_eyre::Result<()> {
    crate::view::now_playing::prepare(PANEL, state, theme, cover_in_flight, false);
    let mut terminal = Terminal::new(TestBackend::new(52, 28))?;
    terminal.draw(|frame| draw(frame, PANEL, state, theme, cover_in_flight))?;
    Ok(())
}

/// 读取指定端点的真实封面身份。
fn cover_url(state: &AppState, view: View) -> color_eyre::Result<MediaUrl> {
    url_for_view(state, view).ok_or_else(|| eyre!("测试选中项应有封面"))
}

/// 两端图片只预热一次，后续过渡帧不重复提交编码。
#[tokio::test]
async fn covers_prewarm_both_endpoints_without_churn() -> color_eyre::Result<()> {
    let mut state = state_with_covers(true, true)?;
    state.resources.images.start_test_encoder();
    let theme = default_theme()?;
    let from = cover_url(&state, View::Collections)?;
    let to = cover_url(&state, View::Tracks)?;
    state.ui.browse.view.switch_to(View::Tracks);
    state.ui.browse.view.tick();
    render(&mut state, &theme, false)?;
    let pending = state.resources.images.encode_pending.clone();
    assert_eq!(pending.len(), 2, "只预热当前选中的两张图");
    assert!(pending.iter().any(|request| request.key.matches_url(&from)));
    assert!(pending.iter().any(|request| request.key.matches_url(&to)));
    state.ui.browse.view.tick();
    render(&mut state, &theme, false)?;
    assert_eq!(
        state.resources.images.encode_pending, pending,
        "固定尺寸不重复提交编码"
    );
    Ok(())
}

/// 飞行层接管时，本地详情不提交封面编码。
#[tokio::test]
async fn cover_in_flight_suppresses_local_encode_requests() -> color_eyre::Result<()> {
    let mut state = state_with_covers(true, true)?;
    state.resources.images.start_test_encoder();
    let theme = default_theme()?;
    state.ui.browse.view.switch_to(View::Tracks);
    for _ in 0..=4 {
        render(&mut state, &theme, true)?;
        assert!(
            state.resources.images.encode_pending.is_empty(),
            "被接管的两端不应自画或预热"
        );
        state.ui.browse.view.tick();
    }
    Ok(())
}
