//! 搜索结果与详情面板的焦点导航、光标移动、下钻、分页和播放选择。

use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent};
use mineral_model::Song;
use mineral_protocol::{QueueContextWire, SearchPayload};
use ratatui::layout::{Margin, Rect};

use super::{EntityRef, SearchCtx, SearchEffect, SearchFocus, SearchPage};
use crate::app::menus::row_anchor;
use crate::app::page::Page;
use crate::components::layout::search::detail::detail_list_area;
use crate::components::layout::shared::compute::Areas;
use crate::runtime::action::{Action, ScrollStep, SelectionMove};
use crate::runtime::keymap::chord_from_event;
use crate::runtime::scroll::viewport::step_delta;
use crate::runtime::state::LibraryData;

impl Page for SearchPage {
    type Effect = SearchEffect;
    type Ctx<'a> = SearchCtx<'a>;

    /// Search 布局态按键入口:按当前输入焦点分派(prompt 文本输入 / 面板导航),返回副作用意图。
    fn on_key(&mut self, key: &KeyEvent, ctx: SearchCtx<'_>) -> SearchEffect {
        match self.focus {
            SearchFocus::Prompt => self.handle_search_prompt_key(key, ctx),
            SearchFocus::Results | SearchFocus::Detail => self.handle_search_panel_key(key, ctx),
        }
    }
}

impl SearchPage {
    /// 面板(results / detail)导航:搜索界面非文本输入,截获面板导航与当前行下载,其余键
    /// 回落全局 dispatch（[`SearchEffect::Dispatch`]）——transport(播放/音量/seek/模式)、
    /// 退出确认等照常生效。
    ///
    /// `activate` 前进、`back` 后退；移动键操作当前面板的列表，滚动键按配置步长移动
    /// 结果光标或详情简介。`EnterSearch` 回到 Query 输入段并保留搜索词。
    fn handle_search_panel_key(&mut self, key: &KeyEvent, ctx: SearchCtx<'_>) -> SearchEffect {
        // Tab 回 prompt 是 search 布局态的模态逃逸:全局 Tab 绑 OpenQueue,扁平 keymap 无法让
        // 同一键在 search 内另作他用,故此处保留裸拦截;其余面板动词都走 keymap → Action。
        if key.code == KeyCode::Tab {
            self.set_focus(SearchFocus::Prompt);
            return SearchEffect::None;
        }
        match chord_from_event(key).and_then(|chord| ctx.keymap.lookup(chord)) {
            Some(Action::MoveSelection(mv)) => self.move_search_panel(mv, ctx),
            Some(Action::ActivateSelection) => {
                self.activate_search_panel(ctx.sweep_ticks, ctx.library)
            }
            Some(Action::DrillIntoSelection) => {
                self.drill_search_panel(ctx.sweep_ticks);
                SearchEffect::None
            }
            Some(Action::CycleDetailSection) => {
                self.cycle_detail_section(ctx.sweep_ticks);
                SearchEffect::None
            }
            Some(Action::DownloadSelection) => self.download_selected_song(ctx.library),
            Some(Action::Scroll(step)) => self.scroll_search_panel(step, ctx),
            Some(Action::EnterSearch) => {
                mineral_log::debug!(
                    target: "tui",
                    focus = ?self.focus,
                    "搜索面板返回查询输入"
                );
                self.set_focus(SearchFocus::Prompt);
                SearchEffect::None
            }
            Some(Action::BackOrClearSearch) => {
                self.back_search_panel(ctx.sweep_ticks);
                SearchEffect::None
            }
            Some(other) => SearchEffect::Dispatch(other),
            None => SearchEffect::None,
        }
    }

    /// 把 Search 当前光标行转换成单曲下载意图；容器行没有对应下载语义时为空操作。
    fn download_selected_song(&self, library: &LibraryData) -> SearchEffect {
        match self.selected_entity(library) {
            Some(EntityRef::Song(song)) => SearchEffect::Download(song),
            Some(EntityRef::Album(_) | EntityRef::Artist(_) | EntityRef::Playlist(_)) | None => {
                SearchEffect::None
            }
        }
    }

