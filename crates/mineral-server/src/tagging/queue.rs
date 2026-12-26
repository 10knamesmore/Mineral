//! 调度私有临时文件的打标任务；文件所有者等待写入结束后再发布。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use mineral_channel_core::MusicChannel;
use mineral_model::Song;
use mineral_runtime::Spawner;
use rustc_hash::FxHashMap;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::assemble;
use super::worker::process;

/// 一条打标任务(落盘文件 + 其歌曲)。
pub(super) struct TagJob {
    /// 待打标的歌曲(元数据已就绪)。
    pub(super) song: Song,

    /// 本次下载或播放实例独占的文件。
    pub(super) path: PathBuf,
}

type Submission = (TagJob, oneshot::Sender<()>);

/// 打标队列投递句柄。开关关闭时是 null-object:`enqueue` 恒 no-op。
#[derive(Clone, Default)]
pub(crate) struct TaggingQueue {
    /// `None` = 打标关闭(配置 `download.tagging = false`)。
    tx: Option<UnboundedSender<Submission>>,

    shutdown: CancellationToken,
}

impl TaggingQueue {
    /// 启动打标调度任务并返回投递句柄。
    ///
    /// # Params:
    ///   - `enabled`: 配置开关(`download.tagging`);`false` 返回 null-object
    ///   - `channels`: 已注入的 channel，按歌曲来源路由采集
    ///   - `http`: 下载用 HTTP client(GET 封面;`None` 时封面字段缺省)
    ///   - `workers`: 同时处理的任务数(配置 `download.tagging_workers`;`<1` 按 1)
    ///
    /// # Return:
    ///   投递句柄(廉价 clone)。
    pub(crate) fn spawn(
        enabled: bool,
        channels: &[Arc<dyn MusicChannel>],
        http: Option<&reqwest::Client>,
        workers: usize,
    ) -> Self {
        if !enabled {
            return Self::default();
        }
        let (tx, rx) = unbounded_channel();
        let shutdown = CancellationToken::new();
        let spawner = Spawner::current();
        spawner.spawn(
            "server.tagging.queue",
            run_tagging(
                rx,
                channels.to_vec(),
                http.cloned(),
                workers.max(1),
                shutdown.clone(),
                spawner.clone(),
            ),
        );
        Self {
            tx: Some(tx),
            shutdown,
        }
    }

    /// 关停时取消元数据采集；已启动的文件写入仍须等到回执。
    pub(crate) fn stop_collecting(&self) {
        self.shutdown.cancel();
    }

    /// 回执只表示本次打标不再占用文件；失败或关闭打标时仍可发布原文件。
    pub(crate) fn enqueue(&self, song: Song, path: PathBuf) -> oneshot::Receiver<()> {
        let (finished, done) = oneshot::channel();
        if let Some(tx) = &self.tx {
            let _ = tx.send((TagJob { song, path }, finished));
        }
        done
    }
}

/// 独占等待队列与未完成键；所有投递句柄释放后，处理完剩余任务再退出。
async fn run_tagging(
    mut rx: UnboundedReceiver<Submission>,
    channels: Vec<Arc<dyn MusicChannel>>,
    http: Option<reqwest::Client>,
    concurrency: usize,
    shutdown: CancellationToken,
    spawner: Spawner,
) {
    let album_cache = assemble::AlbumCache::default();
    let channels = channels.as_slice();
    let http = http.as_ref();
    let album_cache = &album_cache;
    let shutdown = &shutdown;
    let spawner = &spawner;
    let mut pending = VecDeque::new();
    let mut waiters = FxHashMap::<PathBuf, Vec<oneshot::Sender<()>>>::default();
    let mut running = FuturesUnordered::new();
    let mut receiving = true;

    while receiving || !pending.is_empty() || !running.is_empty() {
        while running.len() < concurrency {
            let Some(job) = pending.pop_front() else {
                break;
            };
            running.push(async move {
                process(&job, channels, http, album_cache, shutdown, spawner).await;
                job.path
            });
        }

        tokio::select! {
            job = rx.recv(), if receiving => {
                match job {
                    Some((job, finished)) => {
                        let replies = waiters.entry(job.path.clone()).or_default();
                        if replies.is_empty() {
                            pending.push_back(job);
                        }
                        replies.push(finished);
                    }
                    None => receiving = false,
                }
            }
            Some(path) = running.next(), if !running.is_empty() => {
                if let Some(replies) = waiters.remove(&path) {
                    for reply in replies {
                        let _ = reply.send(());
                    }
                }
            }
        }
    }
}
