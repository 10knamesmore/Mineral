//! 单个 source 的搜索词编辑、在飞标记与按 kind 保存的分页结果。

use mineral_channel_core::ChannelCaps;
use mineral_client::operation::SubmitError;
use mineral_common::revision::Revision;
use mineral_model::{SearchKind, SourceKind};
use mineral_protocol::{
    AdvanceSubscription, SubscriptionDemand, SubscriptionId, SubscriptionTopic,
};
use mineral_task::{Priority, SearchPayload};
use rustc_hash::FxHashMap;

use crate::runtime::backend::Backend;
use crate::runtime::line_input::{InputRequest, LineInput};
use crate::runtime::state::LibraryData;

use super::KindResults;

/// 搜索会话持有的订阅；编辑搜索词后仍保留身份，直到退订提交成功。
struct SearchSubscription {
    /// 当前连接中的订阅身份。
    id: SubscriptionId,

    /// 退订使用原查询，即使用户已编辑搜索词。
    topic: SubscriptionTopic,

    /// 结果已过期或读完，等待释放订阅。
    release_requested: bool,
}

/// 单个 source 的搜索会话：当前 kind + 输入词（source 级共享）+ per-kind 结果桶。
///
/// 切 source 切的是整个会话（各 source 独立、切回恢复）；`query` 改变作废本会话全部 kind 桶
/// （旧词的结果整体过期），切 kind 只换当前桶、其余桶保留（同词切回不重搜）。
pub struct SearchSession {
    /// 每种搜索各自保留来源流，切换类型不重新请求已有结果。
    subscriptions: FxHashMap<SearchKind, SearchSubscription>,

    /// 当前选中的 kind（kind chip 下拉切换；每 source 记住自己的选择）。
    pub kind: SearchKind,

    /// token prompt 输入词 + 文本光标（通用 [`LineInput`]；随会话走，切 source 切回各自保留）。
    input: LineInput,

    /// 未提交的类型没有条目；None 等待首批，Some 包括已返回的空列表。
    by_kind: FxHashMap<SearchKind, Option<KindResults>>,

    /// 结果内容发生变化时推进，重新提交同一搜索词也沿用这一序列。
    pub(super) revision: Revision,
}

impl SearchSession {
    pub(super) fn release_subscriptions(&mut self, client: &dyn Backend) {
        self.subscriptions
            .retain(|_, sub| !sub.release_requested || client.unsubscribe(&sub.topic).is_err());
    }

    /// 首批替换订阅，续批和重试沿用原订阅。只有推进命令已入队才等待该批回包。
    pub(super) fn request(
        &mut self,
        client: &dyn Backend,
        source: SourceKind,
        batch: u64,
    ) -> Result<(), SubmitError> {
        let kind = self.kind;
        if let Some(sub) = self.subscriptions.get(&kind)
            && (batch == 0 || sub.release_requested)
        {
            client.unsubscribe(&sub.topic)?;
            self.subscriptions.remove(&kind);
        }
        let subscription = match self.subscriptions.get(&kind) {
            Some(sub) => sub.id,
            None => {
                let topic = SubscriptionTopic::Search {
                    source,
                    kind,
                    query: self.query().to_owned(),
                };
                let id = client.subscribe(topic.clone())?;
                self.subscriptions.insert(
                    kind,
                    SearchSubscription {
                        id,
                        topic,
                        release_requested: false,
                    },
                );
                id
            }
        };
        client.advance(AdvanceSubscription {
            subscription,
            demand: SubscriptionDemand::Next,
            priority: Priority::User,
        })?;
        self.batch_requested(kind, batch);
        Ok(())
    }

    /// 新会话：给定默认 kind、空输入、无结果桶。
    pub(super) fn new(kind: SearchKind) -> Self {
        Self {
            subscriptions: FxHashMap::default(),
            kind,
            input: LineInput::new(),
            by_kind: FxHashMap::default(),
            revision: Revision::default(),
        }
    }

    /// 标记某 kind 首页搜索在飞（提交时置位）。
    pub(super) fn mark_in_flight(&mut self, kind: SearchKind) {
        self.by_kind.insert(kind, None);
    }

    /// 某 kind 是否首页搜索在飞（渲染层据此区分 loading↔empty）。
    pub(crate) fn is_loading(&self, kind: SearchKind) -> bool {
        matches!(self.by_kind.get(&kind), Some(None))
    }

    /// 当前 kind 的结果桶（只读）；未搜该 kind 为 `None`。
    pub fn kind_results(&self) -> Option<&KindResults> {
        self.by_kind.get(&self.kind)?.as_ref()
    }

    /// 当前 kind 的结果桶（可变）。
    pub fn kind_results_mut(&mut self) -> Option<&mut KindResults> {
        self.by_kind.get_mut(&self.kind)?.as_mut()
    }

    /// 遍历本会话保留的结果桶，供详情回包更新非当前 kind 的帧。
    pub(super) fn retained_results_mut(&mut self) -> impl Iterator<Item = &mut KindResults> {
        self.by_kind.values_mut().flatten()
    }

