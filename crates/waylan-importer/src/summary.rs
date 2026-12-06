//! 词库概况与统计查询服务门面

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime};

use log::{info, warn};
use waylan_algo::custom_phrase::AuxiliaryDict;
use waylan_algo::table::CompactMmapLexicon;
use waylan_algo::user_adaptive::UserAdaptiveModel;
use waylan_config::AppConfig;

/// 用户词库条目数缓存签名 `(路径, 文件字节数, 最近修改时间, 条目数)`
type UserDictCountCache = (PathBuf, u64, Option<SystemTime>, usize);

/// 词库概况与统计查询服务门面
///
/// # 设计原理
/// - **实现初衷**：为偏好设置中心（waylan-settings）与外部诊断工具提供统一的词库状态查询入口，
///   消除上层直接触碰底层 `CompactMmapLexicon` 或 `UserAdaptiveModel` 的穿透性依赖坏味道。
/// - **核心优势**：集中收敛系统词库与自造词模型统计口径，并通过实例级文件签名缓存避免重复 WAL 全量重放与全局静态状态污染。
#[derive(Debug, Default)]
pub struct LexiconSummaryService {
    user_dict_count_cache: Mutex<Option<UserDictCountCache>>,
}

impl LexiconSummaryService {
    /// 创建独立的词库统计查询服务实例
    pub fn new() -> Self {
        Self::default()
    }
    /// 查询系统预编译主词库（base.dict.bin）的状态描述信息
    pub fn query_system_dict_info() -> String {
        for path in AppConfig::base_dict_search_paths() {
            if path.exists()
                && let Ok(lexicon) = CompactMmapLexicon::open(&path)
            {
                return format!(
                    "系统预编译词库: base.dict.bin (约 {:.1} 万组词条已就绪)",
                    lexicon.num_candidates as f64 / 10_000.0
                );
            }
        }
        "系统预编译词库: base.dict.bin (未找到或未就绪)".to_string()
    }

    /// 查询用户自适应个性化历史词模型的记录总数（基于实例级文件签名缓存，未修改时跳过 WAL 全量重放）
    pub fn query_user_adaptive_entry_count(&self) -> usize {
        let user_dict_path = AppConfig::user_dict_path();
        let Ok(meta) = fs::metadata(&user_dict_path) else {
            return 0;
        };
        let len = meta.len();
        let modified = meta.modified().ok();

        if let Ok(guard) = self.user_dict_count_cache.lock()
            && let Some((ref cached_path, cached_len, cached_mod, cached_count)) = *guard
            && cached_path == &user_dict_path
            && cached_len == len
            && cached_mod == modified
        {
            return cached_count;
        }

        let count = UserAdaptiveModel::load_or_replay_wal(&user_dict_path)
            .map(|m| m.total_entries())
            .unwrap_or(0);
        if let Ok(mut guard) = self.user_dict_count_cache.lock() {
            *guard = Some((user_dict_path, len, modified, count));
        }
        count
    }

    /// 加载并返回辅助混输词库（英文单词与特殊符号）
    pub fn load_auxiliary_dict() -> AuxiliaryDict {
        load_auxiliary_dict()
    }
}

/// 判断给定路径是否位于用户数据目录下（避免无 `HOME` 环境回退空路径导致 `starts_with("")` 恒真误判）
#[inline]
fn is_under_user_data_dir(path: &Path, user_dir: Option<&Path>) -> bool {
    user_dir.is_some_and(|dir| path.starts_with(dir))
}

/// 按照多级搜索策略加载辅助与混输词库（英文与符号表情）
pub fn load_auxiliary_dict() -> AuxiliaryDict {
    info!("[辅助词库] 正在定位并加载混输与符号词库索引...");
    let search_paths = AppConfig::aux_dict_search_paths();

    for path in &search_paths {
        if path.exists() {
            let load_start = Instant::now();
            match AuxiliaryDict::load_from_file(path) {
                Ok(dict) => {
                    // 防止用户目录残留的极小测试/空壳 aux.dict.bin 遮蔽系统全量英文与符号词库
                    if dict.english_words.len() < 100
                        && is_under_user_data_dir(
                            path,
                            waylan_config::user_data_dir_opt().as_deref(),
                        )
                    {
                        warn!(
                            "  - 用户目录辅助词库 {:?} 词条过少（英文={}），跳过并继续查找系统全量词库",
                            path,
                            dict.english_words.len()
                        );
                        continue;
                    }
                    let elapsed = load_start.elapsed();
                    info!(
                        "  - 成功加载辅助混输词库: {:?} (耗时: {:.2} ms, 英文词数: {}, 符号表情: {} 组)",
                        path,
                        elapsed.as_secs_f64() * 1000.0,
                        dict.english_words.len(),
                        dict.symbols.len()
                    );
                    return dict;
                }
                Err(e) => {
                    warn!("  - 读取辅助词库文件 {:?} 失败: {}", path, e);
                }
            }
        }
    }

    info!("  - 未检测到外部辅助词库文件，使用系统内置保底英文与符号表情库。");
    AuxiliaryDict::with_default_data()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_under_user_data_dir_handles_none_and_prefix() {
        let sys_path = Path::new("/usr/share/waylan/aux.dict.bin");
        assert!(
            !is_under_user_data_dir(sys_path, None),
            "无用户目录时必须返回 false，绝不能因空路径前缀恒真误判系统词库"
        );

        let user_dir = Path::new("/home/demo/.local/share/waylan");
        let user_file = Path::new("/home/demo/.local/share/waylan/aux.dict.bin");
        assert!(is_under_user_data_dir(user_file, Some(user_dir)));
        assert!(!is_under_user_data_dir(sys_path, Some(user_dir)));
    }
}
