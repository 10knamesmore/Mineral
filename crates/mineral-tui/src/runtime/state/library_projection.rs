//! 歌单曲目的用户数据装饰、延迟光标恢复与当前浏览列表投影。

use crate::runtime::collection::{CollectionGroup, CollectionId, CollectionRef};
use mineral_model::{Song, SongId, SourceKind};

use crate::runtime::view_model::{CollectionTrackData, CollectionTrackView, PlaylistView};

use super::{AppState, LibraryQueueProjection, View, browse, track_filter};

/// 数据更新前的一种类型的选择；未显示的类型也要保持同一项目。
pub(super) struct CollectionListPosition {
    /// 所属的列表类型。
    group: CollectionGroup,

    /// 更新前选中的项目；空列表不构造占位身份。
    collection: Option<CollectionId>,

    /// 选中行相对视口顶部的位置。
    screen_row: usize,
}

/// 一批数据更新共用的父列表位置；业务事件仍按原顺序应用。
#[derive(Default)]
pub(crate) struct LibraryUpdate {
    /// 首次曲库变化前的选择；没有曲库变化则不更新列表。
    playlists: Option<CollectionListPosition>,
    albums: Option<CollectionListPosition>,
}

impl LibraryUpdate {
    /// 首次修改曲库前记录选择，后续事件复用同一身份与屏上位置。
    pub(crate) fn record(&mut self, state: &AppState) {
        self.record_group(state, CollectionGroup::Playlists);
        self.record_group(state, CollectionGroup::Albums);
    }

    pub(crate) fn record_group(&mut self, state: &AppState, group: CollectionGroup) {
        let position = match group {
            CollectionGroup::Playlists => &mut self.playlists,
            CollectionGroup::Albums => &mut self.albums,
        };
        position.get_or_insert_with(|| {
            let lists = &state.ui.browse.collections;
            let scroll = lists.scroll_for(group);
            CollectionListPosition {
                group,
                collection: lists
                    .items(&state.models.library, group)
                    .get(scroll.sel())
                    .map(CollectionRef::id),
                screen_row: scroll.sel().saturating_sub(scroll.scroll_target()),
            }
        });
    }

    /// 数据全部应用后，更新搜索投影并恢复两种列表的位置。
    pub(crate) fn finish(self, state: &mut AppState) {
        for position in [self.playlists, self.albums].into_iter().flatten() {
            state
                .ui
                .browse
                .collections
                .refresh(&state.models.library, &state.cfg, position.group);
            state.restore_collection_list_position(position);
        }
    }
}

impl AppState {
    #[cfg(test)]
    pub(crate) fn refresh_collection_lists(&mut self) {
        for group in [CollectionGroup::Playlists, CollectionGroup::Albums] {
            self.ui
                .browse
                .collections
                .refresh(&self.models.library, &self.cfg, group);
        }
    }

    /// 两种列表各自按身份恢复，目标被删除时回到该列表开头。
    pub(super) fn restore_collection_list_position(&mut self, position: CollectionListPosition) {
        let resolved = position.collection.and_then(|id| {
            self.ui
                .browse
                .collections
                .items(&self.models.library, position.group)
                .iter()
                .position(|item| item.id() == id)
        });
        if let Some(index) = resolved {
            if index != self.ui.browse.collections.scroll_for(position.group).sel() {
                mineral_log::debug!(target: "tui", group = position.group.label(), selection = index, screen_row = position.screen_row, "retain collection selection after library update");
                self.ui
                    .browse
                    .collections
                    .place_in(position.group, index, position.screen_row);
            }
        } else {
            self.ui.browse.collections.place_in(position.group, 0, 0);
        }
    }

