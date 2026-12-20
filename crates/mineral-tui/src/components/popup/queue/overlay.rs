//! 浮动 queue 面板:展示当前播放队列,vim 风格导航 + Enter 播放。

use super::QueueInput;
use std::cell::OnceCell;
use std::time::Instant;

use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph, Row, StatefulWidget, Table, TableState, Widget};

use super::columns::QueueColumns;
use super::footer::remaining_label;
use super::row::{RowDecor, build_row};
use crate::components::layout::shared::list_expansion;
use crate::components::layout::shared::list_minimap::{MinimapCursor, MinimapEntry};
use crate::components::layout::shared::marquee::{MarqueeCtx, resolve_column_rects, row_marquee};
use crate::components::layout::shared::scroll_table::{PreparedMinimap, PreparedTable};
use crate::components::layout::shared::thumbnails::{render_table_thumbnails, thumbnail_phase};
use crate::components::popup::component::{
    Chrome, Overlay, OverlayAction, OverlayResponse, base_block,
};
use crate::image::ImageRenderPhase;
use crate::render::color::lerp_color;
use crate::render::theme::Theme;
use crate::runtime::action::{Action, SelectionMove};
use crate::runtime::filter::RowOrder;
use crate::runtime::scroll;
use crate::runtime::scroll::list::{ScrollList, ScrollMotion};
use crate::runtime::state::{FilteredListFrame, ListExpansionState, OverlayReveal};

/// 浮动 queue 浮层。
///
/// 持有 UI-local 光标 + 视口滚动(`list`，快照只钳制范围，本地移动确认后跟随条目)
/// 与本地 `/` 模糊过滤态(`search`);队列曲目是后端权威态,通过 `QueueInput` 借入。
///
/// `/` 过滤只重排**显示**:光标 `list` 索引的是过滤视图(按匹配分降序),经
/// [`Self::visible`] 映射回队列真实下标;底层 `player.queue`(播放顺序)分毫不动。
pub(crate) struct QueueOverlay {
    /// 光标 + 视口滚动态(UI-local;走通用 [`ScrollList`])。**索引过滤视图**,非队列 raw 下标。
    pub(super) list: ScrollList,

    /// 本列表选中标题的滚动状态。
    pub(crate) title: crate::runtime::marquee::Marquee,

    /// 本地 `/` 模糊过滤态(查询串 + 输入态 + matcher);复用通用「本地模糊过滤域」。
    /// `deep_cache` 对队列恒空、不触碰。装箱是因 [`SearchState`](crate::runtime::state::SearchState)
    /// 内含 nucleo matcher + 多份缓存体量大,直接嵌入会让 `AppOverlay` 各变体尺寸悬殊。
    pub(super) search: Box<crate::runtime::state::SearchState>,

    pub(super) order: OnceCell<RowOrder>,

    /// 清除过滤的可见帧与展开进度；装箱避免增大整个浮层枚举。
    pub(super) expansion: Box<ListExpansionState<usize>>,

    /// 最近的光标或过滤变化,用于缩略图编码防抖;时长从当前配置读取。
    pub(super) last_sel_change: Instant,

    /// 准备阶段确定的本层与上层揭开进度。
    pub(super) reveal: OverlayReveal,
}

impl QueueOverlay {
    /// 新建:光标 + 视口直接定位到 `sel`(打开浮层时通常传在播歌下标),不从队首长程滑过来。
    pub(crate) fn new(sel: usize) -> Self {
        Self {
            list: ScrollList::at(sel),
            title: crate::runtime::marquee::Marquee::default(),
            search: Box::new(crate::runtime::state::SearchState::new()),
            order: OnceCell::new(),
            expansion: Box::default(),
            last_sel_change: Instant::now(),
            reveal: OverlayReveal::default(),
        }
    }

    /// 队列快照替换后钳制光标，并丢弃不再对应当前队列的画面坐标。
    pub(crate) fn clamp(&mut self, len: usize) {
        self.order.take();
        self.expansion.invalidate();
        let selected = self.list.sel();
        self.list.clamp(len);
        if self.list.sel() != selected {
            self.last_sel_change = Instant::now();
        }
    }

    /// 与本次编辑对应的队列已同步后，光标跟随条目的新下标。
    pub(crate) fn follow_reorder(&mut self, destination: usize) {
        self.list.set_sel(destination);
        self.last_sel_change = Instant::now();
    }

    /// 与浮层栈同拍推进搜索展开，结束后释放可见帧。
    pub(crate) fn tick_search_expansion(&mut self) {
        self.expansion.tick();
    }

    /// 配置热更时保留搜索展开相位，只重设其速度。
    pub(crate) fn retempo_search_expansion(&mut self, ticks: u16) {
        self.expansion.retempo(ticks);
    }

    /// 当前光标行(过滤视图位;集成测试断言用)。脚本 ctx 采集要队列真实下标走
    /// [`Self::raw_cursor`],不用这个视图位。
    #[cfg(test)]
    pub(crate) fn cursor(&self) -> usize {
        self.list.sel()
    }

    /// 选中行在屏幕上的矩形(供其上叠 `y` 复制菜单贴行下方弹)。停靠几何与渲染同源
    /// ([`crate::components::popup::dock_full_rect`]),内区去边框后:表头占 1 行,选中行 = 内区 y + 1 + (光标 − 视口
    /// offset)。`offset` 走只读 `Frozen` 快照,平移途中 `pin_cursor` 钳边与渲染端一致。
    pub(crate) fn row_anchor(&self, ctx: &QueueInput<'_>) -> Rect {
        let full = ctx.panel_area;
        // base_block 是 Borders::ALL,内区四周各去 1。
        let inner = Rect::new(
            full.x.saturating_add(1),
            full.y.saturating_add(1),
            full.width.saturating_sub(2),
            full.height.saturating_sub(2),
        );
        let len = self.visible(ctx).len();
        let viewport = usize::from(inner.height.saturating_sub(1));
        let offset = self.list.offset(len, viewport);
        let pinned = scroll::viewport::pin_cursor(self.list.sel(), offset, viewport);
        let dy = u16::try_from(pinned.saturating_sub(offset)).unwrap_or(0);
        Rect::new(
            inner.x,
            // +1 表头(无内层边框)。
            inner.y.saturating_add(1).saturating_add(dy),
            inner.width,
            1,
        )
    }

