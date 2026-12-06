//! WAL 异步后台写入线程工作状态机与执行循环

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};

use log::warn;
use parking_lot::Mutex;
use waylan_dict::DictError;
use waylan_dict::user_adaptive::UserAdaptiveModel;
use waylan_dict::user_adaptive::wal::{
    UserAdaptiveWal, UserDictAppendParams, UserDictForgetParams, UserDictPairParams,
    WalPrefixedFrameParams,
};

/// 当前后台线程已打开的 WAL 物理文件标识（用于无阻塞判定 `is_same_wal_file`）
#[derive(Debug, Clone)]
pub(super) struct OpenedFileIdentity {
    pub(super) path: PathBuf,
    #[cfg(unix)]
    pub(super) dev: u64,
    #[cfg(unix)]
    pub(super) ino: u64,
    pub(super) len: u64,
}

/// 异步 WAL 后台线程指令集
pub(super) enum WalAsyncCommand {
    /// 追加单条选词上屏帧
    Append {
        path: PathBuf,
        text: String,
        pinyin: String,
        timestamp: u64,
    },
    /// 追加单条词对搭配帧
    AppendPair {
        path: PathBuf,
        prev: String,
        curr: String,
        timestamp: u64,
    },
    /// 追加单条精准忘词帧
    AppendForget {
        path: PathBuf,
        text: String,
        pinyin: Option<String>,
        timestamp: u64,
    },
    /// 追加带静态前缀的控制帧（如应用亲和度或退格负反馈）
    AppendPrefixed {
        path: PathBuf,
        prefix: &'static str,
        key: String,
        text: String,
        timestamp: u64,
    },
    /// 条件压缩（仅在后台累计追加次数达到阈值时执行归并）
    MaybeCompact {
        path: PathBuf,
        snapshot: Box<UserAdaptiveModel>,
    },
    /// 强制同步归并压缩，并通过确认通道通知调用方
    CompactSync {
        path: PathBuf,
        snapshot: Box<UserAdaptiveModel>,
        ack_tx: SyncSender<Result<(), DictError>>,
    },
    /// 刷盘并安全退出后台线程
    Shutdown,
}

/// 刷新共享的物理文件标识快照
fn sync_identity(wal: &UserAdaptiveWal, target: &Arc<Mutex<Option<OpenedFileIdentity>>>) {
    let id = wal.current_opened_identity().map(|(path, dev, ino, len)| {
        let _ = (dev, ino);
        OpenedFileIdentity {
            path,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
            len,
        }
    });
    *target.lock() = id;
}

pub(super) struct WalWorkerState {
    pub(super) wal: UserAdaptiveWal,
    pub(super) pending_appends: Arc<AtomicUsize>,
    pub(super) compact_in_flight: Arc<AtomicBool>,
    pub(super) opened_identity: Arc<Mutex<Option<OpenedFileIdentity>>>,
}

impl WalWorkerState {
    fn handle_append_result(&self, label: &str, res: Result<(), DictError>) {
        match res {
            Ok(()) => {
                self.pending_appends
                    .store(self.wal.wal_append_counter(), Ordering::Release);
                sync_identity(&self.wal, &self.opened_identity);
            }
            Err(e) => warn!("[用户词库 WAL] 后台追加{}失败: {}", label, e),
        }
    }

    fn handle_maybe_compact(&mut self, path: &Path, snapshot: &UserAdaptiveModel) {
        let res = self.wal.maybe_compact(snapshot, path);
        self.compact_in_flight.store(false, Ordering::Release);
        match res {
            Ok(true) => {
                self.pending_appends.store(0, Ordering::Release);
                sync_identity(&self.wal, &self.opened_identity);
            }
            Ok(false) => {}
            Err(e) => warn!("[用户词库 WAL] 后台自动归并失败: {}", e),
        }
    }

    fn handle_compact_sync(
        &mut self,
        path: &Path,
        snapshot: &UserAdaptiveModel,
        ack_tx: SyncSender<Result<(), DictError>>,
    ) {
        let res = self.wal.compact(snapshot, path);
        if res.is_ok() {
            self.wal.reset_append_counter();
            self.pending_appends.store(0, Ordering::Release);
            sync_identity(&self.wal, &self.opened_identity);
        }
        let _ = ack_tx.send(res);
    }

    /// 处理单条 WAL 后台命令，返回 `false` 表示收到退出指令
    fn handle_command(&mut self, cmd: WalAsyncCommand) -> bool {
        match cmd {
            WalAsyncCommand::Append {
                path,
                text,
                pinyin,
                timestamp,
            } => {
                let res = self.wal.append_frame_only(&UserDictAppendParams {
                    path: &path,
                    text: &text,
                    pinyin: &pinyin,
                    timestamp,
                });
                self.handle_append_result("上屏记录", res);
            }
            WalAsyncCommand::AppendPair {
                path,
                prev,
                curr,
                timestamp,
            } => {
                let res = self.wal.append_pair_frame_only(&UserDictPairParams {
                    path: &path,
                    prev: &prev,
                    curr: &curr,
                    timestamp,
                });
                self.handle_append_result("词对记录", res);
            }
            WalAsyncCommand::AppendForget {
                path,
                text,
                pinyin,
                timestamp,
            } => {
                let res = self.wal.append_forget_frame_only(&UserDictForgetParams {
                    path: &path,
                    text: &text,
                    pinyin: pinyin.as_deref(),
                    timestamp,
                });
                self.handle_append_result("忘词记录", res);
            }
            WalAsyncCommand::AppendPrefixed {
                path,
                prefix,
                key,
                text,
                timestamp,
            } => {
                let params = WalPrefixedFrameParams {
                    path: &path,
                    prefix,
                    key: &key,
                    text: &text,
                    timestamp,
                };
                let res = self.wal.append_prefixed_frame_only(&params);
                self.handle_append_result("扩展学习记录", res);
            }
            WalAsyncCommand::MaybeCompact { path, snapshot } => {
                self.handle_maybe_compact(&path, &snapshot);
            }
            WalAsyncCommand::CompactSync {
                path,
                snapshot,
                ack_tx,
            } => {
                self.handle_compact_sync(&path, &snapshot, ack_tx);
            }
            WalAsyncCommand::Shutdown => return false,
        }
        true
    }
}

/// 后台 WAL 落盘线程主循环
pub(super) fn run_wal_worker(mut state: WalWorkerState, cmd_rx: Receiver<WalAsyncCommand>) {
    while let Ok(cmd) = cmd_rx.recv() {
        if !state.handle_command(cmd) {
            break;
        }
    }
    state.wal.close_handle();
    *state.opened_identity.lock() = None;
}