    /// 曲目到达时兑现挂起的位置恢复(进歌单时曲目还没拉到的延迟落位)。
    ///
    /// 仅当用户仍停在该歌单的 Library 视图、且光标未被动过(还在进入时的第 0 行)
    /// 才落位——不抢用户操作；目标曲目尚未加载时保留 pending。
    ///
    /// # Params:
    ///   - `id`: 刚落 cache 的歌单
    pub(super) fn apply_pending_restore(&mut self, id: &CollectionId) {
        if self
            .ui
            .browse
            .nav
            .pending_track_restore
            .as_ref()
            .is_none_or(|p| &p.collection != id)
        {
            return;
        }
        let Some(pending) = self.ui.browse.nav.pending_track_restore.take() else {
            return;
        };
        let still_there = self.ui.browse.view == View::Tracks
            && self.ui.browse.nav.opened_collection.as_ref() == Some(&pending.collection);
        if !still_there || self.ui.browse.tracks.scroll().sel() != 0 {
            return;
        }
        let Some(tracks) = pending.collection.tracks(&self.models.library) else {
            return;
        };
        if !(tracks.complete && tracks.fresh)
            && !tracks
                .iter()
                .any(|entry| entry.data.song.id == pending.pos.song_id)
        {
            self.ui.browse.nav.pending_track_restore = Some(pending);
            return;
        }
        let sel = pending.pos.resolve(tracks);
        // 与 activate 的即时恢复同语义:光标落位 + 按屏上相对行瞬时还原视口。
        self.ui.browse.tracks.place(sel, pending.pos.screen_row);
    }

    /// 给定一条 PlaylistEntry，根据当前 user-data 装饰 relation 指向的 Song。
    pub(super) fn decorate_entry(
        &self,
        entry: impl Into<CollectionTrackData>,
    ) -> CollectionTrackView {
        let entry = entry.into();
        let loved = self.is_liked(&entry.song);
        let plays = self
            .models
            .library
            .local_play_counts
            .get(&entry.song.id)
            .copied();
        CollectionTrackView {
            data: entry,
            loved,
            plays,
        }
    }

    /// Daemon 当前是否提供指定 source 的本地播放统计。
    ///
    /// # Params:
    ///   - `source`: 目标歌曲来源
    ///
    /// # Return:
    ///   统计已启用且 source 未被排除时为 `true`
    pub(crate) fn records_local_plays_for(&self, source: SourceKind) -> bool {
        let availability = &self.models.service_info.play_counts;
        availability.enabled
            && !availability
                .excluded_sources
                .iter()
                .any(|excluded| excluded == source.name())
    }

    /// 清空本地播放次数的查询状态与所有已装饰值。
    ///
    /// Daemon 统计能力变化时调用，确保停采 / 排除来源后旧值立即消失；重新启用后
    /// 下一次驻留会重新查询，不复用停采期间可能过期的缓存。
    pub(crate) fn clear_local_play_counts(&mut self) {
        self.models.library.local_play_counts.clear();
        for tracks in self.models.library.tracks.values_mut().chain(
            self.models
                .library
                .album_details
                .values_mut()
                .map(|detail| &mut detail.tracks),
        ) {
            for entry in &mut tracks.entries {
                entry.plays = None;
            }
        }
    }

    /// 一首歌是否已收藏（查 `library.liked_ids` 该源的桶）。
    pub(crate) fn is_liked(&self, song: &Song) -> bool {
        self.models
            .library
            .liked_ids
            .get(&song.source())
            .is_some_and(|s| s.contains(&song.id))
    }

    /// 回执和整源推送可能先后到达，同一结论只更新一次装饰。
    pub(crate) fn apply_loved(&mut self, id: SongId, loved: bool) {
        let source = id.namespace();
        let set = self.models.library.liked_ids.entry(source).or_default();
        let changed = if loved {
            set.insert(id)
        } else {
            set.remove(&id)
        };
        if changed {
            self.redecorate_for_source(source);
        }
    }

    /// 某个 channel 的 user-data 到位 / 变化时,把 `library.tracks` 里属于该 source
    /// 的 CollectionTrackView 全部按当前 `decorate_entry` 重建一遍。
    /// 跨 source 的歌单不动(decoration data 是 per-source 的)。
    pub(super) fn redecorate_for_source(&mut self, source: SourceKind) {
        let liked = self.models.library.liked_ids.get(&source);
        let counts = &self.models.library.local_play_counts;
        for tracks in self.models.library.tracks.values_mut().chain(
            self.models
                .library
                .album_details
                .values_mut()
                .map(|detail| &mut detail.tracks),
        ) {
            for entry in &mut tracks.entries {
                if entry.data.song.source() == source {
                    entry.loved = liked.is_some_and(|ids| ids.contains(&entry.data.song.id));
                    entry.plays = counts.get(&entry.data.song.id).copied();
                }
            }
        }
    }