    /// 过滤命中为空时的占位:内区垂直中点居中一行暗色提示,替代空表(空表读成
    /// 「队列为空」,而此处是「过滤没命中」)。
    fn render_no_matches(&self, buf: &mut Buffer, inner: Rect, theme: &Theme) {
        if inner.height == 0 {
            return;
        }
        let msg = format!("no match for /{}", self.search.query());
        let line = Line::from(Span::styled(msg, Style::new().fg(theme.overlay))).centered();
        let row = Rect::new(
            inner.x,
            inner.y.saturating_add(inner.height / 2),
            inner.width,
            1,
        );
        Paragraph::new(line).render(row, buf);
    }
}

impl QueueOverlay {
    /// 按同一行构造器生成当前窗口或展开旧端的表格输入。
    fn table(
        &self,
        inner: Rect,
        ctx: &QueueInput<'_>,
        theme: &Theme,
        window: std::ops::Range<usize>,
    ) -> (Table<'static>, Vec<Rect>, QueueColumns) {
        // 在播样式按 server 的队列位置锚点定位;按歌曲身份匹配会点亮重复曲的所有副本。
        let current_idx = ctx.current;
        let cols =
            QueueColumns::for_width(inner.width).with_thumbnails(ctx.images.supports_thumbnails());
        let header = Row::new(cols.header_cells())
            .style(Style::new().fg(theme.subtext).add_modifier(Modifier::BOLD));

        let widths = cols.widths();
        // 表格选中行的 fade 实际会被 row_highlight_style 整行 fg 盖掉(刻意保留整行
        // accent,见 MarqueeCtx::fade_to 注);fade_to 仍按其底色给,不误导插值方向。
        let marquee_ctx = MarqueeCtx::new(
            &self.title,
            ctx.cfg.animation(),
            ctx.frame_now,
            theme,
            /*fade_to*/ theme.surface0,
        );
        // highlight_symbol "▌ " 占 2 格;标题与封面共用 Table 的实际列边界。
        let columns = resolve_column_rects(inner, &widths, 2);
        let title_w = columns
            .get(cols.title_index())
            .map_or(0, |column| column.width);
        // 过滤视图:按匹配分降序的队列真实下标;无过滤词恒等 `0..len`。空命中时画占位。
        let visible = self.visible(ctx);
        let sel = self.list.sel();
        let build_table = |window: std::ops::Range<usize>| {
            let rows: Vec<Row<'_>> = window
                .filter_map(|view_i| visible.get(view_i).map(|raw_i| (view_i, raw_i)))
                .filter_map(|(view_i, raw_i)| {
                    let s = ctx.queue.get(raw_i)?;
                    let decor = RowDecor {
                        // 在播样式按队列真实下标定位,不随过滤重排漂移。
                        is_current: current_idx == Some(raw_i),
                        loved: ctx.is_liked(s),
                        marquee: row_marquee(view_i == sel, &marquee_ctx, title_w),
                        hits: self.row_hits(s),
                    };
                    Some(build_row(s, theme, cols, decor))
                })
                .collect();

            // 焦点让给压在上面的菜单时,选中高亮按其揭开进度淡向底色——两层同时全亮会读成
            // 「两处都在等输入」。用同一个进度插值,交接与菜单的淡入严格同拍。
            let yielded = self.reveal.yielded();
            let (num, denom) = (u64::from(yielded), u64::from(OverlayReveal::FULL));
            let highlight_bg = lerp_color(theme.surface0, theme.base, num, denom);
            let highlight_fg = lerp_color(theme.accent, theme.subtext, num, denom);
            Table::new(rows, widths)
                .header(header)
                .row_highlight_style(
                    Style::new()
                        .bg(highlight_bg)
                        .fg(highlight_fg)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▌ ")
        };

        (build_table(window), columns, cols)
    }
}

impl Overlay for QueueOverlay {
    fn dependencies(
        &self,
        ctx: &QueueInput<'_>,
        env: crate::components::frame::FrameEnv<'_>,
        inputs: &mut crate::render::memo::Dependencies<'_>,
    ) {
        inputs.observe(&ctx.version);
        inputs.observe(ctx.liked);
        inputs.observe(&(ctx.current, ctx.attached, ctx.playing));
        inputs.observe(&(self.reveal.own, self.reveal.above));
        inputs.observe(&super::footer::remaining_label(
            ctx,
            ctx.panel_area.width.saturating_sub(2),
        ));
        self.search.dependencies(inputs);
        let visible = self.visible(ctx);
        let viewport = usize::from(ctx.panel_area.height.saturating_sub(3));
        self.list.dependencies(inputs, visible.len(), viewport);
        self.title
            .dependencies(inputs, env.config.animation(), env.now);
        inputs.observe(&self.expansion.active.is_some());
        if self.expansion.active.is_some() {
            inputs.time(env.now);
        }
        let offset = self.list.offset(visible.len(), viewport);
        for index in offset..offset.saturating_add(viewport).min(visible.len()) {
            let url = visible
                .get(index)
                .and_then(|raw| ctx.queue.get(raw))
                .and_then(|song| song.cover_url.as_ref());
            ctx.images.thumbnail_dependency(inputs, url);
        }
    }

    type Input<'a> = QueueInput<'a>;

    fn chrome(&self) -> Chrome {
        Chrome {
            pct_w: 60,
            pct_h: 70,
            min_w: 40,
            min_h: 12,
            max_w: 96,
            max_h: 32,
            animated: true,
            dock: true,
            anchor: None,
            align: None,
        }
    }

