//! 「转 Client」的领域动作执行器:播放控制 / love / 下载。
//!
//! 实现 `App` 的播放控制、love 与下载；入口由 `App::dispatch` 调用。

use mineral_model::{PlaylistEntry, RefreshScope, Song};
use mineral_protocol::{DownloadTarget, LibraryEvent, QueueContextWire, ReadIntent};
use mineral_script::CopyTemplateCtx;

use crate::app::App;
use crate::components::popup::{ContainerRef, MenuAction};
use crate::components::toast::notifications::{TextTint, tinted_text_item};
use crate::runtime::backend::PlaybackCommand;
use crate::runtime::prefetch::read_detail;
use crate::runtime::state::{DetailFetch, EntityRef, PageKind, SearchState, View};

/// 容器入队模式:替换队列起播 / 追加到队尾 / 按序插播(由 `PlayContainer` /
/// `AppendContainer` / `PlayNextContainer` 决定)。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlayMode {
    /// 替换队列并起播首曲。
    Replace,

    /// 追加到队尾。
    Append,

    /// 按原顺序插到当前曲之后；daemon 队列为空时从头插入，不自动起播。
    InsertNext,
}

pub(crate) enum PlaybackIntent {
    Container(DetailFetch, PlayMode),

    Selection(Box<PendingPlaylistPlay>),

    Ready(PlaybackCommand),
}

impl PlaybackIntent {
    fn matches(&self, fetch: &DetailFetch) -> bool {
        match self {
            Self::Container(key, _) => key == fetch,
            Self::Selection(pending) => {
                matches!(fetch, DetailFetch::PlaylistDetail(id) if *id == pending.playlist)
            }
            Self::Ready(_) => false,
        }
    }
}

/// 等待补齐后执行的歌单起播；位置使用原始 relation index，过滤词在发起时固定。
pub(crate) struct PendingPlaylistPlay {
    /// 发起起播的歌单。
    playlist: mineral_model::PlaylistId,

    /// 发起操作时的条目；补齐后同时核对原始位置和歌曲身份。
    target: PlaylistEntry,

    /// 仅播放匹配项时使用的查询词；None 表示整张歌单。
    query: Option<String>,

    /// 发起操作时的展示名称。
    name: Option<String>,
}

impl PendingPlaylistPlay {
    /// 在完整结果中按原位置定位，并复用本地搜索的匹配和稳定排序语义。
    fn resolve(&self, entries: &[PlaylistEntry]) -> Option<(Vec<Song>, usize)> {
        let mut search = SearchState::new();
        if let Some(query) = &self.query {
            search.insert_text(query);
        }
        let order = search.song_order(entries.iter().map(|entry| &entry.song));
        let selected = order.iter().filter_map(|i| entries.get(i));
        let target = selected.clone().position(|entry| {
            entry.index == self.target.index && entry.song.id == self.target.song.id
        })?;
        Some((selected.map(|entry| entry.song.clone()).collect(), target))
    }
}

impl App {
    /// 空格键:有当前曲目时在 pause/resume 间切换;没歌时无动作。
    pub(crate) fn toggle_play_pause(&mut self) {
        if self.state.models.playback.track.is_none() {
            return;
        }
        if self.state.models.playback.playing {
            self.client.playback(PlaybackCommand::Pause);
        } else {
            self.client.playback(PlaybackCommand::Resume);
        }
    }

    /// 在当前音量上加/减 `delta`,clamp 到 0..=100,只发命令。
    pub(crate) fn nudge_volume(&mut self, delta: i16) {
        let cur = i16::from(self.state.models.playback.volume_pct);
        let new = cur.saturating_add(delta).clamp(0, 100);
        let pct = u8::try_from(new).unwrap_or(self.state.models.playback.volume_pct);
        self.client.playback(PlaybackCommand::SetVolume(pct));
    }

    /// 相对当前位置跳 `delta_s` 秒,clamp 到 [0, duration];时长未知时无法 clamp,不跳。
    pub(crate) fn seek_relative(&mut self, delta_s: i64) {
        let Some(dur_ms) = self.state.models.playback.duration_ms() else {
            return;
        };
        let cur = i64::try_from(self.state.models.playback.position_ms).unwrap_or(0);
        let max = i64::try_from(dur_ms).unwrap_or(0);
        let new_ms = cur
            .saturating_add(delta_s.saturating_mul(1000))
            .clamp(0, max);
        let new_u = u64::try_from(new_ms).unwrap_or(0);
        self.seek_to(new_u);
    }

