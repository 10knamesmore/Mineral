//! 本地模糊过滤搜索域:查询串 / 输入态 + matcher、预处理缓存、深度搜索缓存。
//!
//! 文本预处理可跨查询复用；匹配分用于筛选，高亮下标按显示需求生成。

use std::cell::RefCell;
use std::cmp::Reverse;
use std::sync::Arc;

use mineral_model::Song;
use rustc_hash::FxHashMap;

use crate::runtime::deep_search::DeepSearchCache;
use crate::runtime::filter::{FuzzyMatcher, Match, MatchableText, RowOrder};
use crate::runtime::line_input::{InputRequest, LineInput};

/// 搜索状态([`AppState`](crate::runtime::state::AppState) 的本地模糊搜索域)。
pub struct SearchState {
    /// 搜索关键字 + 文本光标(通用 [`LineInput`]:`/` 框逐字符编辑、左右移光标)。
    input: LineInput,

    /// 是否处于搜索输入态(`/` 触发,Enter / Esc 退出)。
    pub typing: bool,

    /// 本地搜索的模糊匹配器(fzf 风格子序列 + 中文拼音/首字母联合)。
    /// `&self` 路径下要复用 buffer，因此包 `RefCell`；缓存变化不影响匹配结果。
    pub matcher: RefCell<FuzzyMatcher>,

    /// 文本 → 预处理 [`MatchableText`] 的缓存。键是原始文本(歌名 / 艺人名 / 专辑名 /
    /// 歌单名),session 内长留;规模(每条 ~几百字节,总量上限 ≈ 已加载曲目数 × 3)
    /// 远低于其它 cache。换源 / 重启自然清掉。
    pub matchable_cache: RefCell<FxHashMap<String, Arc<MatchableText>>>,

    /// 深度搜索的集合级结果；列表更新时匹配，绘制只读。
    pub deep_cache: RefCell<DeepSearchCache>,
}

impl SearchState {
    /// 构造空搜索态(无查询、非输入态、缓存全空)。
    pub(crate) fn new() -> Self {
        Self {
            input: LineInput::new(),
            typing: false,
            matcher: RefCell::new(FuzzyMatcher::new()),
            matchable_cache: RefCell::new(FxHashMap::default()),
            deep_cache: RefCell::new(DeepSearchCache::default()),
        }
    }

    /// 搜索词、文本光标和输入模式会改变显示，匹配器缓存不会。
    pub(crate) fn dependencies(&self, inputs: &mut crate::render::memo::Dependencies<'_>) {
        let (before, after) = self.query_split();
        inputs.borrowed(before);
        inputs.borrowed(after);
        inputs.observe(&self.typing);
    }

    /// 当前搜索词(只读)。
    pub fn query(&self) -> &str {
        self.input.text()
    }

    /// 搜索词以光标为界切两段 `(光标前, 光标后)`(badge 渲染光标块用)。
    pub fn query_split(&self) -> (&str, &str) {
        self.input.split()
    }

    /// 应用一次文本编辑意图(`/` 框路由按键到此);返回文本是否变了。
    pub fn edit(&mut self, req: InputRequest) -> bool {
        self.input.apply(req)
    }

    /// 清空查询与文本光标；输入态由调用方控制。
    pub fn clear(&mut self) {
        self.input.clear();
    }

    pub(crate) fn insert_text(&mut self, text: &str) {
        self.input.insert_text(text);
    }

    /// 测试构造:一次性灌入整段搜索词、光标落词尾。
    #[cfg(test)]
    pub fn set_query(&mut self, q: impl Into<String>) {
        self.input.set_text(q);
    }

    /// 把当前 `query` 同步给内部 matcher。空 query 也会被推下去,使 matcher 失活。
    /// 同 query 重复调用是无开销 no-op(matcher 内部判等)。
    pub fn sync_query(&self) {
        self.matcher.borrow_mut().set_query(self.input.text());
    }

    /// 对单段文本跑一次匹配,返回 score + 已映射回原文 char 下标的 `hits`。
    ///
    /// 空 query / 不命中都返回 `None`。仅为需要显示的文本求高亮下标。
    pub fn match_for(&self, text: &str) -> Option<Match> {
        if self.input.is_empty() {
            return None;
        }
        self.sync_query();
        let mt = self.matchable_for(text);
        self.matcher.borrow_mut().score(&mt)
    }

    /// 按最高字段分稳定排序，重复曲目保留各自的原始位置。
    pub(crate) fn song_order<'a>(
        &self,
        songs: impl ExactSizeIterator<Item = &'a Song>,
    ) -> RowOrder {
        if self.query().is_empty() {
            return RowOrder::All(songs.len());
        }
        let mut scored = songs
            .enumerate()
            .filter_map(|(index, song)| self.song_score(song).map(|score| (score, index)))
            .collect::<Vec<_>>();
        scored.sort_by_key(|&(score, _)| Reverse(score));
        RowOrder::Ranked(scored.into_iter().map(|(_, index)| index).collect())
    }

    /// 歌名、别名、任一艺人或专辑名的最高匹配分；各字段独立匹配。
    fn song_score(&self, song: &Song) -> Option<u32> {
        let name = self.score_for(&song.name);
        let alias = song.alias.as_deref().and_then(|text| self.score_for(text));
        let artist = song
            .artists
            .iter()
            .filter_map(|artist| self.score_for(&artist.name))
            .max();
        let album = song
            .album
            .as_ref()
            .and_then(|album| self.score_for(&album.name));
        name.into_iter()
            .chain(alias)
            .chain(artist)
            .chain(album)
            .max()
    }

    /// 批量筛选时只计算分数，不做高亮下标的反向映射。
    pub(crate) fn score_for(&self, text: &str) -> Option<u32> {
        if self.input.is_empty() {
            return None;
        }
        self.sync_query();
        let text = self.matchable_for(text);
        self.matcher.borrow_mut().score_only(&text)
    }

    /// 拿 / 构造 一份预处理过的 `MatchableText`。首次见到的文本会算一次拼音。
    fn matchable_for(&self, text: &str) -> Arc<MatchableText> {
        if let Some(mt) = self.matchable_cache.borrow().get(text) {
            return Arc::clone(mt);
        }
        let mt = MatchableText::new(text);
        self.matchable_cache
            .borrow_mut()
            .insert(text.to_owned(), Arc::clone(&mt));
        mt
    }
}