    fn block(&self, ctx: &QueueInput<'_>, theme: &Theme, focused: bool) -> Block<'static> {
        let border_color = if focused {
            theme.accent
        } else {
            theme.surface1
        };
        let inner_w = ctx.panel_area.width;
        // 顶栏:` queue ` + `/query` 输入片段(与浏览页同位,输入框在上不在底栏)。
        let mut title = vec![Span::styled(" queue ", Style::new().fg(theme.subtext))];
        title.extend(self.search_input(theme));
        base_block(theme)
            .border_style(Style::new().fg(border_color))
            .title(Line::from(title))
            // 底栏左下:过滤态 `命中位 / 命中数`,否则 `n / total`。
            .title_bottom(
                Line::from(self.position_bottom(ctx)).style(Style::new().fg(theme.overlay)),
            )
            .title_bottom(
                Line::from(remaining_label(ctx, inner_w))
                    .right_aligned()
                    .style(Style::new().fg(theme.overlay)),
            )
    }

    fn prepare(
        &mut self,
        inner: Rect,
        ctx: &QueueInput<'_>,
        cx: &mut crate::components::frame::PrepareCx<'_>,
        reveal: OverlayReveal,
    ) {
        let advance = cx.advance;
        self.reveal = reveal;
        let visible = self.visible(ctx);
        let motion = ScrollMotion::Advancing {
            scrolloff: ctx.scrolloff(),
            glide_ticks: ctx.list_glide_ticks(),
        };
        let ticks = ctx.minimap_cursor_ticks();
        let viewport = usize::from(inner.height.saturating_sub(1));
        self.list
            .prepare(visible.len(), viewport, motion, ticks, advance);
        let current = ctx.current;
        let playing = current.and_then(|raw| visible.iter().position(|index| index == raw));
        let track = Rect::new(inner.right(), inner.y, 1, inner.height);
        crate::components::layout::shared::list_minimap::prepare_minimap(
            &mut self.list,
            visible.len(),
            track,
            playing.into_iter(),
            motion,
            ticks,
            ctx.cfg.minimap(),
            advance,
        );
        let cols =
            QueueColumns::for_width(inner.width).with_thumbnails(ctx.images.supports_thumbnails());
        let columns = resolve_column_rects(inner, &cols.widths(), 2);
        let offset = self.list.offset(visible.len(), viewport);
        let window = offset..offset.saturating_add(viewport).min(visible.len());
        let selected = self.list.sel();
        if window.contains(&selected)
            && let Some(song) = visible.get(selected).and_then(|index| ctx.queue.get(index))
        {
            let width = columns
                .get(cols.title_index())
                .map_or(0, |column| column.width);
            crate::components::layout::shared::marquee::prepare_song(
                &mut self.title,
                song,
                width,
                ctx.frame_now,
            );
        }
        if cols.thumbnails
            && let Some(column) = columns.get(1)
        {
            let phase = if reveal.own < OverlayReveal::FULL {
                ImageRenderPhase::Offscreen
            } else {
                thumbnail_phase(
                    cx.image_phase,
                    motion,
                    ctx.frame_now,
                    self.last_sel_change,
                    std::time::Duration::from_millis(*ctx.cfg.cover().debounce_ms()),
                )
            };
            let covers = window.map(|index| {
                visible
                    .get(index)
                    .and_then(|index| ctx.queue.get(index))
                    .and_then(|song| song.cover_url.as_ref())
            });
            crate::components::layout::shared::thumbnails::declare_table_thumbnails(
                &mut cx.images,
                *column,
                covers,
                phase,
            );
        }
        if reveal.own != OverlayReveal::FULL || reveal.yielded() != 0 {
            self.expansion.invalidate();
        } else {
            let (area, body) = expansion_areas(inner);
            if self.is_filtering()
                && (self.expansion.inputs.changed(area, cx.frame, |inputs| {
                    self.dependencies(ctx, cx.frame, inputs)
                }) || self.expansion.filtered_frame.is_none())
            {
                self.expansion.filtered_frame =
                    Some(self.filtered_frame(inner, ctx, cx.frame.theme));
            }
            self.expansion.prepare(area, body);
            self.expansion.declare_images(&mut cx.images);
        }
    }

    fn render_content(&self, buf: &mut Buffer, inner: Rect, ctx: &QueueInput<'_>, theme: &Theme) {
        let reveal = self.reveal;
        let (area, body) = expansion_areas(inner);
        let surface = if reveal.own == OverlayReveal::FULL && reveal.yielded() == 0 {
            Some(list_expansion::begin_list(
                buf,
                area,
                body,
                self.expansion.active.as_ref(),
            ))
        } else {
            None
        };
        let visible = self.visible(ctx);
        if visible.is_empty() && self.is_filtering() {
            self.render_no_matches(buf, inner, theme);
            return;
        }
        if self.is_filtering()
            && let Some(frame) = &self.expansion.filtered_frame
            && frame.area == area
        {
            frame.content.paint_rows(buf);
            return;
        }
        // 视口行数 = 内区高 - 表头(边框归浮层 chrome);offset 跨帧持久 + 缓动平移。
        // 行数按过滤视图长度(而非队列全长),视口 / offset 才与实际画的行数对齐。
        let viewport = usize::from(inner.height.saturating_sub(1));
        let offset = self.list.offset(visible.len(), viewport);
        let window = offset..offset.saturating_add(viewport).min(visible.len());
        let (table, columns, cols) = self.table(inner, ctx, theme, window.clone());
        let selected =
            scroll::viewport::pin_cursor(self.list.sel(), offset, viewport).saturating_sub(offset);
        StatefulWidget::render(
            &table,
            inner,
            buf,
            &mut TableState::default().with_selected(Some(selected)),
        );
        let column = columns.get(1).filter(|_| cols.thumbnails);
        let covers = || {
            window
                .clone()
                .map(|index| ctx.queue.get(visible.get(index)?)?.cover_url.as_ref())
        };
        if let Some(column) = column {
            render_table_thumbnails(buf, ctx.images, *column, covers());
        }
        if let Some(surface) = surface {
            list_expansion::finish_list(
                buf,
                self.expansion.active.as_ref(),
                theme,
                surface,
                window.clone(),
            );
        }
    }

    fn render_border(
        &self,
        buf: &mut Buffer,
        area: Rect,
        inner: Rect,
        ctx: &QueueInput<'_>,
        theme: &Theme,
    ) {
        self.render_minimap(buf, area, inner, ctx, theme);
    }

    fn on_key(&mut self, key: &KeyEvent, ctx: &QueueInput<'_>) -> OverlayResponse {
        self.expansion.interrupt();
        // `/` 输入态:吞键进过滤词(文本编辑),优先于一切动作与半穿透。
        if self.is_typing() {
            return self.on_search_key(key, ctx);
        }
        // 非输入态:导航 / 激活 / 关闭全走 on_action(跟随键位重映射与 behavior 步长);
        // 未映射裸键半穿透给全局(播放控制族,白名单在 App::passes_overlay)。
        OverlayResponse::Pass
    }

    fn on_action(&mut self, action: Action, ctx: &QueueInput<'_>) -> Option<OverlayResponse> {
        self.expansion.interrupt();
        // `/` 输入态:所有键让给 on_key 做文本编辑(裸 KeyCode 分派),动作层一律不认。
        if self.is_typing() {
            return None;
        }
        // 过滤视图长度决定导航范围;光标索引视图位,操作前经 `visible` 映射回队列真实下标。
        let visible = self.visible(ctx);
        self.list.clamp(visible.len());
        let len = visible.len();
        let sel = self.list.sel();
        let raw = visible.get(sel);
        let response = match action {
            Action::MoveSelection(mv) => {
                self.list.move_by(mv, len);
                Some(OverlayResponse::Consumed)
            }
            // `<C-d>` 族:视口目标与光标同移 n 行(vim 语义);光标边界由 page 钳,
            // 视口上界由渲染端统一钳。
            Action::Scroll(step) => {
                let delta = scroll::viewport::step_delta(step, ctx.cfg.behavior());
                self.list.page(delta, len, ctx.list_glide_ticks());
                Some(OverlayResponse::Consumed)
            }
            // `/`:进入模糊过滤输入态。
            Action::EnterSearch => {
                self.begin_search(ctx);
                Some(OverlayResponse::Consumed)
            }
            // back:过滤生效时先清词退出过滤(留在浮层),否则关闭本浮层。
            Action::BackOrClearSearch => {
                if self.is_filtering() {
                    self.clear_filter(ctx);
                    Some(OverlayResponse::Consumed)
                } else {
                    Some(OverlayResponse::Do(OverlayAction::CloseTop))
                }
            }
            // open_queue(toggle)/ quit 收敛为关闭本浮层。
            Action::OpenQueue | Action::OpenQuitConfirm => {
                Some(OverlayResponse::Do(OverlayAction::CloseTop))
            }
            Action::ActivateSelection => Some(raw.map_or(OverlayResponse::Consumed, |i| {
                OverlayResponse::Do(OverlayAction::PlayQueueIndex(i))
            })),
            // `y`:为当前光标行弹复制菜单(贴行下方、叠在 queue 之上);queue 只读复制,不改队列。
            Action::OpenCopyMenu => Some(raw.map_or(OverlayResponse::Consumed, |i| {
                OverlayResponse::Do(OverlayAction::CopyQueueIndex {
                    idx: i,
                    anchor: self.row_anchor(ctx),
                })
            })),
            // 操作菜单:为当前光标行弹队列操作菜单(贴行下方、叠在 queue 之上)。
            Action::OpenActionMenu => Some(raw.map_or(OverlayResponse::Consumed, |i| {
                OverlayResponse::Do(OverlayAction::QueueActionMenu {
                    idx: i,
                    anchor: self.row_anchor(ctx),
                })
            })),
            // 收藏:浮层自持光标,不走 browse 页那条「按 View 取选中曲」的路径。
            Action::ToggleLoveSelection => Some(raw.map_or(OverlayResponse::Consumed, |i| {
                OverlayResponse::Do(OverlayAction::ToggleLoveQueueIndex(i))
            })),
            // 下载光标行。
            Action::DownloadSelection => Some(raw.map_or(OverlayResponse::Consumed, |i| {
                OverlayResponse::Do(OverlayAction::DownloadQueueIndex(i))
            })),
            // 上下移动条目:过滤态屏蔽——视图按分重排后「上一格」对应队列非相邻位,
            // 移动语义混乱。这里只提交方向，边界与光标跟随由编辑执行器按确认后的队列处理。
            Action::ReorderSelection(mv) => {
                if self.is_filtering() {
                    return Some(OverlayResponse::Consumed);
                }
                match (raw, mv) {
                    (Some(idx), SelectionMove::Up(_) | SelectionMove::Down(_)) => {
                        Some(OverlayResponse::Do(OverlayAction::ReorderQueueIndex {
                            idx,
                            down: matches!(mv, SelectionMove::Down(_)),
                        }))
                    }
                    _ => Some(OverlayResponse::Consumed),
                }
            }
            // 跳回在播条目:找到在播歌在过滤视图中的位置移光标(被过滤掉则不动)。只移光标
            // 不碰视口——视口交给渲染端 Advancing 缓动滚过去,故是「滚动到那里」而非瞬移。
            Action::JumpToCurrent => {
                if let Some(cur) = ctx.current
                    && let Some(view_i) = visible.iter().position(|r| r == cur)
                {
                    self.list.set_sel(view_i);
                }
                Some(OverlayResponse::Consumed)
            }
            // 其余(播放控制族等)不认 → 回落 on_key(Pass 半穿透)。
            _ => None,
        };
        if self.list.sel() != sel {
            self.last_sel_change = Instant::now();
        }
        response
    }
}

impl QueueOverlay {
    fn filtered_frame(
        &self,
        inner: Rect,
        ctx: &QueueInput<'_>,
        theme: &Theme,
    ) -> FilteredListFrame<usize> {
        let (area, body) = expansion_areas(inner);
        let visible = self.visible(ctx);
        let viewport = usize::from(body.height);
        let offset = self.list.offset(visible.len(), viewport);
        let window = offset..offset.saturating_add(viewport).min(visible.len());
        let (table, columns, cols) = self.table(inner, ctx, theme, window.clone());
        let images = columns
            .get(1)
            .filter(|_| cols.thumbnails)
            .map_or_else(Vec::new, |column| {
                crate::components::layout::shared::thumbnails::snapshot_thumbnails(
                    ctx.images,
                    *column,
                    window
                        .clone()
                        .map(|i| ctx.queue.get(visible.get(i)?)?.cover_url.as_ref()),
                )
            });
        let entries = visible
            .iter()
            .enumerate()
            .filter_map(|(index, raw)| {
                let loved = ctx.is_liked(ctx.queue.get(raw)?);
                let playing = ctx.current == Some(raw);
                (loved || playing).then_some(MinimapEntry {
                    index,
                    loved,
                    playing,
                })
            })
            .collect();
        FilteredListFrame {
            area,
            body,
            rows: window.filter_map(|i| visible.get(i)).collect(),
            content: PreparedTable {
                table,
                area: inner,
                border: Some((area, self.block(ctx, theme, true))),
                images,
                selected: Some(
                    scroll::viewport::pin_cursor(self.list.sel(), offset, viewport)
                        .saturating_sub(offset),
                ),
                minimap: Some(PreparedMinimap {
                    area: Rect::new(inner.right(), inner.y, 1, inner.height),
                    total: visible.len(),
                    cursor: MinimapCursor::new(&self.list, visible.len(), ctx.cfg.minimap()),
                    entries,
                    theme: *theme,
                }),
            },
        }
    }
}

fn expansion_areas(inner: Rect) -> (Rect, Rect) {
    let area = Rect::new(
        inner.x.saturating_sub(1),
        inner.y.saturating_sub(1),
        inner.width.saturating_add(2),
        inner.height.saturating_add(2),
    );
    let body = Rect::new(
        inner.x,
        inner.y.saturating_add(1),
        inner.width,
        inner.height.saturating_sub(1),
    );
    (area, body)
}

#[cfg(test)]
mod tests {

