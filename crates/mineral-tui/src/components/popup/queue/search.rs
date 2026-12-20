//! queue 浮层的 `/` 模糊过滤:显示层重排 + 命中高亮 + 输入态键处理。
//!
//! 过滤只动**显示**([`QueueOverlay::visible`] 给出按匹配分降序的队列真实下标),
//! 底层播放队列不发任何编辑。输入态键处理与浏览页 `/` 同构:Enter 保留词退输入、
//! Esc 清词退出、改词定位最相关行，清空时保留选中位置并展开完整队列。

use super::QueueInput;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use mineral_model::Song;
use ratatui::style::Style;
use ratatui::text::Span;

use super::footer::position_label;
use super::overlay::QueueOverlay;
use super::row::RowHits;
use crate::components::popup::component::OverlayResponse;
use crate::render::cursor::cursor_spans;
use crate::render::theme::Theme;
use crate::runtime::filter::RowOrder;
use crate::runtime::line_input::InputRequest;

impl QueueOverlay {
    /// 当前过滤词是否非空(过滤生效中)。
    pub(super) fn is_filtering(&self) -> bool {
        !self.search.query().is_empty()
    }

    /// 是否处于 `/` 输入态(逐字改词)。
    pub(super) fn is_typing(&self) -> bool {
        self.search.typing
    }

    /// 编辑查询或替换队列后首次读取时重建，后续读取共享队列真实下标。
    pub(super) fn visible(&self, ctx: &QueueInput<'_>) -> RowOrder {
        self.order.get_or_init(|| {
            let order = self.search.song_order(ctx.queue.iter());
            mineral_log::debug!(target: "filter", tracks = ctx.queue.len(), matches = order.len(), "rebuilt queue filter");
            order
        }).clone()
    }

    /// 过滤视图当前光标对应的**队列真实下标**;空视图 → `None`。
    ///
    /// 脚本 ctx / cursor 记忆据此取选中歌——不能用过滤视图位(重排后会错指)。
    pub(crate) fn raw_cursor(&self, ctx: &QueueInput<'_>) -> Option<usize> {
        self.visible(ctx).get(self.list.sel())
    }

    /// 进入 `/` 输入态；已有过滤先展开回完整队列，第一处改词再定位到首个命中。
    pub(super) fn begin_search(&mut self, ctx: &QueueInput<'_>) {
        self.clear_filter(ctx);
        self.search.typing = true;
        self.last_sel_change = Instant::now();
    }

    /// 清除过滤时保留具体队列位置与屏幕行，并展开回完整队列。
    pub(super) fn clear_filter(&mut self, ctx: &QueueInput<'_>) {
        self.search.typing = false;
        if !self.is_filtering() {
            return;
        }
        let selected = self.raw_cursor(ctx);
        let screen_row = self.list.sel().saturating_sub(self.list.scroll_target());
        self.search.clear();
        self.order.take();
        self.last_sel_change = Instant::now();
        if let Some(raw) = selected {
            self.list.place(raw, screen_row);
            self.expansion.start(
                (0..ctx.queue.len()).map(|index| (index, index)),
                raw,
                ctx.list_glide_ticks(),
            );
        } else {
            self.list.place(0, 0);
            self.expansion.invalidate();
        }
        mineral_log::debug!(target: "tui", ?selected, screen_row, "clear queue filter preserving occurrence");
    }

    /// `/` 输入态按键：改词定位首个命中，清空时保留选中位置。
    /// 输入态吞掉一切键(含空格),不半穿透给全局播放控制。
    ///
    /// 带 CONTROL 的字符键一律吞掉——否则 `<C-d>` 族滚动键会把裸字符塞进 query。
    pub(super) fn on_search_key(
        &mut self,
        key: &KeyEvent,
        ctx: &QueueInput<'_>,
    ) -> OverlayResponse {
        match key.code {
            KeyCode::Esc => self.clear_filter(ctx),
            KeyCode::Enter => self.search.typing = false,
            KeyCode::Backspace => {
                if self.search.query().is_empty() {
                    self.search.typing = false;
                } else if self.search.query().chars().count() == 1
                    && !self.search.query_split().0.is_empty()
                {
                    self.clear_filter(ctx);
                    self.search.typing = true;
                } else if self.search.edit(InputRequest::DeletePrev) {
                    self.query_changed();
                }
            }
            KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::CONTROL) => {}
            KeyCode::Char(c) => {
                self.search.edit(InputRequest::Insert(c));
                self.query_changed();
            }
            KeyCode::Left => {
                self.search.edit(InputRequest::Left);
            }
            KeyCode::Right => {
                self.search.edit(InputRequest::Right);
            }
            KeyCode::Home => {
                self.search.edit(InputRequest::Home);
            }
            KeyCode::End => {
                self.search.edit(InputRequest::End);
            }
            _ => {}
        }
        OverlayResponse::Consumed
    }

    fn query_changed(&mut self) {
        self.order.take();
        self.list.place(0, 0);
        self.last_sel_change = Instant::now();
    }

    pub(crate) fn paste_filter(&mut self, text: &str) {
        if self.is_typing() {
            self.expansion.interrupt();
            self.search.insert_text(text);
            self.query_changed();
        }
    }

    /// 顶栏标题里的 `/query` 输入片段(输入态额外画反色文本光标);无过滤 → 空。
    /// 与浏览页顶栏 ` playlists /query` 同位——输入框在上,不在底栏。
    pub(super) fn search_input(&self, theme: &Theme) -> Vec<Span<'static>> {
        if !self.is_typing() && !self.is_filtering() {
            return Vec::new();
        }
        let accent = Style::new().fg(theme.peach);
        if self.is_typing() {
            let (before, after) = self.search.query_split();
            cursor_spans(format!("/{before}"), after, accent)
        } else {
            vec![Span::styled(format!("/{}", self.search.query()), accent)]
        }
    }

    /// 底栏左下位置标签:过滤态给 `命中位 / 命中数`(告诉你在第几个命中、共几个),
    /// 否则 `n / total`。
    pub(super) fn position_bottom(&self, ctx: &QueueInput<'_>) -> String {
        if !self.is_filtering() {
            return position_label(self.list.sel(), ctx);
        }
        let matches = self.visible(ctx).len();
        let at = if matches == 0 {
            0
        } else {
            self.list.sel().saturating_add(1).min(matches)
        };
        format!(" {at} / {matches} ")
    }

    /// 一行各文本列的命中下标(渲染高亮用);无过滤词 → 全空(`highlight_indices` 退化原样)。
    /// 每列独立匹配(与打分同口径),故别名命中也能高亮,不因它是后缀而漏掉。
    pub(super) fn row_hits(&self, song: &Song) -> RowHits {
        if !self.is_filtering() {
            return RowHits::default();
        }
        RowHits {
            name: self.field_hits(&song.name),
            alias: song
                .alias
                .as_deref()
                .map(|a| self.field_hits(a))
                .unwrap_or_default(),
            artist: song
                .artists
                .first()
                .map(|a| self.field_hits(&a.name))
                .unwrap_or_default(),
            album: song
                .album
                .as_ref()
                .map(|a| self.field_hits(&a.name))
                .unwrap_or_default(),
        }
    }

    /// 单个字段对当前过滤词的命中 char 下标(已映射回原文);不命中 / 空词 → 空。
    fn field_hits(&self, text: &str) -> smallvec::SmallVec<[u32; 8]> {
        self.search
            .match_for(text)
            .map(|m| m.hits)
            .unwrap_or_default()
    }
}