    /// 返回 Search 当前面板光标指向的实体；prompt 焦点、数据未到或光标越界时为 `None`。
    pub(crate) fn selected_entity(&self, library: &LibraryData) -> Option<EntityRef> {
        match self.focus {
            SearchFocus::Results => self
                .active_results()
                .and_then(|results| EntityRef::from_payload(&results.results, results.sel())),
            SearchFocus::Detail => self
                .active_results()
                .and_then(|results| results.detail.current())
                .and_then(|frame| frame.row_entity(library)),
            SearchFocus::Prompt => None,
        }
    }

    /// 行级菜单和面板导航读取同一列表与选中位置。
    pub(in crate::app) fn menu_anchor(&self, areas: &Areas, library: &LibraryData) -> Option<Rect> {
        let results = self.active_results()?;
        let border = Margin::new(1, 1);
        match self.focus {
            SearchFocus::Results => Some(row_anchor(
                areas.left.inner(border),
                results.list(),
                results.len(),
            )),
            SearchFocus::Detail => {
                let frame = results.detail.current()?;
                let area = detail_list_area(areas.right?.inner(border), frame.has_section_tabs());
                Some(row_anchor(area, frame.list(), frame.list_len(library)))
            }
            SearchFocus::Prompt => None,
        }
    }

    /// 结果和艺人专辑共用近底触发条件。即使光标已在末行，再次导航也可重试失败的批次。
    fn move_search_panel(&mut self, mv: SelectionMove, ctx: SearchCtx<'_>) -> SearchEffect {
        self.last_sel_change = Instant::now();
        let focus = self.focus;
        let Some(session) = self.current_mut() else {
            return SearchEffect::None;
        };
        let has_query = !session.query().is_empty();
        let Some(results) = session.kind_results_mut() else {
            return SearchEffect::None;
        };
        let near_bottom = |len: usize, sel: usize| {
            len.saturating_sub(1).saturating_sub(sel)
                <= usize::from(*ctx.behavior.search_prefetch_rows())
        };
        match focus {
            SearchFocus::Results => {
                results.move_by(mv);
                results.locate_cached_song(ctx.library);
                if has_query
                    && near_bottom(results.len(), results.sel())
                    && let Some(batch) = results.next_batch()
                {
                    return SearchEffect::Read(batch);
                }
            }
            SearchFocus::Detail => {
                if let Some(frame) = results.detail.current_mut() {
                    let len = frame.list_len(ctx.library);
                    frame.list_mut().move_by(mv, len);
                    if near_bottom(len, frame.list().sel())
                        && let Some((id, batch)) = frame.request_artist_albums_page()
                    {
                        return SearchEffect::FetchArtistAlbums { id, batch };
                    }
                }
            }
            SearchFocus::Prompt => {}
        }
        SearchEffect::None
    }

    /// 按配置步长移动结果光标或滚动详情简介。结果沿用列表移动的边界钳制、详情复位和
    /// 分页预取，视口由渲染端按 scrolloff 跟随；详情简介上界由渲染端按折行高度钳制。
    fn scroll_search_panel(&mut self, step: ScrollStep, ctx: SearchCtx<'_>) -> SearchEffect {
        let delta = step_delta(step, ctx.behavior);
        mineral_log::debug!(
            target: "tui",
            focus = ?self.focus,
            delta,
            "滚动搜索面板"
        );
        match self.focus {
            SearchFocus::Results => {
                let rows = usize::try_from(delta.unsigned_abs()).unwrap_or(usize::MAX);
                let movement = if delta >= 0 {
                    SelectionMove::Down(rows)
                } else {
                    SelectionMove::Up(rows)
                };
                self.move_search_panel(movement, ctx)
            }
            SearchFocus::Detail => {
                if let Some(frame) = self
                    .active_results_mut()
                    .and_then(|kr| kr.detail.current_mut())
                {
                    frame.nudge_description(delta);
                }
                SearchEffect::None
            }
            SearchFocus::Prompt => SearchEffect::None,
        }
    }