    use super::QueueOverlay;
    use crate::components::popup::component::{Overlay, OverlayAction, OverlayResponse};
    use crate::runtime::action::{Action, SelectionMove};
    use crate::runtime::state::AppState;
    use crate::test_support::endserenading;

    /// 造一个填了队列的 [`AppState`],并把在播歌设为下标 `current`(None 表示无在播)。
    fn ctx_with_queue(len: usize, current: Option<usize>) -> color_eyre::Result<AppState> {
        let mut s = AppState::test_default()?;
        let queue = endserenading(len);
        s.models.playback.track = current.and_then(|i| queue.get(i).cloned());
        // 游标是队列在播行的下标依据(server 在播锚点的镜像)。
        s.models.queue.cursor = mineral_protocol::PlayCursor::InQueue(current.unwrap_or(0));
        s.models.queue.songs = queue;
        Ok(s)
    }

    /// 封面在抽屉半开与稳态两种渲染下跟随过滤后的行和滚动视口:标题完整、封面身份对应
    /// 过滤后的队列真实下标、缺图行留空。
    #[test]
    fn queue_thumbnails_follow_filtered_rows_and_keep_text() -> color_eyre::Result<()> {
        use std::sync::Arc;

        use mineral_model::MediaUrl;
        use ratatui::buffer::{Buffer, Cell};
        use ratatui::layout::Rect;

        use crate::components::layout::shared::thumbnails::THUMBNAIL_COLUMNS;
        use crate::image::ImageEngine;
        use crate::runtime::state::OverlayReveal;

        let theme = crate::test_support::default_theme()?;
        let mut ctx = AppState::test_default()?;
        ctx.resources.images = ImageEngine::disabled_kitty(Arc::clone(&ctx.cfg));
        let mut previews = Vec::new();
        for index in 0..12 {
            let name = format!(
                "{}-{index:02}",
                if index % 2 == 0 { "keep" } else { "skip" }
            );
            let mut song = mineral_test::song(&name);
            if index == 4 {
                previews.push(None);
            } else {
                let url = MediaUrl::remote(&format!("https://example.com/queue-{index}.png"))?;
                ctx.resources.images.insert_test_thumbnail(&url)?;
                let mut probe = Buffer::empty(Rect::new(0, 0, THUMBNAIL_COLUMNS, 1));
                ctx.resources
                    .images
                    .render_thumbnail(Some(&url), probe.area, &mut probe);
                previews.push(
                    probe
                        .cell((0, 0))
                        .map(|cell| (cell.symbol().to_owned(), cell.fg, cell.underline_color)),
                );
                song.cover_url = Some(url);
            }
            ctx.models.queue.songs.push(song);
        }
        ctx.models.playback.track = ctx.models.queue.songs.get(6).cloned();
        ctx.models.queue.cursor = mineral_protocol::PlayCursor::InQueue(6);
        for width in [40, 50, 80] {
            let area = Rect::new(7, 3, width, 4);
            let viewport = usize::from(area.height - 1);
            let mut overlay = QueueOverlay::new(0);
            overlay.search.set_query("keep");
            let visible = overlay.visible(&crate::app::overlays::input::queue(&ctx));
            assert_eq!(visible.iter().collect::<Vec<_>>(), vec![0, 2, 4, 6, 8, 10]);

            // 当前窗口每行:标题完整、封面身份对应过滤后的队列真实下标、缺图行留空。
            let assert_window = |offset: usize, buffer: &Buffer| -> color_eyre::Result<()> {
                let first_song = visible
                    .get(offset)
                    .and_then(|index| ctx.models.queue.songs.get(index))
                    .ok_or_else(|| color_eyre::eyre::eyre!("窗口首行应在过滤视图内"))?;
                let first_row = area.y + 1;
                let title_x = (area.left()..area.right())
                    .find(|&x| {
                        buffer.cell((x, first_row)).is_some_and(|cell| {
                            first_song
                                .name
                                .chars()
                                .next()
                                .is_some_and(|first| cell.symbol().starts_with(first))
                        })
                    })
                    .ok_or_else(|| color_eyre::eyre::eyre!("缺少队列曲目名称"))?;
                for (row, raw_index) in visible.iter().skip(offset).take(viewport).enumerate() {
                    let y = first_row + u16::try_from(row)?;
                    let song = ctx
                        .models
                        .queue
                        .songs
                        .get(raw_index)
                        .ok_or_else(|| color_eyre::eyre::eyre!("缺少队列曲目"))?;
                    let text = (title_x..area.right())
                        .filter_map(|x| buffer.cell((x, y)).map(Cell::symbol))
                        .collect::<String>();
                    assert!(text.contains(&song.name), "图片后的标题应完整显示: {text}");
                    let cell = buffer
                        .cell((title_x - THUMBNAIL_COLUMNS - 1, y))
                        .ok_or_else(|| color_eyre::eyre::eyre!("缺少队列图片格"))?;
                    if let Some((symbol, foreground, underline)) =
                        previews.get(raw_index).and_then(Option::as_ref)
                    {
                        assert_eq!(
                            (cell.symbol(), cell.fg, cell.underline_color),
                            (symbol.as_str(), *foreground, *underline),
                            "封面身份必须对应 {raw_index}"
                        );
                    } else {
                        assert_eq!(cell.symbol(), " ", "缺图的行必须留空");
                    }
                }
                Ok(())
            };

            // 抽屉半开(own < FULL):封面按 Offscreen 阶段出,窗口在过滤视图首段(含缺图行)。
            overlay.reveal = OverlayReveal { own: 500, above: 0 };
            let mut buffer = Buffer::empty(area);
            overlay.render_content(
                &mut buffer,
                area,
                &crate::app::overlays::input::queue(&ctx),
                &theme,
            );
            let offset = overlay.list.offset(visible.len(), viewport);
            assert_eq!(offset, 0);
            assert_window(offset, &buffer)?;

            // 稳态下将「末行」操作选中的曲目放到窗口底部,覆盖过滤视图尾段。
            overlay.reveal = OverlayReveal {
                own: OverlayReveal::FULL,
                above: 0,
            };
            overlay.on_action(
                Action::MoveSelection(SelectionMove::Last),
                &crate::app::overlays::input::queue(&ctx),
            );
            overlay.list.place(overlay.cursor(), viewport - 1);
            let mut buffer = Buffer::empty(area);
            overlay.render_content(
                &mut buffer,
                area,
                &crate::app::overlays::input::queue(&ctx),
                &theme,
            );
            let offset = overlay.list.offset(visible.len(), viewport);
            assert_eq!(offset, visible.len() - viewport);
            assert_window(offset, &buffer)?;
        }
        Ok(())
    }

