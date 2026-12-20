//! 队列:按 [`mineral_protocol::PlayMode`] 的导航推进,以及结构编辑(删除 / 重排 / 撤销)。

mod edit;
mod entry;
mod nav;

pub(crate) use edit::{apply, apply_order};
pub(crate) use entry::{Entry, Queue, entries, position, songs};
pub(crate) use nav::{
    QUEUE_CAP, advance_next, advance_prev, append, apply_play_mode, enter_shuffle, insert_next,
    next_in_queue, next_index,
};
#[cfg(test)]
pub(crate) use nav::{exit_shuffle, prev_index};