    /// 发出 seek 请求并反馈操作，进度与歌词位置仍等待后端确认。
    pub(crate) fn seek_to(&mut self, position_ms: u64) {
        self.client.playback(PlaybackCommand::Seek(position_ms));
        self.state.ui.transport.on_seek(self.state.cfg.animation());
    }

    /// 请求切换当前页面选中歌曲的喜欢态。Search 取结果或详情曲目，Browse 取
    /// Library 曲目；容器行、空行和全屏态不操作。
    pub(crate) fn toggle_love_selection(&mut self) {
        let song = match self.state.page_kind() {
            PageKind::Search => match self
                .state
                .ui
                .channel_search
                .selected_entity(&self.state.models.library)
            {
                Some(EntityRef::Song(song)) => Some(*song),
                Some(EntityRef::Album(_) | EntityRef::Artist(_) | EntityRef::Playlist(_))
                | None => None,
            },
            PageKind::Browse => {
                if self.state.ui.browse.fullscreen.on()
                    || self.state.ui.browse.view.current() != View::Tracks
                {
                    return;
                }
                self.state
                    .filtered_tracks()
                    .get(self.state.ui.browse.tracks.scroll().sel())
                    .map(|entry| entry.data.song.clone())
            }
        };
        let Some(song) = song else {
            return;
        };
        mineral_log::info!(
            target: "tui",
            song_id = %song.id,
            page = ?self.state.page_kind(),
            "切换当前页面选中歌曲的喜欢状态"
        );
        self.client.toggle_love(song);
    }

    /// 执行 PopMenu 确认的动作(队列操作转 client;复制走系统剪贴板)。
    pub(crate) fn run_menu_action(&mut self, action: MenuAction) {
        match action {
            MenuAction::SaveQueue => self.open_save_queue_prompt(),
            MenuAction::RenamePlaylist { id, name } => self.open_rename_playlist_prompt(id, name),
            MenuAction::DeletePlaylist(id) => self
                .client
                .playlist_operation(mineral_protocol::PlaylistOp::Delete { id }),
            MenuAction::Play {
                queue,
                target,
                context,
            } => self.play_queue(queue, target, context),
            MenuAction::PlayNext { song, context } => {
                self.enqueue_songs(vec![*song], PlayMode::InsertNext, context);
            }
            MenuAction::Append { song, context } => {
                self.enqueue_songs(vec![*song], PlayMode::Append, context);
            }
            MenuAction::Download(song) => {
                self.client.download(DownloadTarget::Song(song));
            }
            MenuAction::QueueEdit(op) => self.apply_queue_edit(op),
            MenuAction::PlayContainer(container) => {
                self.start_container_play(&container, PlayMode::Replace);
            }
            MenuAction::AppendContainer(container) => {
                self.start_container_play(&container, PlayMode::Append);
            }
            MenuAction::PlayNextContainer(container) => {
                self.start_container_play(&container, PlayMode::InsertNext);
            }
            MenuAction::Copy(text) => self.copy_to_clipboard(&text),
            MenuAction::CopyImage { source, url } => self.copy_image_to_clipboard(source, url),
            MenuAction::CopyTemplate { index, mut ctx } => {
                if let CopyTemplateCtx::Album(album) = &mut ctx
                    && let Some(detail) = self.state.models.library.album_details.get(&album.id)
                {
                    **album = detail.to_album();
                }
                match self.render_local_copy_template(index, ctx) {
                    Ok(text) => self.copy_to_clipboard(&text),
                    Err(error) => {
                        mineral_log::warn!(target: "tui.script", index, error = mineral_log::chain(&error), "local copy template failed");
                        self.notifications.flash(tinted_text_item(
                            "Could not copy selection".to_owned(),
                            TextTint::Error,
                        ));
                    }
                }
            }
        }
    }