    /// `<C-d>` 族滚动动作:翻页档移 `page_scroll_rows`、单行档移 `line_scroll_rows`
    /// (步长随默认配置算,调默认值不该改这条测试),越界钳首末行,均被 `Consumed`。
    #[test]
    fn scroll_action_pages_queue_cursor() -> color_eyre::Result<()> {
        use crate::runtime::action::ScrollStep;
        // EndSerenading fixture 只有 10 首,翻页步长不止 10 行,队列要更长。
        let mut ctx = AppState::test_default()?;
        ctx.models.queue.songs = (0..100)
            .map(|i| mineral_test::song(&format!("q{i}")))
            .collect();
        let page = *ctx.cfg.behavior().page_scroll_rows();
        let line = *ctx.cfg.behavior().line_scroll_rows();
        let mut o = QueueOverlay::new(0);
        assert!(matches!(
            o.on_action(
                Action::Scroll(ScrollStep::PageDown),
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Consumed)
        ));
        assert_eq!(o.cursor(), page, "翻页档下移 page_scroll_rows");
        o.on_action(
            Action::Scroll(ScrollStep::LineDown),
            &crate::app::overlays::input::queue(&ctx),
        );
        assert_eq!(o.cursor(), page + line, "单行档下移 line_scroll_rows");
        o.on_action(
            Action::Scroll(ScrollStep::PageUp),
            &crate::app::overlays::input::queue(&ctx),
        );
        o.on_action(
            Action::Scroll(ScrollStep::PageUp),
            &crate::app::overlays::input::queue(&ctx),
        );
        assert_eq!(o.cursor(), 0, "上滚越界钳到首行");
        Ok(())
    }

