//! 线程安全的辅助词典共享句柄封装
//!
//! # 设计原理
//! - **实现初衷**：消除 `Arc<Mutex<Arc<AuxiliaryDict>>>` 的三层嵌套智能指针坏味道，
//!   并为设置中心的读取统计与异步增量更新提供清晰内聚的快照隔离契约。
//! - **核心优势**：内部使用 `parking_lot::RwLock<Arc<AuxiliaryDict>>`，支持无阻塞并发读快照，
//!   更新时在锁外克隆并构建增量词典，成功后再短暂持写锁原子替换镜像，避免长时间持锁阻塞 UI 线程。

use std::sync::Arc;

use parking_lot::RwLock;
use waylan_dict::custom_phrase::AuxiliaryDict;

/// 线程安全的辅助词典共享句柄（支持无阻塞读快照与锁外增量更新）
#[derive(Clone, Default)]
pub struct SharedAuxDict(Arc<RwLock<Arc<AuxiliaryDict>>>);

impl SharedAuxDict {
    /// 基于指定辅助词典创建共享句柄
    pub fn new(dict: AuxiliaryDict) -> Self {
        Self(Arc::new(RwLock::new(Arc::new(dict))))
    }

    /// 获取当前词典的只读原子快照（零拷贝克隆内部 `Arc`）
    pub fn snapshot(&self) -> Arc<AuxiliaryDict> {
        Arc::clone(&self.0.read())
    }

    /// 原子替换为新的辅助词典实例
    pub fn replace(&self, dict: AuxiliaryDict) {
        *self.0.write() = Arc::new(dict);
    }

    /// 在锁外克隆当前词典副本并执行更新回调，仅在成功时短暂持写锁原子替换
    ///
    /// # Errors
    /// 若更新回调返回 `Err(e)`，则保留原有词典不变并将该错误原样向上传播。
    pub fn update_with<T, E>(
        &self,
        updater: impl FnOnce(&mut AuxiliaryDict) -> Result<T, E>,
    ) -> Result<T, E> {
        let base_arc = self.snapshot();
        let mut working = AuxiliaryDict {
            english_words: base_arc.english_words.clone(),
            symbols: base_arc.symbols.clone(),
        };
        let output = updater(&mut working)?;
        self.replace(working);
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shared_aux_dict_snapshot_and_atomic_update() {
        let shared = SharedAuxDict::default();
        assert!(shared.snapshot().english_words.is_empty());

        let ok_res: Result<usize, &str> = shared.update_with(|dict| {
            dict.english_words.push(("waylan".to_string(), 100));
            Ok(dict.english_words.len())
        });
        assert_eq!(ok_res, Ok(1));
        assert_eq!(shared.snapshot().english_words.len(), 1);

        let err_res: Result<(), &str> = shared.update_with(|dict| {
            dict.english_words.push(("should_rollback".to_string(), 1));
            Err("模拟导入失败")
        });
        assert_eq!(err_res, Err("模拟导入失败"));
        assert_eq!(
            shared.snapshot().english_words.len(),
            1,
            "失败时不得污染已有词典快照"
        );
    }
}