    /// 构造 Browse 视图逻辑所需的只读模型借用(library + cfg);供下方 forwarder 调 BrowsePage。
    fn browse_model(&self) -> browse::BrowseModel<'_> {
        browse::BrowseModel {
            library: &self.models.library,
            cfg: &self.cfg,
        }
    }

    /// 当前浏览项目，组头不对应实体。
    pub(crate) fn selected_collection(&self) -> Option<CollectionRef<'_>> {
        self.ui.browse.selected_collection(self.browse_model())
    }

    /// 父列表中的项目，供预览和菜单使用。
    pub(crate) fn selected_collection_in_list(&self) -> Option<CollectionRef<'_>> {
        self.ui
            .browse
            .selected_collection_in_list(self.browse_model())
    }

    /// 进入时保留的歌单或专辑。
    pub(crate) fn opened_collection(&self) -> Option<CollectionRef<'_>> {
        self.ui.browse.opened_collection(self.browse_model())
    }

    /// 当前选中歌单：外层按过滤列表光标，歌单内按打开时保存的身份。
    pub fn selected_playlist(&self) -> Option<&PlaylistView> {
        self.ui.browse.selected_playlist(self.browse_model())
    }

    /// 外层过滤列表选中的歌单；离屏绘制也始终读取这一层的光标。
    pub fn selected_playlist_in_list(&self) -> Option<&PlaylistView> {
        self.ui
            .browse
            .selected_playlist_in_list(self.browse_model())
    }

    /// 当前可见(被 search 过滤)的歌单列表。
    ///
    /// 空 query → 原序;非空 query → fzf 风格模糊匹配(拼音/首字母也算命中),
    /// 按 score 降序排,**stable** 保证同分按原序。
    #[cfg(test)]
    pub fn filtered_playlists(&self) -> Vec<&PlaylistView> {
        self.ui.browse.filtered_playlists(self.browse_model())
    }

    /// 当前可见(被 search 过滤)的曲目列表。
    ///
    /// 命中规则:歌名 / 别名 / 任一艺人 / 专辑名取最高分作为该曲分数。
    pub(crate) fn filtered_tracks(&self) -> track_filter::FilteredTracks<'_> {
        self.ui.browse.filtered_tracks(self.browse_model())
    }

    /// 按当前配置建立 Library 起播队列，并保留选中 occurrence。
    pub(crate) fn library_queue_projection(&self) -> Option<LibraryQueueProjection> {
        self.ui.browse.library_queue_projection(self.browse_model())
    }
}

#[cfg(test)]
mod tests {
    use mineral_model::SourceKind;

    use crate::test_support::playlist_view;

    use super::AppState;

    /// 合并快照整表替换:重复到达不追加不挪尾,顺序由 server 权威;
    /// 选中超界夹回 0。
    #[test]
    fn library_snapshot_replaces_whole_table() -> color_eyre::Result<()> {
        use mineral_model::{Playlist, PlaylistId};
        use mineral_task::TaskEvent;
        let pl = |id: &str, name: &str| {
            Playlist::builder()
                .id(PlaylistId::new(SourceKind::NETEASE, id))
                .name(name.to_owned())
                .build()
        };
        let mut s = AppState::test_default()?;
        s.apply(&TaskEvent::LibrarySnapshot {
            playlists: vec![pl("p1", "甲"), pl("p2", "乙")],
        });
        let names = |s: &AppState| {
            s.models
                .library
                .playlists
                .iter()
                .map(|p| p.data.name.clone())
                .collect::<Vec<String>>()
        };
        assert_eq!(names(&s), vec!["甲", "乙"]);
        s.ui.browse.collections.select(1);
        // 新快照(重排 + 藏掉一个)整表替换:无重复、无挪尾,超界选中夹回 0。
        s.apply(&TaskEvent::LibrarySnapshot {
            playlists: vec![pl("p2", "乙")],
        });
        assert_eq!(names(&s), vec!["乙"], "整表替换,不残留旧条目");
        assert_eq!(
            s.ui.browse.collections.scroll().sel(),
            0,
            "按身份保留仍存在的歌单"
        );
        Ok(())
    }