    /// 下载当前视图选中项:Playlists 整张歌单 / Library 单曲。全屏态屏蔽。
    pub(crate) fn download_selection(&mut self) {
        if self.state.ui.browse.fullscreen.on() {
            return;
        }
        match self.state.ui.browse.view.current() {
            View::Collections => {
                let id = self
                    .state
                    .selected_playlist_in_list()
                    .map(|p| p.data.id.clone());
                if let Some(id) = id {
                    self.client.download(DownloadTarget::Playlist(id));
                }
            }
            View::Tracks => {
                let song = self
                    .state
                    .filtered_tracks()
                    .get(self.state.ui.browse.tracks.scroll().sel())
                    .map(|entry| entry.data.song.clone());
                if let Some(song) = song {
                    self.client.download(DownloadTarget::Song(Box::new(song)));
                }
            }
        }
    }

    /// 容器「播放全部 / 加入队列 / 按序插播」入口:已加载曲目直接入队;未加载则派发详情拉取 +
    /// 登记待兑现意图,`*Fetched` 到货由 [`Self::fulfill_pending_container`] 入队。
    fn start_container_play(&mut self, container: &ContainerRef, mode: PlayMode) {
        if mode == PlayMode::Replace {
            self.cancel_pending_play();
        }
        // 先 owned 取出已加载曲目(释放对 state 的借用),再碰 client / pending。
        if let Some(songs) = self.container_loaded_songs(container) {
            self.enqueue_songs(songs, mode, container_context(container));
            return;
        }
        let fetch = container_fetch(container);
        if let Err(error) = read_detail(
            &*self.client,
            &mut self.state.models.library,
            fetch.clone(),
            ReadIntent::Foreground,
        ) {
            self.report_submit_error(error);
            return;
        }
        let intent = PlaybackIntent::Container(fetch, mode);
        if mode == PlayMode::Replace {
            self.pending_playback.push_front(intent);
        } else {
            self.pending_playback.push_back(intent);
        }
    }

    /// 整张操作复用曲库中完整的歌单或专辑曲目；艺人热曲由详情订阅获取。
    fn container_loaded_songs(&self, container: &ContainerRef) -> Option<Vec<Song>> {
        match container {
            ContainerRef::Playlist(p) => {
                let views = self.state.models.library.tracks.get(&p.id)?;
                if !self.state.models.library.playlist_complete(&p.id) {
                    return None;
                }
                Some(views.iter().map(|entry| entry.data.song.clone()).collect())
            }
            ContainerRef::Album(album) => self
                .state
                .models
                .library
                .album_details
                .get(&album.id)
                .map(|detail| &detail.tracks)
                .filter(|tracks| tracks.fresh)
                .map(|tracks| tracks.iter().map(|entry| entry.data.song.clone()).collect()),
            ContainerRef::Artist(_) => None,
        }
    }

    /// 原子替换 queue 并起播 exact target;structured reject 由完成事件提示。
    pub(crate) fn play_queue(
        &mut self,
        songs: Vec<Song>,
        target: usize,
        context: mineral_protocol::QueueContextWire,
    ) {
        self.cancel_pending_play();
        if let mineral_protocol::QueueContextWire::Playlist { id, name } = &context
            && let Some(tracks) = self
                .state
                .models
                .library
                .tracks
                .get(id)
                .filter(|tracks| !tracks.complete)
            && let Some(selected) = songs.get(target)
        {
            // 相同 SongId 的第几次出现必须保留，不能把重复歌曲都定位到首个 occurrence。
            let occurrence = songs
                .iter()
                .take(target)
                .filter(|song| song.id == selected.id)
                .count();
            if let Some(entry) = tracks
                .iter()
                .filter(|entry| entry.data.song.id == selected.id)
                .nth(occurrence)
            {
                let query = (self.state.cfg.behavior().filter_play_scope().matches_only()
                    && !self.state.ui.browse.active_search().query().is_empty())
                .then(|| self.state.ui.browse.active_search().query().to_owned());
                let pending = PendingPlaylistPlay {
                    playlist: id.clone(),
                    target: PlaylistEntry::builder()
                        .index(entry.data.index)
                        .song(entry.data.song.clone())
                        .build(),
                    query,
                    name: name.clone(),
                };
                if let Err(error) = read_detail(
                    &*self.client,
                    &mut self.state.models.library,
                    DetailFetch::PlaylistDetail(id.clone()),
                    ReadIntent::Foreground,
                ) {
                    self.report_submit_error(error);
                    return;
                }
                self.pending_playback
                    .push_front(PlaybackIntent::Selection(Box::new(pending)));
                mineral_log::info!(target: "tui", playlist = %id, "等待完整歌单后起播");
                return;
            }
        }
        self.client.play_queue(songs, target, context);
    }

