//! 搜索页在同一次按键处理中执行意图。搜索词、来源和类型由当前会话提供。

use std::time::Duration;

use crossterm::event::KeyEvent;
use mineral_channel_core::ChannelCaps;
use mineral_model::{ArtistId, Song, SourceKind};
use mineral_protocol::{DownloadTarget, QueueContextWire};
use mineral_task::Priority;
use rustc_hash::FxHashMap;

use crate::app::App;
use crate::app::page::Page;
use crate::config::BehaviorConfig;
use crate::render::anim::ticks16_from_ms;
use crate::runtime::action::Action;
use crate::runtime::backend::Backend;
use crate::runtime::keymap::Keymap;
use crate::runtime::prefetch::submit_detail_tasks;
use crate::runtime::state::{AppState, LibraryData};

use super::DetailFetch;

#[derive(Clone, Copy)]
pub(crate) struct SearchCtx<'a> {
    pub(super) caps: &'a FxHashMap<SourceKind, ChannelCaps>,
    pub(super) library: &'a LibraryData,
    pub(super) keymap: &'a Keymap,
    pub(super) behavior: &'a BehaviorConfig,
    pub(super) sweep_ticks: u16,
}

pub(crate) enum SearchEffect {
    PlayQueue {
        queue: Vec<Song>,
        target: usize,
        context: QueueContextWire,
    },
    Download(Box<Song>),
    /// 批次从 0 开始，首批建立订阅，其余沿用该订阅。
    Read(u64),
    FetchArtistAlbums {
        id: ArtistId,
        batch: u64,
    },
    Dispatch(Action),
    None,
}

impl App {
    pub(in crate::app) fn handle_channel_search_key(&mut self, key: &KeyEvent) {
        let anim = self.state.cfg.animation();
        let effect = self.state.ui.channel_search.on_key(
            key,
            SearchCtx {
                caps: &self.state.models.caps,
                library: &self.state.models.library,
                keymap: &self.keymap,
                behavior: self.state.cfg.behavior(),
                sweep_ticks: ticks16_from_ms(*anim.sweep_ms(), *anim.frame_tick_ms()),
            },
        );
        self.apply_search_effect(effect);
    }

    pub(super) fn apply_search_effect(&mut self, effect: SearchEffect) {
        match effect {
            SearchEffect::PlayQueue {
                queue,
                target,
                context,
            } => self.play_queue(queue, target, context),
            SearchEffect::Download(song) => {
                self.client.download(DownloadTarget::Song(song));
            }
            SearchEffect::Read(batch) => {
                let page = &mut self.state.ui.channel_search;
                if let Some(source) = page.source
                    && let Some(session) = page.current_mut()
                    && let Err(error) = session.request(self.client.as_ref(), source, batch)
                {
                    self.report_submit_error(error);
                }
            }
            SearchEffect::FetchArtistAlbums { id, batch } => {
                if let Err(error) = self.state.request_artist_albums(
                    self.client.as_ref(),
                    &id,
                    batch,
                    Priority::User,
                ) {
                    self.report_submit_error(error);
                }
            }
            SearchEffect::Dispatch(action) => self.dispatch(action),
            SearchEffect::None => {}
        }
    }
}

impl AppState {
    /// 非当前会话仍需退订。预览只为停留超过防抖窗口的栈顶实体发起一次。
    pub(crate) fn prefetch_search(&mut self, client: &dyn Backend) {
        self.ui.channel_search.release_subscriptions(client);
        self.release_artist_album_subscriptions(client);
        let page = &mut self.ui.channel_search;
        let debounce = Duration::from_millis(*self.cfg.search().channel().detail_debounce_ms());
        if !page.active.on() || page.last_sel_change.elapsed() < debounce {
            return;
        }
        let selected_at = page.last_sel_change;
        let Some(frame) = page
            .active_results_mut()
            .and_then(|results| results.detail.current_mut())
            .filter(|frame| frame.needs_fetch())
        else {
            return;
        };
        let Some(fetch) = frame.entity.fetch() else {
            frame.mark_requested();
            return;
        };
        let source = fetch.source();
        let cover = frame.entity.cover().cloned();
        if let Some(url) = cover {
            self.resources.images.register_sources([(source, url)]);
        }
        let priority = match &fetch {
            DetailFetch::AlbumDetail(id) => {
                if !self
                    .models
                    .library
                    .needs_album(id, Priority::User, selected_at)
                {
                    frame.mark_requested();
                    return;
                }
                Priority::User
            }
            DetailFetch::PlaylistDetail(_) | DetailFetch::Artist(_) => Priority::Background,
        };
        if let DetailFetch::Artist(id) = &fetch
            && self.request_artist_albums(client, id, 0, priority).is_err()
        {
            return;
        }
        if submit_detail_tasks(client, &mut self.models.library, fetch, priority).is_err() {
            return;
        }
        if let Some(frame) = self
            .ui
            .channel_search
            .active_results_mut()
            .and_then(|results| results.detail.current_mut())
        {
            frame.mark_requested();
        }
    }
}