    /// `y`(OpenCopyMenu)产出 CopyQueueIndex(当前光标);`o`(OpenActionMenu)被显式吞掉
    /// (Consumed)——queue 只读复制、无操作语义。
    #[test]
    fn copy_menu_action_and_action_menu_swallowed() -> color_eyre::Result<()> {
        let ctx = ctx_with_queue(4, None)?;
        let mut o = QueueOverlay::new(2);
        let resp = o.on_action(
            Action::OpenCopyMenu,
            &crate::app::overlays::input::queue(&ctx),
        );
        let Some(OverlayResponse::Do(OverlayAction::CopyQueueIndex { idx, .. })) = resp else {
            color_eyre::eyre::bail!("y 应产出 CopyQueueIndex");
        };
        assert_eq!(idx, 2, "复制作用于当前光标行");
        let resp = o.on_action(
            Action::OpenActionMenu,
            &crate::app::overlays::input::queue(&ctx),
        );
        let Some(OverlayResponse::Do(OverlayAction::QueueActionMenu { idx, .. })) = resp else {
            color_eyre::eyre::bail!("o 应产出 QueueActionMenu");
        };
        assert_eq!(idx, 2, "操作同样作用于当前光标行");
        Ok(())
    }

    /// 收藏 / 下载 / 跳回在播都以浮层私有光标为准,不走 browse 页的「当前 View 选中曲」。
    #[test]
    fn love_download_and_jump_use_the_overlay_cursor() -> color_eyre::Result<()> {
        let ctx = ctx_with_queue(6, /*current*/ Some(4))?;
        let mut o = QueueOverlay::new(1);
        assert!(matches!(
            o.on_action(
                Action::ToggleLoveSelection,
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Do(OverlayAction::ToggleLoveQueueIndex(1)))
        ));
        assert!(matches!(
            o.on_action(
                Action::DownloadSelection,
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Do(OverlayAction::DownloadQueueIndex(1)))
        ));
        assert!(matches!(
            o.on_action(
                Action::JumpToCurrent,
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Consumed)
        ));
        assert_eq!(o.cursor(), 4, "跳回在播条目");
        Ok(())
    }