    /// 将容器曲目作为一次请求提交，空容器不操作。
    /// Replace 替换队列并起播首曲；Append / InsertNext 由 daemon 按原序整组入队。
    /// `context` 随整组传递，使每首歌起播时归属该容器。
    fn enqueue_songs(
        &mut self,
        songs: Vec<Song>,
        mode: PlayMode,
        context: mineral_protocol::QueueContextWire,
    ) {
        if songs.is_empty() {
            return;
        }
        mineral_log::info!(
            target: "tui",
            mode = ?mode,
            count = songs.len(),
            context = ?context,
            "enqueue container songs"
        );
        let command = match mode {
            PlayMode::Replace => return self.client.play_queue(songs, 0, context),
            PlayMode::Append => PlaybackCommand::Append(songs, context),
            PlayMode::InsertNext => PlaybackCommand::InsertNext(songs, context),
        };
        self.pending_playback
            .push_back(PlaybackIntent::Ready(command));
        self.flush_additions();
    }

    fn cancel_pending_play(&mut self) {
        if matches!(
            self.pending_playback.front(),
            Some(PlaybackIntent::Container(_, PlayMode::Replace) | PlaybackIntent::Selection(_))
        ) {
            self.pending_playback.pop_front();
            self.flush_additions();
        }
    }

    pub(crate) fn switch_track(&mut self, command: PlaybackCommand) {
        self.cancel_pending_play();
        self.client.playback(command);
    }

    fn flush_additions(&mut self) {
        while matches!(
            self.pending_playback.front(),
            Some(PlaybackIntent::Ready(_))
        ) {
            if let Some(PlaybackIntent::Ready(command)) = self.pending_playback.pop_front() {
                self.client.playback(command);
            }
        }
    }

    /// 同一份详情可以满足多次入队。只在仍有对应操作时复制曲目，追加与插播按提交顺序发出。
    pub(crate) fn fulfill_pending_container(&mut self, ev: &LibraryEvent) {
        if self.pending_playback.is_empty() {
            return;
        }
        let key = match ev {
            LibraryEvent::PlaylistDetailFetched {
                id,
                detail,
                fresh: true,
            } if detail.complete => DetailFetch::PlaylistDetail(id.clone()),
            LibraryEvent::PlaylistDetailFailed { id } => DetailFetch::PlaylistDetail(id.clone()),
            LibraryEvent::AlbumDetailFetched {
                id, fresh: true, ..
            }
            | LibraryEvent::AlbumDetailFailed { id } => DetailFetch::AlbumDetail(id.clone()),
            LibraryEvent::ArtistDetailFetched { id, .. }
            | LibraryEvent::ArtistDetailFailed { id } => DetailFetch::Artist(id.clone()),
            _ => return,
        };
        if !self
            .pending_playback
            .iter()
            .any(|intent| intent.matches(&key))
        {
            return;
        }
        if matches!(
            ev,
            LibraryEvent::PlaylistDetailFailed { .. }
                | LibraryEvent::AlbumDetailFailed { .. }
                | LibraryEvent::ArtistDetailFailed { .. }
        ) {
            self.pending_playback.retain(|intent| !intent.matches(&key));
            self.notifications.flash(tinted_text_item(
                "Could not load tracks".to_owned(),
                TextTint::Error,
            ));
            self.flush_additions();
            return;
        }
        self.pending_playback.retain_mut(|intent| {
            if !intent.matches(&key) {
                return true;
            }
            if let PlaybackIntent::Selection(pending) = intent
                && let LibraryEvent::PlaylistDetailFetched { id, detail, .. } = ev
            {
                if let Some((songs, target)) = pending.resolve(&detail.playlist.entries) {
                    self.client.play_queue(
                        songs,
                        target,
                        QueueContextWire::Playlist {
                            id: id.clone(),
                            name: pending.name.take(),
                        },
                    );
                } else {
                    self.notifications.flash(tinted_text_item(
                        "The selected playlist entry has changed".to_owned(),
                        TextTint::Error,
                    ));
                }
                return false;
            }
            let PlaybackIntent::Container(_, mode) = intent else {
                return true;
            };
            let (songs, context) = match ev {
                LibraryEvent::AlbumDetailFetched { id, album, .. } => (
                    album
                        .tracks
                        .iter()
                        .map(|track| track.song.clone())
                        .collect(),
                    QueueContextWire::Album {
                        id: id.clone(),
                        name: Some(album.name.clone()),
                    },
                ),
                LibraryEvent::PlaylistDetailFetched { id, detail, .. } => (
                    detail
                        .playlist
                        .entries
                        .iter()
                        .map(|entry| entry.song.clone())
                        .collect(),
                    QueueContextWire::Playlist {
                        id: id.clone(),
                        name: Some(detail.playlist.name.clone()),
                    },
                ),
                LibraryEvent::ArtistDetailFetched { id, artist } => (
                    artist.songs.clone(),
                    QueueContextWire::Artist {
                        id: id.clone(),
                        name: Some(artist.name.clone()),
                    },
                ),
                _ => return false,
            };
            if songs.is_empty() {
                return false;
            }
            *intent = PlaybackIntent::Ready(match mode {
                PlayMode::Replace => {
                    self.client.play_queue(songs, 0, context);
                    return false;
                }
                PlayMode::Append => PlaybackCommand::Append(songs, context),
                PlayMode::InsertNext => PlaybackCommand::InsertNext(songs, context),
            });
            true
        });
        self.flush_additions();
    }

