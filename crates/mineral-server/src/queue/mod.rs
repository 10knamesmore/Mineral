//! 队列:按 [`mineral_protocol::PlayMode`] 的导航推进,以及结构编辑(删除 / 重排 / 撤销)。

mod edit;
mod nav;

use std::sync::Arc;

use mineral_model::Song;
use mineral_stats::QueueContext;
use parking_lot::Mutex;

pub(crate) use edit::{apply, apply_order};
pub(crate) use nav::{
    QUEUE_CAP, advance_next, advance_prev, append, apply_play_mode, enter_shuffle, insert_next,
    next_in_queue, next_index,
};
#[cfg(test)]
pub(crate) use nav::{exit_shuffle, prev_index};

/// 每次入队分配一个独立条目。播放顺序、洗牌原序和撤销快照共享同一个 Arc，
/// 因此重排和撤销都不会让已消费的插播来源重新生效。
#[derive(Debug)]
pub(crate) struct Entry {
    pub(crate) song: Song,
    inserted_from: Mutex<Option<Arc<QueueContext>>>,
}

pub(crate) type Queue = Vec<Arc<Entry>>;

impl Entry {
    pub(crate) fn new(song: Song, inserted_from: Option<Arc<QueueContext>>) -> Arc<Self> {
        Arc::new(Self {
            song,
            inserted_from: Mutex::new(inserted_from),
        })
    }

    pub(crate) fn duplicate(&self) -> Arc<Self> {
        Self::new(self.song.clone(), self.inserted_from.lock().clone())
    }

    pub(crate) fn take_context(&self) -> Option<Arc<QueueContext>> {
        self.inserted_from.lock().take()
    }
}

pub(crate) fn entries(songs: impl IntoIterator<Item = Song>) -> Queue {
    songs
        .into_iter()
        .map(|song| Entry::new(song, None))
        .collect()
}

pub(crate) fn songs(queue: &[Arc<Entry>]) -> Vec<Song> {
    queue.iter().map(|entry| entry.song.clone()).collect()
}

pub(crate) fn position(queue: &[Arc<Entry>], target: &Arc<Entry>) -> Option<usize> {
    queue.iter().position(|entry| Arc::ptr_eq(entry, target))
}
