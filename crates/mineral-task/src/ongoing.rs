//! 按执行 ID 跟踪所有任务，按业务参数共享普通提交的完成句柄。

use std::sync::Arc;

use parking_lot::Mutex;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::handle::{TaskHandle, shared_done};
use crate::id::{IdAllocator, Priority, TaskId};
use crate::kind::{ChannelFetchKindTag, TaskKind};
use crate::outcome::TaskOutcome;

/// 调度器中排队和执行中的任务统计。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    /// 所有任务的总数。
    pub running: usize,

    /// 各类来源读取任务的数量，不含歌单写入。
    pub by_kind: FxHashMap<ChannelFetchKindTag, usize>,
}

/// 排队和执行中的任务。
#[derive(Default)]
pub(crate) struct Ongoing {
    inner: Mutex<Inner>,

    ids: IdAllocator,
}

#[derive(Default)]
struct Inner {
    /// 所有排队和执行中的任务，包括由订阅独立推进的读取。
    tasks: FxHashMap<TaskId, TaskMeta>,

    /// 通过 `Scheduler::submit` 登记、可供后续相同请求复用的任务。
    shared: FxHashMap<Arc<TaskKind>, SharedTask>,
}

/// 两个索引共用一份任务参数，避免复制歌单写入的整组歌曲 ID。
struct TaskMeta {
    kind: Arc<TaskKind>,

    cancel: CancellationToken,
}

struct SharedTask {
    id: TaskId,

    priority: Priority,

    handle: TaskHandle,
}

impl Inner {
    /// 订阅和普通提交可能具有相同参数，只有登记共享句柄的执行才能摘除它。
    fn remove(&mut self, id: TaskId) -> Option<TaskMeta> {
        let task = self.tasks.remove(&id)?;
        if self
            .shared
            .get(&task.kind)
            .is_some_and(|entry| entry.id == id)
        {
            self.shared.remove(&task.kind);
        }
        Some(task)
    }
}

/// 只有新任务需要派发给 worker。
pub(crate) enum Bind {
    /// 同一任务已有执行者。
    Shared(TaskHandle),

    /// 新登记的任务。
    Fresh {
        /// 本次执行的 ID。
        id: TaskId,

        /// 提交方等待任务终态的句柄。
        handle: TaskHandle,

        /// worker 持有的取消令牌。
        cancel: CancellationToken,

        /// worker 上报终态的发送端。
        done_tx: oneshot::Sender<TaskOutcome>,
    },
}

impl Ongoing {
    /// 各订阅独立推进自己的流，只登记取消令牌和计数。
    pub fn track(&self, kind: TaskKind) -> (TaskId, CancellationToken) {
        let id = self.ids.next();
        let cancel = CancellationToken::new();
        self.inner.lock().tasks.insert(
            id,
            TaskMeta {
                kind: Arc::new(kind),
                cancel: cancel.clone(),
            },
        );
        (id, cancel)
    }

    /// 相同任务复用完成句柄；优先级提高时取消旧执行，按新优先级重新排队。
    pub fn bind(&self, kind: &TaskKind, priority: Priority) -> Bind {
        let mut inner = self.inner.lock();
        if let Some(shared) = inner.shared.get(kind) {
            if priority <= shared.priority {
                return Bind::Shared(shared.handle.clone());
            }
            let id = shared.id;
            mineral_log::info!(
                target: "scheduler",
                task_id = ?id,
                old_priority = ?shared.priority,
                new_priority = ?priority,
                "escalate task priority"
            );
            if let Some(previous) = inner.remove(id) {
                previous.cancel.cancel();
            }
        }

        let kind = Arc::new(kind.clone());
        let id = self.ids.next();
        let cancel = CancellationToken::new();
        let (done_tx, done_rx) = oneshot::channel();
        let handle = TaskHandle {
            done: shared_done(done_rx),
        };
        inner.tasks.insert(
            id,
            TaskMeta {
                kind: Arc::clone(&kind),
                cancel: cancel.clone(),
            },
        );
        inner.shared.insert(
            kind,
            SharedTask {
                id,
                priority,
                handle: handle.clone(),
            },
        );
        Bind::Fresh {
            id,
            handle,
            cancel,
            done_tx,
        }
    }

    /// worker 完成任务后释放登记。
    pub fn remove(&self, id: TaskId) {
        if self.inner.lock().remove(id).is_some() {
            mineral_log::debug!(target: "scheduler", task_id = ?id, "task removed");
        }
    }

    /// 批量取消满足谓词的任务。
    pub fn cancel_where(&self, pred: &(dyn Fn(&TaskKind) -> bool + Send + Sync)) {
        let inner = self.inner.lock();
        for task in inner.tasks.values() {
            if pred(&task.kind) {
                task.cancel.cancel();
            }
        }
    }

    /// 刷新时立即释放登记，使下一次读取拿到新的完成句柄。
    pub fn invalidate(&self, pred: impl Fn(&TaskKind) -> bool) {
        let mut inner = self.inner.lock();
        let ids = inner
            .tasks
            .iter()
            .filter_map(|(id, task)| pred(&task.kind).then_some(*id))
            .collect::<Vec<_>>();
        for id in ids {
            if let Some(task) = inner.remove(id) {
                task.cancel.cancel();
            }
        }
    }

    /// 统计已登记且尚未结束的任务。
    pub fn snapshot(&self) -> Snapshot {
        let inner = self.inner.lock();
        let mut by_kind = FxHashMap::default();
        for task in inner.tasks.values() {
            if let TaskKind::ChannelFetch(fetch) = task.kind.as_ref() {
                *by_kind.entry(ChannelFetchKindTag::of(fetch)).or_insert(0) += 1;
            }
        }
        Snapshot {
            running: inner.tasks.len(),
            by_kind,
        }
    }
}