    /// 歌曲起播当前列表，其余实体沿用下钻动作。
    fn activate_search_panel(&mut self, sweep_ticks: u16, library: &LibraryData) -> SearchEffect {
        match self.play_target(library) {
            Some((queue, target, context)) => SearchEffect::PlayQueue {
                queue,
                target,
                context,
            },
            None => {
                self.drill_search_panel(sweep_ticks);
                SearchEffect::None
            }
        }
    }

    /// 直接起播和菜单共用队列顺序、选中位置与来源语境。
    pub(in crate::app) fn play_target(
        &self,
        library: &LibraryData,
    ) -> Option<(Vec<Song>, usize, QueueContextWire)> {
        let session = self.current()?;
        let results = session.kind_results()?;
        let search = || QueueContextWire::Search {
            query: session.query().to_owned(),
        };
        match self.focus {
            SearchFocus::Results => {
                let SearchPayload::Songs(songs) = &results.results else {
                    return None;
                };
                songs.get(results.sel())?;
                Some((songs.clone(), results.sel(), search()))
            }
            SearchFocus::Detail => {
                let frame = results.detail.current()?;
                let songs = frame.song_list(library);
                let target = frame.list().sel();
                songs.get(target)?;
                Some((
                    songs,
                    target,
                    frame.play_context(library).unwrap_or_else(search),
                ))
            }
            SearchFocus::Prompt => None,
        }
    }

    /// 面板下探(`drill_into`):results → 进 detail(song 进其专辑、容器进详情);
    /// detail → 下钻选中专辑(artist 专辑区;曲目是叶子,无可下钻)。纯状态,无副作用。
    fn drill_search_panel(&mut self, sweep_ticks: u16) {
        match self.focus {
            SearchFocus::Results => self.set_focus(SearchFocus::Detail),
            SearchFocus::Detail => {
                if let Some(results) = self.active_results_mut()
                    && let Some(frame) = results.detail.current()
                    && let Some(album) = frame
                        .current_album_list()
                        .and_then(|albums| albums.items().get(frame.list().sel()))
                {
                    results
                        .detail
                        .push(EntityRef::Album(Box::new(album.clone())), sweep_ticks);
                    self.last_sel_change = Instant::now();
                }
            }
            SearchFocus::Prompt => {}
        }
    }

    /// 后退链:detail 先 pop 下钻帧;已在 root 则 detail → results、results → prompt。
    fn back_search_panel(&mut self, sweep_ticks: u16) {
        match self.focus {
            SearchFocus::Detail => {
                let popped = self
                    .active_results_mut()
                    .is_some_and(|kr| kr.detail.pop(sweep_ticks));
                if popped {
                    self.last_sel_change = Instant::now();
                } else {
                    self.set_focus(SearchFocus::Results);
                }
            }
            SearchFocus::Results => self.set_focus(SearchFocus::Prompt),
            SearchFocus::Prompt => {}
        }
    }

    /// 切 artist 双区(仅 artist 帧),光标归零并 arm 横向滑动。CycleDetailSection 经全局 keymap 派发、
    /// 任何焦点都可能到这里,仅 detail 焦点才动分区。
    fn cycle_detail_section(&mut self, sweep_ticks: u16) {
        if self.focus != SearchFocus::Detail {
            return;
        }
        self.last_sel_change = Instant::now();
        let Some(kr) = self.active_results_mut() else {
            return;
        };
        let Some(frame) = kr.detail.current_mut() else {
            return;
        };
        if matches!(frame.entity, EntityRef::Artist(_)) {
            frame.cycle_section(sweep_ticks);
        }
    }
}

#[cfg(test)]
mod tests {
    use mineral_model::{AlbumId, SearchKind, SourceKind};
    use mineral_protocol::{LibraryEvent, SearchPayload};