    /// 移动输入只提交方向，不预移光标；端点判断留到意图执行时。
    #[test]
    fn reorder_emits_direction_without_moving_cursor() -> color_eyre::Result<()> {
        let ctx = ctx_with_queue(3, None)?;
        let mut o = QueueOverlay::new(0);
        // 当前处于端点也传递方向，之前尚未确认的移动可能改变它的位置。
        assert!(matches!(
            o.on_action(
                Action::ReorderSelection(SelectionMove::Up(1)),
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Do(OverlayAction::ReorderQueueIndex {
                idx: 0,
                down: false,
            }))
        ));
        assert_eq!(o.cursor(), 0, "端点不环绕");

        let resp = o.on_action(
            Action::ReorderSelection(SelectionMove::Down(1)),
            &crate::app::overlays::input::queue(&ctx),
        );
        let Some(OverlayResponse::Do(OverlayAction::ReorderQueueIndex { idx, down })) = resp else {
            color_eyre::eyre::bail!("下移应产出 ReorderQueueIndex");
        };
        assert_eq!((idx, down), (0, true), "带原下标与方向");
        assert_eq!(o.cursor(), 0, "确认前光标保持原位");
        Ok(())
    }

    /// `clamp` 把越界光标钳到 `len-1`,空队列归 0。
    #[test]
    fn clamp_bounds_cursor() {
        let mut o = QueueOverlay::new(9);
        o.clamp(3);
        assert_eq!(o.cursor(), 2);
        o.clamp(0);
        assert_eq!(o.cursor(), 0, "空队列光标归 0");
    }

    /// `on_key` 导航:j/k/g/G 移动光标并 `Consumed`;Enter 产出 `PlayQueueIndex`;
    /// Tab/q/Esc 产出 `CloseTop`;空格 / t 半穿透 `Pass`。
    #[test]
    fn on_key_navigates_and_emits_actions() -> color_eyre::Result<()> {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let ctx = ctx_with_queue(6, None)?;
        let mut o = QueueOverlay::new(0);

        // 导航/激活/关闭走 on_action(语义动作,跟随键位重映射与 behavior 步长)。
        assert!(matches!(
            o.on_action(
                Action::MoveSelection(SelectionMove::Last),
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Consumed)
        ));
        assert_eq!(o.cursor(), 5, "Last 跳末行");
        assert!(matches!(
            o.on_action(
                Action::MoveSelection(SelectionMove::Up(1)),
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Consumed)
        ));
        assert_eq!(o.cursor(), 4);
        assert!(matches!(
            o.on_action(
                Action::MoveSelection(SelectionMove::Down(3)),
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Consumed)
        ));
        assert_eq!(o.cursor(), 5, "大步下移越界钳到末行(步长来自注入配置)");

        assert!(matches!(
            o.on_action(
                Action::ActivateSelection,
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Do(OverlayAction::PlayQueueIndex(5)))
        ));
        // 开关键族(open_queue/quit/back)收敛为关闭本浮层。
        assert!(matches!(
            o.on_action(
                Action::BackOrClearSearch,
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Do(OverlayAction::CloseTop))
        ));
        assert!(matches!(
            o.on_action(Action::OpenQueue, &crate::app::overlays::input::queue(&ctx)),
            Some(OverlayResponse::Do(OverlayAction::CloseTop))
        ));
        // 播放控制族不认 → None(回落裸键 Pass 半穿透)。
        assert!(
            o.on_action(
                Action::TogglePlayPause,
                &crate::app::overlays::input::queue(&ctx)
            )
            .is_none()
        );
        let space = KeyEvent::new(KeyCode::Char(' '), KeyModifiers::empty());
        assert!(matches!(
            o.on_key(&space, &crate::app::overlays::input::queue(&ctx)),
            OverlayResponse::Pass
        ));
        Ok(())
    }

    /// 造一个歌名可辨的队列(`/` 过滤测试用;名即 id,互异)。
    fn named(names: &[&str]) -> Vec<mineral_model::Song> {
        names.iter().map(|n| mineral_test::song(n)).collect()
    }

    /// `/` 过滤:visible 只留命中行,按匹配分降序(最接近输入在顶);底层队列不动。
    #[test]
    fn filter_keeps_only_matches() -> color_eyre::Result<()> {
        let mut ctx = AppState::test_default()?;
        ctx.models.queue.songs = named(&["alpha", "beta", "gamma", "alba"]);
        let mut o = QueueOverlay::new(0);
        o.search.set_query("al");
        let visible = o
            .visible(&crate::app::overlays::input::queue(&ctx))
            .iter()
            .collect::<Vec<_>>();
        assert_eq!(visible.len(), 2, "只 alpha/alba 命中");
        assert!(
            visible.contains(&0) && visible.contains(&3),
            "命中行的队列真实下标是 0/3"
        );
        assert!(
            !visible.contains(&1) && !visible.contains(&2),
            "beta/gamma 落选"
        );
        Ok(())
    }

    /// 过滤态 Enter 播的是**队列真实下标**,不是过滤视图位。
    #[test]
    fn activate_plays_raw_index_under_filter() -> color_eyre::Result<()> {
        let mut ctx = AppState::test_default()?;
        // 只有下标 3 命中,过滤后它是视图第 0 行。
        ctx.models.queue.songs = named(&["one", "two", "three", "zephyr"]);
        let mut o = QueueOverlay::new(0);
        o.search.set_query("zephyr");
        assert_eq!(
            o.raw_cursor(&crate::app::overlays::input::queue(&ctx)),
            Some(3),
            "视图位 0 映射回真实下标 3"
        );
        assert!(
            matches!(
                o.on_action(
                    Action::ActivateSelection,
                    &crate::app::overlays::input::queue(&ctx)
                ),
                Some(OverlayResponse::Do(OverlayAction::PlayQueueIndex(3)))
            ),
            "播真实下标 3"
        );
        Ok(())
    }