    /// 切当前 kind（不动其它桶，同词切回复用）。
    pub fn set_kind(&mut self, kind: SearchKind) {
        self.kind = kind;
    }

    /// 当前输入词（只读）。
    pub fn query(&self) -> &str {
        self.input.text()
    }

    /// 预填搜索词并把光标放在词尾。
    #[cfg(test)]
    pub fn set_query(&mut self, q: impl Into<String>) {
        self.input.set_text(q);
        self.clear_results();
    }

    /// 仅文本变化时作废所有类型的结果；移动光标保留在途请求。
    pub(super) fn edit(&mut self, request: InputRequest) -> bool {
        let changed = self.input.apply(request);
        if changed {
            self.clear_results();
        }
        changed
    }

    /// query 以光标为界切两段 `(光标前, 光标后)`（渲染光标块用；光标恒落 char 边界）。
    pub fn query_split(&self) -> (&str, &str) {
        self.input.split()
    }

    /// 编辑搜索词或显式重新提交时，作废全部 kind 的结果与加载状态。
    /// 新请求由提交入口重新标记；只编辑未提交时保持未搜索状态。
    pub fn clear_results(&mut self) {
        self.by_kind.clear();
        for subscription in self.subscriptions.values_mut() {
            subscription.release_requested = true;
        }
    }

    /// 首批新建桶，后续仅追加该桶正在等待的批次；返回是否接收。
    ///
    /// # Params:
    ///   - `kind`: 事件自带的 kind（决定存哪个桶）
    ///   - `payload`: 结果载荷
    ///   - `batch`: 本次搜索中从零开始的批次序号
    ///   - `complete`: 来源是否已经读完
    pub fn apply_page(
        &mut self,
        kind: SearchKind,
        payload: SearchPayload,
        batch: u64,
        complete: bool,
    ) -> bool {
        if self
            .subscriptions
            .get(&kind)
            .is_some_and(|subscription| subscription.release_requested)
        {
            return false;
        }
        let accepted = if batch == 0 {
            self.by_kind
                .insert(kind, Some(KindResults::first_page(payload, complete)));
            true
        } else {
            self.by_kind
                .get_mut(&kind)
                .and_then(Option::as_mut)
                .is_some_and(|bucket| bucket.append_page(payload, batch, complete))
        };
        if !accepted {
            return false;
        }
        self.revision = self.revision.next();
        if complete && let Some(subscription) = self.subscriptions.get_mut(&kind) {
            subscription.release_requested = true;
        }
        true
    }

    /// 发送成功后才进入等待结果状态。
    pub(crate) fn batch_requested(&mut self, kind: SearchKind, batch: u64) {
        if batch == 0 {
            self.mark_in_flight(kind);
        } else if let Some(Some(bucket)) = self.by_kind.get_mut(&kind) {
            bucket.batch_requested(batch);
        }
    }

    /// 释放对应 kind 的失败续页；首页失败保留现有 loading 与手动重新提交行为。
    pub(crate) fn fail_page(&mut self, kind: SearchKind, batch: u64) {
        if let Some(Some(bucket)) = self.by_kind.get_mut(&kind) {
            bucket.fail_page(batch);
        }
    }

    pub(super) fn initialize_detail(
        &mut self,
        kind: SearchKind,
        caps: Option<&ChannelCaps>,
        library: &LibraryData,
    ) {
        if let Some(Some(bucket)) = self.by_kind.get_mut(&kind) {
            if let Some(caps) = caps {
                bucket.apply_sections(caps.artist_sections().clone());
            }
            bucket.locate_cached_song(library);
        }
    }
}

#[cfg(test)]
mod tests {
    use mineral_model::SearchKind;
    use mineral_task::SearchPayload;

    use crate::test_support::endserenading;

    use super::{InputRequest, SearchSession};

    /// 一批五首歌曲。
    fn full_page() -> SearchPayload {
        SearchPayload::Songs(endserenading(5))
    }

    /// 改 query 作废全部 kind 桶（旧词结果整体过期）。
    #[test]
    fn query_change_drops_buckets() {
        let mut s = SearchSession::new(SearchKind::Song);
        s.apply_page(SearchKind::Song, full_page(), 0, false);
        assert!(s.kind_results().is_some(), "搜后有桶");
        s.edit(InputRequest::Insert('x'));
        assert!(s.kind_results().is_none(), "改 query 作废桶");
    }

    /// 光标操作和词首退格不改变文本，不能取消已提交搜索的加载状态。
    #[test]
    fn cursor_moves_and_empty_backspace_keep_pending_search() {
        let mut s = SearchSession::new(SearchKind::Song);
        s.set_query("query");
        s.mark_in_flight(SearchKind::Song);
        s.edit(InputRequest::Left);
        s.edit(InputRequest::Right);
        s.edit(InputRequest::Home);
        assert!(!s.edit(InputRequest::DeletePrev));
        s.edit(InputRequest::End);
        assert_eq!(s.query(), "query");
        assert!(
            s.is_loading(SearchKind::Song),
            "未改文本时保留已提交请求的加载状态"
        );
    }
}
