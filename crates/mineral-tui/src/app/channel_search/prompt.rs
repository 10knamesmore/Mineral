//! 搜索词编辑、来源与类型选择。Enter 显式重搜，切类型时保留其他类型的结果。

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::runtime::line_input::InputRequest;

use super::{PromptSegment, SearchCtx, SearchEffect, SearchFocus, SearchPage};

impl SearchPage {
    pub(super) fn handle_search_prompt_key(
        &mut self,
        key: &KeyEvent,
        ctx: SearchCtx<'_>,
    ) -> SearchEffect {
        match key.code {
            KeyCode::Esc if self.seg_open() => self.close_seg(),
            KeyCode::Esc => self.active.toggle(),
            KeyCode::Tab => self.set_focus(self.last_panel),
            KeyCode::Char(_) if key.modifiers.contains(KeyModifiers::CONTROL) => {}
            _ => match self.prompt_seg() {
                PromptSegment::Query => return self.edit_query(key.code, ctx),
                segment => return self.choose_chip(segment, key.code, ctx),
            },
        }
        SearchEffect::None
    }

    fn edit_query(&mut self, key: KeyCode, ctx: SearchCtx<'_>) -> SearchEffect {
        let request = match key {
            KeyCode::Enter => {
                if let Some(session) = self.current_mut().filter(|s| !s.query().is_empty()) {
                    session.clear_results();
                    self.set_focus(SearchFocus::Results);
                    return SearchEffect::Read(0);
                }
                return SearchEffect::None;
            }
            KeyCode::Left if self.current().is_none_or(|s| s.query_split().0.is_empty()) => {
                self.focus_chip(PromptSegment::Kind, ctx);
                return SearchEffect::None;
            }
            KeyCode::Left => InputRequest::Left,
            KeyCode::Right => InputRequest::Right,
            KeyCode::Home => InputRequest::Home,
            KeyCode::End => InputRequest::End,
            KeyCode::Backspace => InputRequest::DeletePrev,
            KeyCode::Char(c) => InputRequest::Insert(c),
            _ => return SearchEffect::None,
        };
        if let Some(session) = self.current_mut() {
            session.edit(request);
        }
        SearchEffect::None
    }

    fn choose_chip(
        &mut self,
        segment: PromptSegment,
        key: KeyCode,
        ctx: SearchCtx<'_>,
    ) -> SearchEffect {
        let sel = self.seg_sel();
        match key {
            KeyCode::Up => self.set_seg_sel(sel.saturating_sub(1)),
            KeyCode::Down => {
                let len = match segment {
                    PromptSegment::Source => self.source_options(ctx.caps).len(),
                    PromptSegment::Kind => self.kind_options(ctx.caps).len(),
                    PromptSegment::Query => return SearchEffect::None,
                };
                self.set_seg_sel(sel.saturating_add(1).min(len.saturating_sub(1)));
            }
            KeyCode::Left if segment == PromptSegment::Kind => {
                self.focus_chip(PromptSegment::Source, ctx);
            }
            KeyCode::Right if segment == PromptSegment::Source => {
                self.focus_chip(PromptSegment::Kind, ctx);
            }
            KeyCode::Right => {
                self.set_prompt_seg(PromptSegment::Query, 0);
                if let Some(session) = self.current_mut() {
                    session.edit(InputRequest::Home);
                }
            }
            KeyCode::Enter if !self.seg_open() => self.focus_chip(segment, ctx),
            KeyCode::Enter => {
                self.close_seg();
                match segment {
                    PromptSegment::Source => {
                        if let Some(&source) = self.source_options(ctx.caps).get(sel) {
                            self.switch_source(source, ctx.caps);
                        }
                    }
                    PromptSegment::Kind => {
                        if let Some(&kind) = self.kind_options(ctx.caps).get(sel)
                            && self.select_kind(kind)
                        {
                            return SearchEffect::Read(0);
                        }
                    }
                    PromptSegment::Query => {}
                }
            }
            _ => {}
        }
        SearchEffect::None
    }

    /// 每次展开从当前选择开始；配置热更新移除当前项时从首行开始。
    fn focus_chip(&mut self, segment: PromptSegment, ctx: SearchCtx<'_>) {
        let index = match segment {
            PromptSegment::Source => self
                .source_options(ctx.caps)
                .iter()
                .position(|&source| Some(source) == self.source),
            PromptSegment::Kind => {
                let current = self.current().map(|s| s.kind);
                self.kind_options(ctx.caps)
                    .iter()
                    .position(|&kind| Some(kind) == current)
            }
            PromptSegment::Query => return,
        };
        self.set_prompt_seg(segment, index.unwrap_or_default());
    }
}