    /// 首字母 query `cry` 只命中「春日影」,其它歌单淘汰。
    #[test]
    fn filtered_playlists_initials_pinyin() -> color_eyre::Result<()> {
        let mut s = AppState::test_default()?;
        s.models.library.playlists = vec![
            playlist_view("a", "MyGO!!!!!", SourceKind::NETEASE, 1),
            playlist_view("b", "Ave Mujica", SourceKind::NETEASE, 1),
            playlist_view("c", "春日影", SourceKind::NETEASE, 1),
        ];
        s.ui.browse.collections.test_search_mut().set_query("cry");
        s.refresh_collection_lists();
        let names: Vec<&str> = s
            .filtered_playlists()
            .iter()
            .map(|p| p.data.name.as_str())
            .collect();
        assert_eq!(names, vec!["春日影"]);
        Ok(())
    }

    /// 全拼 query `chunying` 命中「春日影」(子序列覆盖 chun + ying)。
    #[test]
    fn filtered_playlists_full_pinyin() -> color_eyre::Result<()> {
        let mut s = AppState::test_default()?;
        s.models.library.playlists = vec![
            playlist_view("a", "春日影", SourceKind::NETEASE, 1),
            playlist_view("b", "MyGO!!!!!", SourceKind::NETEASE, 1),
        ];
        s.ui.browse
            .collections
            .test_search_mut()
            .set_query("chunying");
        s.refresh_collection_lists();
        let names: Vec<&str> = s
            .filtered_playlists()
            .iter()
            .map(|p| p.data.name.as_str())
            .collect();
        assert_eq!(names, vec!["春日影"]);
        Ok(())
    }

    /// ASCII fuzzy:`my` 命中含 m+y 子序列的项,连续命中(MyGO)排在散开(Ave Mujica)前。
    #[test]
    fn filtered_playlists_consecutive_ranks_first() -> color_eyre::Result<()> {
        let mut s = AppState::test_default()?;
        s.models.library.playlists = vec![
            playlist_view("a", "Ave Mujica", SourceKind::NETEASE, 1),
            playlist_view("b", "MyGO!!!!!", SourceKind::NETEASE, 1),
        ];
        s.ui.browse.collections.test_search_mut().set_query("my");
        s.refresh_collection_lists();
        let names: Vec<&str> = s
            .filtered_playlists()
            .iter()
            .map(|p| p.data.name.as_str())
            .collect();
        assert_eq!(names.first().copied(), Some("MyGO!!!!!"));
        Ok(())
    }

    /// 空 query 时 `match_for` 直接返回 `None`,fast path。
    #[test]
    fn match_for_empty_query_returns_none() -> color_eyre::Result<()> {
        let s = AppState::test_default()?;
        assert!(
            s.ui.browse
                .collections
                .search()
                .match_for("春日影")
                .is_none()
        );
        Ok(())
    }

    /// 挂着 pending 时曲目到达:用户仍停在该歌单且光标未动 → 按双锚补落位,
    /// pending 消费掉。
    #[test]
    fn pending_restore_lands_when_tracks_arrive() -> color_eyre::Result<()> {
        use mineral_model::PlaylistId;
        use mineral_task::TaskEvent;

        use crate::runtime::state::View;
        use crate::runtime::track_pos::{PendingRestore, TrackPos};
        use crate::test_support::{endserenading, state_with_playlists};

        let mut s = state_with_playlists()?;
        s.ui.browse.view.switch_to(View::Tracks);
        s.ui.browse.collections.select(0); // p1
        s.ui.browse.tracks.select(0);
        let pid = PlaylistId::new(mineral_model::SourceKind::NETEASE, "p1");
        s.ui.browse.nav.opened_collection = Some(pid.clone().into());
        let tracks = endserenading(5);
        let anchor = tracks
            .get(2)
            .map(|t| t.id.clone())
            .ok_or_else(|| color_eyre::eyre::eyre!("fixture 不足 3 首"))?;
        s.ui.browse.nav.pending_track_restore = Some(PendingRestore {
            collection: pid.clone().into(),
            pos: TrackPos {
                song_id: anchor,
                index: 2,
                screen_row: 0,
            },
        });

        let playlist = Box::new(
            mineral_model::Playlist::builder()
                .id(pid.clone())
                .name(String::new())
                .entries(mineral_model::PlaylistEntry::enumerate(tracks))
                .build(),
        );
        s.apply(&TaskEvent::PlaylistDetailFetched {
            fresh: true,
            id: pid,
            detail: Box::new(mineral_channel_core::PlaylistDetail::complete(*playlist)),
        });
        assert_eq!(
            s.ui.browse.tracks.scroll().sel(),
            2,
            "曲目到达后应补落位到记忆行"
        );
        assert!(
            s.ui.browse.nav.pending_track_restore.is_none(),
            "pending 应被消费"
        );
        Ok(())
    }