    use super::SearchEffect;
    use crate::runtime::state::SearchFocus;

    /// 专辑详情里 activate 选中曲必须返回 `Play`(队列=专辑曲目、
    /// target=选中曲)；若落进 catch-all 返回 `None`,播放键会静默无效。
    #[test]
    fn album_detail_activate_plays_selected_track() -> color_eyre::Result<()> {
        let (mut app, _submitted) =
            crate::test_support::app_with_channel_search_probed(vec![SearchKind::Album])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Album,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Albums(vec![
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .build(),
            ]),
            complete: false,
        });
        let songs = crate::test_support::endserenading(4);
        let want = songs.get(2).map(|s| s.id.clone());
        app.state.apply(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: AlbumId::new(SourceKind::NETEASE, "al1"),
            album: Box::new(
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .tracks(mineral_model::AlbumTrack::enumerate(songs))
                    .build(),
            ),
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Detail);
        // 光标移到第 3 首。
        if let Some(f) = app
            .state
            .ui
            .channel_search
            .active_results_mut()
            .and_then(|kr| kr.detail.current_mut())
        {
            f.list_mut().set_sel(2);
        }
        match app
            .state
            .ui
            .channel_search
            .activate_search_panel(1, &app.state.models.library)
        {
            SearchEffect::PlayQueue { queue, target, .. } => {
                assert_eq!(queue.len(), 4, "队列=专辑全部曲目");
                assert_eq!(target, 2, "exact target=选中第 3 个 occurrence");
                assert_eq!(queue.get(target).map(|song| &song.id), want.as_ref());
            }
            _ => {
                color_eyre::eyre::bail!("回归:专辑详情 activate 落进 catch-all、静默无反应");
            }
        }
        Ok(())
    }

    /// 造一个「专辑详情已在 detail 栈顶」的 probed App:结果列 1 张专辑、详情 4 首曲目。
    /// 高亮焦点系列测试共用。
    fn app_with_album_detail() -> color_eyre::Result<crate::App> {
        use mineral_model::{Album, AlbumId};

        let (mut app, _submitted) =
            crate::test_support::app_with_channel_search_probed(vec![SearchKind::Album])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Album,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Albums(vec![
                Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .build(),
            ]),
            complete: false,
        });
        app.state.apply(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: AlbumId::new(SourceKind::NETEASE, "al1"),
            album: Box::new(
                Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .tracks(mineral_model::AlbumTrack::enumerate(
                        crate::test_support::endserenading(4),
                    ))
                    .build(),
            ),
        });
        Ok(app)
    }

    /// 复现用户路径:artist 详情 → Albums 区 → 下钻进某专辑 → 在专辑帧 activate 选中曲应播放。
    #[test]
    fn artist_drilled_album_activate_plays() -> color_eyre::Result<()> {
        use mineral_model::{Album, ArtistId};

        use crate::runtime::state::ArtistSection;

        let (mut app, queue_ops) =
            crate::test_support::app_with_channel_search_qprobed(vec![SearchKind::Artist])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        let artist = mineral_model::Artist::builder()
            .id(ArtistId::new(SourceKind::NETEASE, "ar"))
            .name("ar".to_owned())
            .build();
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Artist,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Artists(vec![artist.clone()]),
            complete: false,
        });
        let aid = ArtistId::new(SourceKind::NETEASE, "ar");
        app.state.apply(&LibraryEvent::ArtistDetailFetched {
            id: aid.clone(),
            artist: Box::new(artist),
        });
        app.state.apply(&LibraryEvent::ArtistAlbumsFetched {
            id: aid,
            batch: 0,
            complete: true,
            albums: vec![
                Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .build(),
            ],
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Detail);
        // 切到 Albums 区,下钻进 al1。
        if let Some(f) = app
            .state
            .ui
            .channel_search
            .active_results_mut()
            .and_then(|kr| kr.detail.current_mut())
        {
            f.section = ArtistSection::Albums;
        }
        let eff = app
            .state
            .ui
            .channel_search
            .activate_search_panel(/*sweep_ticks*/ 1, &app.state.models.library);
        app.apply_search_effect(eff);
        assert_eq!(
            app.state
                .ui
                .channel_search
                .active_results()
                .map(|kr| kr.detail.depth()),
            Some(1),
            "应下钻进专辑帧"
        );
        // 专辑详情到货(带曲目)。
        let songs = crate::test_support::endserenading(3);
        let want = songs.get(1).map(|s| s.id.clone());
        app.state.apply(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: AlbumId::new(SourceKind::NETEASE, "al1"),
            album: Box::new(
                Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .tracks(mineral_model::AlbumTrack::enumerate(songs))
                    .build(),
            ),
        });
        if let Some(f) = app
            .state
            .ui
            .channel_search
            .active_results_mut()
            .and_then(|kr| kr.detail.current_mut())
        {
            f.list_mut().set_sel(1);
        }
        // 走完整 handler:必须真发出 atomic PlayQueue。
        let eff = app
            .state
            .ui
            .channel_search
            .activate_search_panel(/*sweep_ticks*/ 1, &app.state.models.library);
        app.apply_search_effect(eff);
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("queue_ops 锁中毒: {e}"))?;
        let want_q = want
            .as_ref()
            .map(mineral_model::SongId::qualified)
            .unwrap_or_default();
        assert_eq!(
            *ops,
            vec![("play_queue", format!("3:1:{want_q}"))],
            "detail 应原子提交 queue + exact target"
        );
        Ok(())
    }

    /// detail 面板从专辑曲目起播时必须携带 Album 语境，不能沿用外层搜索词。
    #[test]
    fn detail_album_play_carries_album_context() -> color_eyre::Result<()> {
        let (mut app, _q) =
            crate::test_support::app_with_channel_search_qprobed(vec![SearchKind::Album])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Album,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Albums(vec![
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .build(),
            ]),
            complete: false,
        });
        app.state.apply(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: AlbumId::new(SourceKind::NETEASE, "al1"),
            album: Box::new(
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .tracks(mineral_model::AlbumTrack::enumerate(
                        crate::test_support::endserenading(3),
                    ))
                    .build(),
            ),
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Detail);
        let super::SearchEffect::PlayQueue { context, .. } = app
            .state
            .ui
            .channel_search
            .activate_search_panel(/*sweep_ticks*/ 1, &app.state.models.library)
        else {
            color_eyre::eyre::bail!("专辑详情 activate 应产出 PlayQueue");
        };
        assert_eq!(
            context,
            mineral_protocol::QueueContextWire::Album {
                id: AlbumId::new(SourceKind::NETEASE, "al1"),
                name: Some("al1".to_owned()),
            },
            "detail 专辑起播记 Album 语境(带页面标题快照)"
        );
        Ok(())
    }

    /// 搜 song 时结果列 activate 直接播放选中那首(队列=整列结果),不进 detail——
    /// result 本身就是可播放的 song,叶子的主事就是播。
    #[test]
    fn song_result_activate_plays_selected() -> color_eyre::Result<()> {
        use mineral_model::SongId;

        let (mut app, queue_ops) =
            crate::test_support::app_with_channel_search_qprobed(vec![SearchKind::Song])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        let songs = crate::test_support::endserenading(4);
        let want = songs.get(2).map(|s| s.id.clone());
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Song,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Songs(songs),
            complete: false,
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Results);
        if let Some(kr) = app.state.ui.channel_search.active_results_mut() {
            kr.set_sel(2);
        }
        let eff = app
            .state
            .ui
            .channel_search
            .activate_search_panel(/*sweep_ticks*/ 1, &app.state.models.library);
        app.apply_search_effect(eff);
        let want_q = want.as_ref().map(SongId::qualified).unwrap_or_default();
        let ops = queue_ops
            .lock()
            .map_err(|e| color_eyre::eyre::eyre!("queue_ops 锁中毒: {e}"))?;
        assert_eq!(
            *ops,
            vec![("play_queue", format!("4:2:{want_q}"))],
            "song 结果应原子提交 queue + exact target 2"
        );
        assert_eq!(
            app.state.ui.channel_search.focus,
            SearchFocus::Results,
            "song 直接播,焦点不进 detail"
        );
        Ok(())
    }

    /// 搜 album(容器)时结果列 activate 进 detail 浏览,不直接播放。
    #[test]
    fn container_result_activate_opens_detail() -> color_eyre::Result<()> {
        let (mut app, queue_ops) =
            crate::test_support::app_with_channel_search_qprobed(vec![SearchKind::Album])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Album,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Albums(vec![
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .build(),
            ]),
            complete: false,
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Results);
        let eff = app
            .state
            .ui
            .channel_search
            .activate_search_panel(/*sweep_ticks*/ 1, &app.state.models.library);
        app.apply_search_effect(eff);
        assert_eq!(
            app.state.ui.channel_search.focus,
            SearchFocus::Detail,
            "容器结果 activate → 进 detail 浏览"
        );
        assert!(
            queue_ops
                .lock()
                .map_err(|e| color_eyre::eyre::eyre!("queue_ops 锁中毒: {e}"))?
                .is_empty(),
            "容器结果不直接播放,无队列操作"
        );
        Ok(())
    }

    /// detail 焦点下 C-f/C-b 走完整键路由滚动头部简介(平移 desc_scroll);与列表光标 j/k
    /// 分治、键不重叠。回归锁:Scroll 在 detail 焦点必须被 search 拦截作用于简介,而非穿透
    /// 全局 dispatch 去滚别处。
    #[test]
    fn detail_focus_ctrl_f_scrolls_description() -> color_eyre::Result<()> {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let (mut app, _q) =
            crate::test_support::app_with_channel_search_qprobed(vec![SearchKind::Album])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Album,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Albums(vec![
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .build(),
            ]),
            complete: false,
        });
        app.state.apply(&LibraryEvent::AlbumDetailFetched {
            fresh: true,
            id: AlbumId::new(SourceKind::NETEASE, "al1"),
            album: Box::new(
                mineral_model::Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .description("line1\nline2\nline3".to_owned())
                    .tracks(mineral_model::AlbumTrack::enumerate(
                        crate::test_support::endserenading(3),
                    ))
                    .build(),
            ),
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Detail);
        let page = u16::try_from(*app.state.cfg.behavior().page_scroll_rows())?;
        // C-f 翻页下滚简介(平移 page_scroll_rows)。
        app.handle_channel_search_key(&KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert_eq!(
            app.state
                .ui
                .channel_search
                .active_results()
                .and_then(|kr| kr.detail.current())
                .map(crate::runtime::state::DetailFrame::description_scroll),
            Some(page),
            "C-f 平移简介 offset = page_scroll_rows"
        );
        // C-b 回滚,下界钳 0。
        app.handle_channel_search_key(&KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(
            app.state
                .ui
                .channel_search
                .active_results()
                .and_then(|kr| kr.detail.current())
                .map(crate::runtime::state::DetailFrame::description_scroll),
            Some(0),
            "C-b 回滚到顶(下界钳 0)"
        );
        Ok(())
    }

    /// drill_into 在结果列对任意实体都进 detail(song 进其专辑、容器进详情)。
    #[test]
    fn drill_from_results_enters_detail() -> color_eyre::Result<()> {
        let (mut app, _submitted) =
            crate::test_support::app_with_channel_search_probed(vec![SearchKind::Song])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Song,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Songs(crate::test_support::endserenading(3)),
            complete: false,
        });
        app.state.ui.channel_search.set_focus(SearchFocus::Results);
        app.state
            .ui
            .channel_search
            .drill_search_panel(/*sweep_ticks*/ 1);
        assert_eq!(
            app.state.ui.channel_search.focus,
            SearchFocus::Detail,
            "drill 在结果列 → 进 detail(song 进其专辑)"
        );
        Ok(())
    }

    /// 把面板选中时间戳拨回过去(越过防抖窗,checked_sub 防单调时钟下溢)。
    fn rewound() -> std::time::Instant {
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(3600))
            .unwrap_or_else(std::time::Instant::now)
    }

    /// search 面板导航必须刷新面板选中时间戳——封面滚动防抖与 detail 驻留预取窗都以它计时;
    /// 不刷新则 search 布局下两者恒失效(滚动即闪占位 / 每格光标立即打 API)。
    #[test]
    fn panel_nav_bumps_last_sel_change() -> color_eyre::Result<()> {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = app_with_album_detail()?;
        app.state.ui.channel_search.set_focus(SearchFocus::Results);
        app.state.ui.channel_search.last_sel_change = rewound();
        let before = app.state.ui.channel_search.last_sel_change;
        app.handle_channel_search_key(&KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty()));
        assert!(
            app.state.ui.channel_search.last_sel_change > before,
            "结果列光标移动应刷新时间戳"
        );

        app.state.ui.channel_search.set_focus(SearchFocus::Detail);
        app.state.ui.channel_search.last_sel_change = rewound();
        let before = app.state.ui.channel_search.last_sel_change;
        app.handle_channel_search_key(&KeyEvent::new(KeyCode::Char('j'), KeyModifiers::empty()));
        assert!(
            app.state.ui.channel_search.last_sel_change > before,
            "detail 列表光标移动应刷新时间戳"
        );
        Ok(())
    }

    /// 造一个「结果列 1 张带封面专辑、其详情帧在 detail 栈顶」的 probed App,返回封面 URL。
    /// 图片防抖系列测试共用；是否把图塞进解码缓存由各测试自定。
    fn app_with_covered_album() -> color_eyre::Result<(crate::App, mineral_model::MediaUrl)> {
        use mineral_model::{Album, AlbumId, MediaUrl};

        let (mut app, _submitted) =
            crate::test_support::app_with_channel_search_probed(vec![SearchKind::Album])?;
        if let Some(s) = app.state.ui.channel_search.current_mut() {
            s.set_query("q");
        }
        let url = MediaUrl::remote("https://x.y/cover.jpg")?;
        app.state.apply(&LibraryEvent::SearchResults {
            source: SourceKind::NETEASE,
            kind: SearchKind::Album,
            query: "q".to_owned(),
            batch: 0,
            payload: SearchPayload::Albums(vec![
                Album::builder()
                    .id(AlbumId::new(SourceKind::NETEASE, "al1"))
                    .name("al1".to_owned())
                    .cover_url(Some(url.clone()))
                    .build(),
            ]),
            complete: false,
        });
        Ok((app, url))
    }

    /// 封面编码派发尊重 search 面板的滚动防抖：选中刚变时不投编码，停稳后只派发一次。
    #[tokio::test]
    async fn search_cover_encode_respects_scroll_debounce() -> color_eyre::Result<()> {
        use std::sync::Arc;
        use std::time::Instant;

        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let (mut app, url) = app_with_covered_album()?;
        app.state.resources.images.start_test_encoder();
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::new(64, 64));
        app.state
            .resources
            .images
            .cache
            .insert_test(&url, Arc::new(img))?;

        let mut t = Terminal::new(TestBackend::new(120, 44))?;
        // 窗内(选中刚变):不投编码。
        app.state.ui.channel_search.last_sel_change = Instant::now();
        t.draw(|f| crate::test_support::prepare_and_draw(f, &mut app))?;
        assert!(
            app.state.resources.images.encode_pending.is_empty(),
            "滚动窗内不应派发封面编码"
        );
        // 停稳(窗外):恰好派发一次。
        app.state.ui.channel_search.last_sel_change = rewound();
        t.draw(|f| crate::test_support::prepare_and_draw(f, &mut app))?;
        assert_eq!(
            app.state.resources.images.encode_pending.len(),
            1,
            "停稳后应恰好派发一次封面编码"
        );
        Ok(())
    }
}