    /// A refreshed detail must not fulfill a playback intent attached to the discarded read.
    pub(crate) fn invalidate_pending_collection_playback(&mut self, scope: &RefreshScope) {
        self.pending_playback.retain(|intent| match intent {
            PlaybackIntent::Container(fetch, _) => !fetch.affected_by(scope),
            PlaybackIntent::Selection(pending) => {
                !DetailFetch::PlaylistDetail(pending.playlist.clone()).affected_by(scope)
            }
            PlaybackIntent::Ready(_) => true,
        });
        self.flush_additions();
    }
}

/// 容器 → 其详情拉取目标(`DetailFetch` 区分实体类型和身份)。
fn container_fetch(container: &ContainerRef) -> DetailFetch {
    match container {
        ContainerRef::Album(a) => DetailFetch::AlbumDetail(a.id.clone()),
        ContainerRef::Playlist(p) => DetailFetch::PlaylistDetail(p.id.clone()),
        ContainerRef::Artist(a) => DetailFetch::Artist(a.id.clone()),
    }
}

/// 容器 → 其起播队列语境(埋点 provenance:整张专辑 / 整个歌单 / artist 热门曲各归其身份)。
/// 曲目已加载时立即入队走它;未加载走拉取,到货后由 [`App::fulfill_pending_container`] 按
/// 事件 id 重新定出同一语境。
fn container_context(container: &ContainerRef) -> mineral_protocol::QueueContextWire {
    match container {
        ContainerRef::Album(a) => QueueContextWire::Album {
            id: a.id.clone(),
            name: Some(a.name.clone()),
        },
        ContainerRef::Playlist(p) => QueueContextWire::Playlist {
            id: p.id.clone(),
            name: Some(p.name.clone()),
        },
        ContainerRef::Artist(a) => QueueContextWire::Artist {
            id: a.id.clone(),
            name: Some(a.name.clone()),
        },
    }
}

#[cfg(test)]
mod tests {
    use mineral_model::{Album, AlbumId, Artist, ArtistId, SourceKind};
    use mineral_protocol::{LibraryEvent, QueueContextWire};

    use super::{PlayMode, PlaybackIntent};
    use crate::components::popup::{ContainerRef, MenuAction};
    use crate::runtime::state::DetailFetch;
    use crate::test_support::{app_with_library_probed, endserenading};