    /// 过滤态屏蔽上下移动(视图按分重排后相邻位 ≠ 队列相邻位)。
    #[test]
    fn reorder_suppressed_while_filtering() -> color_eyre::Result<()> {
        let mut ctx = AppState::test_default()?;
        ctx.models.queue.songs = named(&["alpha", "beta", "alba"]);
        let mut o = QueueOverlay::new(0);
        o.search.set_query("al");
        assert!(
            matches!(
                o.on_action(
                    Action::ReorderSelection(SelectionMove::Down(1)),
                    &crate::app::overlays::input::queue(&ctx)
                ),
                Some(OverlayResponse::Consumed)
            ),
            "过滤态吞掉 reorder、不发编辑"
        );
        Ok(())
    }

    /// `/` 进输入态 → 逐字改词 → Enter 保留词退输入 → back 清词退出过滤。与浏览页 `/` 同构。
    #[test]
    fn slash_typing_flow_matches_browse() -> color_eyre::Result<()> {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut ctx = AppState::test_default()?;
        ctx.models.queue.songs = named(&["alpha", "beta"]);
        let mut o = QueueOverlay::new(0);
        assert!(
            o.on_action(
                Action::EnterSearch,
                &crate::app::overlays::input::queue(&ctx)
            )
            .is_some()
        );
        assert!(o.is_typing(), "`/` 进输入态");
        // 输入态下动作层一律不认(让裸键落 on_key 做文本编辑)。
        assert!(
            o.on_action(
                Action::MoveSelection(SelectionMove::Down(1)),
                &crate::app::overlays::input::queue(&ctx)
            )
            .is_none(),
            "输入态 on_action 不认"
        );
        for c in "al".chars() {
            let k = KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty());
            assert!(matches!(
                o.on_key(&k, &crate::app::overlays::input::queue(&ctx)),
                OverlayResponse::Consumed
            ));
        }
        assert_eq!(o.search.query(), "al");
        o.on_key(
            &KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
            &crate::app::overlays::input::queue(&ctx),
        );
        assert!(
            !o.is_typing() && o.is_filtering(),
            "Enter 退输入、词保留过滤"
        );
        assert!(
            matches!(
                o.on_action(
                    Action::BackOrClearSearch,
                    &crate::app::overlays::input::queue(&ctx)
                ),
                Some(OverlayResponse::Consumed)
            ),
            "过滤态 back 清词(不关浮层)"
        );
        assert!(!o.is_filtering(), "词已清");
        Ok(())
    }

    /// 无过滤时 back 关闭浮层(与既有行为一致,不被 `/` 改道)。
    #[test]
    fn back_closes_when_not_filtering() -> color_eyre::Result<()> {
        let ctx = ctx_with_queue(3, None)?;
        let mut o = QueueOverlay::new(0);
        assert!(matches!(
            o.on_action(
                Action::BackOrClearSearch,
                &crate::app::overlays::input::queue(&ctx)
            ),
            Some(OverlayResponse::Do(OverlayAction::CloseTop))
        ));
        Ok(())
    }

    /// 拼音首字母过滤:输入 `cry` 命中「春日影」,证明复用了 fuzzy 的拼音段。
    #[test]
    fn pinyin_initials_filter_hits() -> color_eyre::Result<()> {
        let mut ctx = AppState::test_default()?;
        ctx.models.queue.songs = named(&["春日影", "MyGO"]);
        let mut o = QueueOverlay::new(0);
        o.search.set_query("cry");
        assert_eq!(
            o.visible(&crate::app::overlays::input::queue(&ctx))
                .iter()
                .collect::<Vec<_>>(),
            vec![0],
            "cry 命中春日影(首字母),MyGO 落选"
        );
        Ok(())
    }

    /// 按**别名**命中:该曲进过滤视图,且命中下标落在别名段(会被高亮),歌名段无命中。
    /// 回归——别名参与打分却漏高亮的 bug。
    #[test]
    fn alias_match_produces_alias_hits() -> color_eyre::Result<()> {
        let mut ctx = AppState::test_default()?;
        // aliased_song:名「迷星叫」/ 别名「Mayoiuta」。"mayo" 只命中别名。
        ctx.models.queue.songs = vec![mineral_test::aliased_song(), mineral_test::song("other")];
        let mut o = QueueOverlay::new(0);
        o.search.set_query("mayo");
        assert_eq!(
            o.visible(&crate::app::overlays::input::queue(&ctx))
                .iter()
                .collect::<Vec<_>>(),
            vec![0],
            "按别名命中,该曲进视图"
        );
        let s = ctx
            .models
            .queue
            .songs
            .first()
            .ok_or_else(|| color_eyre::eyre::eyre!("队列首项应在"))?;
        let hits = o.row_hits(s);
        assert!(!hits.alias.is_empty(), "别名段命中非空(会被高亮)");
        assert!(hits.name.is_empty(), "命中来自别名,歌名段无命中");
        Ok(())
    }

    /// 跳回在播:在播歌被过滤保留时,光标落到它在**过滤视图**中的位置(非队列真实位)。
    #[test]
    fn jump_to_current_maps_into_filtered_view() -> color_eyre::Result<()> {
        let mut ctx = AppState::test_default()?;
        ctx.models.queue.songs = named(&["alpha", "beta", "gamma", "alba"]);
        // 在播 alba(真实下标 3)。queue_current_index 以 playback.track 为准,须同设。
        ctx.models.playback.track = ctx.models.queue.songs.get(3).cloned();
        ctx.models.queue.cursor = mineral_protocol::PlayCursor::InQueue(3);
        let mut o = QueueOverlay::new(0);
        o.search.set_query("al");
        let visible = o.visible(&crate::app::overlays::input::queue(&ctx));
        let want = visible
            .iter()
            .position(|r| r == 3)
            .ok_or_else(|| color_eyre::eyre::eyre!("alba 应在过滤视图内"))?;
        o.on_action(
            Action::JumpToCurrent,
            &crate::app::overlays::input::queue(&ctx),
        );
        assert_eq!(o.cursor(), want, "光标落到在播歌在过滤视图中的位置");
        Ok(())
    }
}