    /// 用户在曲目到达前已自己动过光标:不抢操作,pending 静默作废。
    #[test]
    fn pending_restore_yields_to_user_movement() -> color_eyre::Result<()> {
        use mineral_model::PlaylistId;
        use mineral_task::TaskEvent;

        use crate::runtime::state::View;
        use crate::runtime::track_pos::{PendingRestore, TrackPos};
        use crate::test_support::{endserenading, state_with_playlists};

        let mut s = state_with_playlists()?;
        s.ui.browse.view.switch_to(View::Tracks);
        s.ui.browse.collections.select(0);
        s.ui.browse.tracks.select(1); // 已离开进入时的第 0 行
        let pid = PlaylistId::new(mineral_model::SourceKind::NETEASE, "p1");
        s.ui.browse.nav.opened_collection = Some(pid.clone().into());
        let tracks = endserenading(5);
        let anchor = tracks
            .get(3)
            .map(|t| t.id.clone())
            .ok_or_else(|| color_eyre::eyre::eyre!("fixture 不足 4 首"))?;
        s.ui.browse.nav.pending_track_restore = Some(PendingRestore {
            collection: pid.clone().into(),
            pos: TrackPos {
                song_id: anchor,
                index: 3,
                screen_row: 0,
            },
        });

        let playlist = Box::new(
            mineral_model::Playlist::builder()
                .id(pid.clone())
                .name(String::new())
                .entries(mineral_model::PlaylistEntry::enumerate(tracks))
                .build(),
        );
        s.apply(&TaskEvent::PlaylistDetailFetched {
            fresh: true,
            id: pid,
            detail: Box::new(mineral_channel_core::PlaylistDetail::complete(*playlist)),
        });
        assert_eq!(
            s.ui.browse.tracks.scroll().sel(),
            1,
            "用户已动光标,不得抢落位"
        );
        assert!(
            s.ui.browse.nav.pending_track_restore.is_none(),
            "pending 仍应被消费"
        );
        Ok(())
    }

    /// 别的歌单先到:pending 不消费、不落位,继续等目标歌单。
    #[test]
    fn pending_restore_ignores_other_playlists() -> color_eyre::Result<()> {
        use mineral_model::PlaylistId;
        use mineral_task::TaskEvent;

        use crate::runtime::state::View;
        use crate::runtime::track_pos::{PendingRestore, TrackPos};
        use crate::test_support::{endserenading, state_with_playlists};

        let mut s = state_with_playlists()?;
        s.ui.browse.view.switch_to(View::Tracks);
        s.ui.browse.collections.select(0);
        s.ui.browse.tracks.select(0);
        let target = PlaylistId::new(mineral_model::SourceKind::NETEASE, "p1");
        let other = PlaylistId::new(mineral_model::SourceKind::NETEASE, "p2");
        s.ui.browse.nav.opened_collection = Some(target.clone().into());
        let tracks = endserenading(5);
        let anchor = tracks
            .first()
            .map(|t| t.id.clone())
            .ok_or_else(|| color_eyre::eyre::eyre!("fixture 为空"))?;
        s.ui.browse.nav.pending_track_restore = Some(PendingRestore {
            collection: target.clone().into(),
            pos: TrackPos {
                song_id: anchor,
                index: 0,
                screen_row: 0,
            },
        });

        let playlist = Box::new(
            mineral_model::Playlist::builder()
                .id(other.clone())
                .name(String::new())
                .entries(mineral_model::PlaylistEntry::enumerate(tracks))
                .build(),
        );
        s.apply(&TaskEvent::PlaylistDetailFetched {
            fresh: true,
            id: other,
            detail: Box::new(mineral_channel_core::PlaylistDetail::complete(*playlist)),
        });
        assert_eq!(s.ui.browse.tracks.scroll().sel(), 0);
        assert!(
            s.ui.browse
                .nav
                .pending_track_restore
                .as_ref()
                .is_some_and(|p| p.collection == target.clone().into()),
            "非目标歌单到达不应消费 pending"
        );
        Ok(())
    }
}