    /// 首批起播等待完整结果；补进中间缺口后仍定位到同一重复歌曲 occurrence。
    #[test]
    fn partial_playlist_waits_for_complete_queue_and_preserves_occurrence() -> color_eyre::Result<()>
    {
        use mineral_channel_core::PlaylistDetail;
        use mineral_model::{CollectionIndex, Playlist, PlaylistEntry, PlaylistId};
        let (mut app, queue_ops) = app_with_library_probed(2, 1)?;
        let id = PlaylistId::new(SourceKind::NETEASE, "p1");
        let repeated = mineral_test::song("repeat");
        let preview_entries = [0, 2]
            .into_iter()
            .map(|index| {
                PlaylistEntry::builder()
                    .index(CollectionIndex::new(index))
                    .song(repeated.clone())
                    .build()
            })
            .collect::<Vec<_>>();
        let preview = LibraryEvent::PlaylistDetailFetched {
            fresh: true,
            id: id.clone(),
            detail: Box::new(PlaylistDetail {
                playlist: Playlist::builder()
                    .id(id.clone())
                    .name("p".to_owned())
                    .track_count(3)
                    .entries(preview_entries)
                    .build(),
                complete: false,
            }),
        };
        // Replace the fixture's complete data with an actual first response.
        app.state.models.library.tracks.remove(&id);
        app.state.apply(&preview);
        app.play_queue(
            vec![repeated.clone(), repeated.clone()],
            1,
            QueueContextWire::Playlist {
                id: id.clone(),
                name: Some("p".to_owned()),
            },
        );
        app.fulfill_pending_container(&preview);
        assert!(
            queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("{e}"))?
                .is_empty(),
            "首批不得入队"
        );
        let full = LibraryEvent::PlaylistDetailFetched {
            fresh: true,
            id: id.clone(),
            detail: Box::new(PlaylistDetail::complete(
                Playlist::builder()
                    .id(id)
                    .name("p".to_owned())
                    .track_count(3)
                    .entries(PlaylistEntry::enumerate(vec![
                        repeated.clone(),
                        mineral_test::song("middle"),
                        repeated.clone(),
                    ]))
                    .build(),
            )),
        };
        app.state.apply(&full);
        app.fulfill_pending_container(&full);
        assert_eq!(
            *queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("{e}"))?,
            vec![("play_queue", format!("3:2:{}", repeated.id.qualified()))]
        );
        assert!(app.pending_playback.is_empty());
        Ok(())
    }

    /// 造带 `n` 首曲的专辑(容器播放测试素材)。
    fn album_with_songs(raw: &str, n: usize) -> Album {
        Album::builder()
            .id(AlbumId::new(SourceKind::NETEASE, raw))
            .name(format!("album {raw}"))
            .tracks(mineral_model::AlbumTrack::enumerate(endserenading(n)))
            .build()
    }

    /// 容器播放全部(专辑曲目未加载)→ 先派发拉取 + 挂 pending、无即时入队;AlbumDetailFetched
    /// 到货 fulfill → atomic PlayQueue(全曲,target 0)。
    #[test]
    fn container_play_all_fetches_then_enqueues() -> color_eyre::Result<()> {
        let (mut app, queue_ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        let album = album_with_songs("al1", 3);
        let first_id = album
            .tracks
            .first()
            .map(|track| track.song.id.qualified())
            .ok_or_else(|| color_eyre::eyre::eyre!("素材应有曲"))?;
        // 结果列专辑只有壳(无 songs)→ 触发拉取。
        let shell = Album::builder()
            .id(album.id.clone())
            .name(album.name.clone())
            .build();
        app.run_menu_action(MenuAction::PlayContainer(Box::new(ContainerRef::Album(
            Box::new(shell),
        ))));
        assert!(
            queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("锁中毒: {e}"))?
                .is_empty(),
            "拉取前不入队"
        );
        assert!(
            app.pending_playback
                .front()
                .is_some_and(|intent| intent.matches(&DetailFetch::AlbumDetail(album.id.clone()))),
            "已挂 pending 意图"
        );
        app.fulfill_pending_container(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: album.id.clone(),
            album: Box::new(album.clone()),
        });
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("锁中毒: {e}"))?;
        assert_eq!(
            *ops,
            vec![("play_queue", format!("3:0:{first_id}"))],
            "到货后整专辑与 target 0 原子提交"
        );
        assert!(app.pending_playback.is_empty(), "兑现后意图清除");
        Ok(())
    }

    /// 容器详情到货后，追加请求保留全部歌曲的顺序。
    #[test]
    fn container_append_all_keeps_order() -> color_eyre::Result<()> {
        let (mut app, queue_ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        let album = album_with_songs("al1", 2);
        let want: Vec<(&str, String)> = album
            .tracks
            .iter()
            .map(|track| ("append", track.song.id.qualified()))
            .collect();
        app.start_container_play(
            &ContainerRef::Album(Box::new(album.clone())),
            PlayMode::Append,
        );
        app.fulfill_pending_container(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: album.id.clone(),
            album: Box::new(album),
        });
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("锁中毒: {e}"))?;
        assert_eq!(*ops, want, "追加保留容器原序");
        Ok(())
    }

    /// 千首歌单的追加和插播各提交一次，避免歌曲数消耗请求额度。
    #[test]
    fn large_cached_playlist_submits_one_queue_request() -> color_eyre::Result<()> {
        use std::sync::Arc;

        use crate::test_support::{TestClient, app_with_long_library};

        for mode in [PlayMode::Append, PlayMode::InsertNext] {
            let mut app = app_with_long_library(/*len*/ 1000, /*sel_track*/ 0)?;
            let client = Arc::new(TestClient::default());
            app.client = client.clone();
            let playlist = app
                .state
                .models
                .library
                .playlists
                .first()
                .ok_or_else(|| color_eyre::eyre::eyre!("应有测试歌单"))?
                .data
                .clone();
            let songs = app
                .state
                .models
                .library
                .tracks
                .get(&playlist.id)
                .ok_or_else(|| color_eyre::eyre::eyre!("应有缓存曲目"))?
                .iter()
                .map(|entry| entry.data.song.clone())
                .collect::<Vec<_>>();
            app.state.models.queue.songs = songs.iter().take(500).cloned().collect();
            let container = Box::new(ContainerRef::Playlist(Box::new(playlist.clone())));
            let (operation, action) = if mode == PlayMode::Append {
                ("append", MenuAction::AppendContainer(container))
            } else {
                ("insert_next", MenuAction::PlayNextContainer(container))
            };
            app.run_menu_action(action);
            let operations = client
                .queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("queue_ops 锁中毒: {e}"))?;
            assert_eq!(
                *operations,
                songs
                    .iter()
                    .map(|song| (operation, song.id.qualified()))
                    .collect::<Vec<_>>(),
                "{mode:?} 应保留全部 1000 首及其顺序"
            );
            let contexts = client
                .queue_contexts
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("queue_contexts 锁中毒: {e}"))?;
            assert_eq!(
                *contexts,
                vec![(
                    operation,
                    QueueContextWire::Playlist {
                        id: playlist.id,
                        name: Some(playlist.name),
                    }
                )],
                "{mode:?} 整张歌单只提交一次"
            );
        }
        Ok(())
    }

    /// pending 按 id 配对:登记 al1 意图,到货 al2 不兑现、al1 意图保留。
    #[test]
    fn container_intent_matches_by_id() -> color_eyre::Result<()> {
        let (mut app, queue_ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        let key1 = DetailFetch::AlbumDetail(AlbumId::new(SourceKind::NETEASE, "al1"));
        app.pending_playback
            .push_back(PlaybackIntent::Container(key1.clone(), PlayMode::Replace));
        let al2 = album_with_songs("al2", 2);
        app.fulfill_pending_container(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: al2.id.clone(),
            album: Box::new(al2),
        });
        assert!(
            queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("锁中毒: {e}"))?
                .is_empty(),
            "非匹配 id 不入队"
        );
        assert!(
            app.pending_playback
                .front()
                .is_some_and(|intent| intent.matches(&key1)),
            "al1 意图仍在"
        );
        Ok(())
    }

    /// artist 播放只认热门曲那路:ArtistAlbumsFetched 不兑现、ArtistDetailFetched(带热门曲)才入队。
    #[test]
    fn artist_play_only_fulfills_detail_path() -> color_eyre::Result<()> {
        let (mut app, queue_ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        let aid = ArtistId::new(SourceKind::NETEASE, "ar1");
        app.pending_playback.push_back(PlaybackIntent::Container(
            DetailFetch::Artist(aid.clone()),
            PlayMode::Replace,
        ));
        // 专辑那路到货:不兑现。
        app.fulfill_pending_container(&LibraryEvent::ArtistAlbumsFetched {
            id: aid.clone(),
            batch: 0,
            albums: Vec::new(),
            complete: true,
        });
        assert!(
            queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("锁中毒: {e}"))?
                .is_empty(),
            "ArtistAlbums 路不兑现播放意图"
        );
        // 详情那路(带热门曲)到货:入队起播。
        let artist = Artist::builder()
            .id(aid.clone())
            .name("A".to_owned())
            .songs(endserenading(2))
            .build();
        let first = artist
            .songs
            .first()
            .map(|s| s.id.qualified())
            .ok_or_else(|| color_eyre::eyre::eyre!("热门曲应有"))?;
        app.fulfill_pending_container(&LibraryEvent::ArtistDetailFetched {
            id: aid.clone(),
            artist: Box::new(artist),
        });
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("锁中毒: {e}"))?;
        assert_eq!(
            ops.first(),
            Some(&("play_queue", format!("2:0:{first}"))),
            "热门曲路到货才起播"
        );
        Ok(())
    }

    /// 容器播放从专辑起播时必须携带 Album 语境，否则 albums-via-context 统计无法归属。
    #[test]
    fn container_play_carries_album_context() -> color_eyre::Result<()> {
        let (mut app, _ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        let contexts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        app.client = std::sync::Arc::new(crate::test_support::TestClient {
            queue_contexts: std::sync::Arc::clone(&contexts),
            ..crate::test_support::TestClient::default()
        });
        let album = album_with_songs("al1", 3);
        // 结果列专辑只有壳(无 songs)→ 触发拉取 + 挂 pending,到货再入队。
        let shell = Album::builder()
            .id(album.id.clone())
            .name(album.name.clone())
            .build();
        app.run_menu_action(MenuAction::PlayContainer(Box::new(ContainerRef::Album(
            Box::new(shell),
        ))));
        app.fulfill_pending_container(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: album.id.clone(),
            album: Box::new(album.clone()),
        });
        let got = contexts
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("queue_contexts 锁中毒: {e}"))?;
        assert_eq!(
            *got,
            vec![(
                "play_queue",
                mineral_protocol::QueueContextWire::Album {
                    id: album.id.clone(),
                    name: Some(album.name.clone()),
                }
            )],
            "容器专辑起播 PlayQueue 带 Album 语境(带标题快照)"
        );
        Ok(())
    }

    /// 整张专辑按原序提交一次插播请求，并携带 Album 语境。
    #[test]
    fn container_play_next_submits_one_batch_in_order() -> color_eyre::Result<()> {
        let (mut app, _ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        app.state.models.queue.songs = endserenading(1);
        let queue_ops = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let queue_contexts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        app.client = std::sync::Arc::new(crate::test_support::TestClient {
            queue_ops: std::sync::Arc::clone(&queue_ops),
            queue_contexts: std::sync::Arc::clone(&queue_contexts),
            ..crate::test_support::TestClient::default()
        });
        let album = album_with_songs("al1", 3);
        let want = album
            .tracks
            .iter()
            .map(|track| ("insert_next", track.song.id.qualified()))
            .collect::<Vec<_>>();
        app.start_container_play(
            &ContainerRef::Album(Box::new(album.clone())),
            PlayMode::InsertNext,
        );
        app.fulfill_pending_container(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: album.id.clone(),
            album: Box::new(album.clone()),
        });
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("queue_ops 锁中毒: {e}"))?;
        assert_eq!(*ops, want, "插播请求保留专辑原序");
        let ctxs = queue_contexts
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("queue_contexts 锁中毒: {e}"))?;
        assert_eq!(
            *ctxs,
            vec![(
                "insert_next",
                QueueContextWire::Album {
                    id: album.id.clone(),
                    name: Some(album.name.clone()),
                },
            )],
            "整张专辑只提交一次，语境归 Album 身份"
        );
        Ok(())
    }

    /// 本地队列为空时仍提交原序插播请求，由 daemon 决定插入位置。
    #[test]
    fn container_play_next_on_empty_queue_keeps_insert_intent() -> color_eyre::Result<()> {
        let (mut app, queue_ops) = app_with_library_probed(/*len*/ 1, /*sel_track*/ 0)?;
        assert!(
            app.state.models.queue.songs.is_empty(),
            "前置:本地队列应为空"
        );
        let album = album_with_songs("al1", 2);
        let want = album
            .tracks
            .iter()
            .map(|track| ("insert_next", track.song.id.qualified()))
            .collect::<Vec<_>>();
        app.start_container_play(
            &ContainerRef::Album(Box::new(album.clone())),
            PlayMode::InsertNext,
        );
        app.fulfill_pending_container(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: album.id.clone(),
            album: Box::new(album),
        });
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("queue_ops 锁中毒: {e}"))?;
        assert_eq!(*ops, want, "本地空队列不改变插播意图或歌曲顺序");
        Ok(())
    }
}
