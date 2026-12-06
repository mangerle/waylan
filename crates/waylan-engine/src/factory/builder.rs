//! 算法引擎装配与配置/词库热重载模块

use std::fs;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use log::info;
use waylan_algo::custom_phrase::{
    CustomPhraseManager, EnglishSuggestionManager, SymbolSuggestionManager,
};
use waylan_algo::opencc::OpenCcDict;
use waylan_algo::table::LexiconTable;
use waylan_algo::user_adaptive::{WalLockProvider, register_wal_lock_provider};
use waylan_algo::{AlgoConfig, AlgoEngine};
use waylan_config::{AppConfig, user_phrases_path};
use waylan_core::FuzzyPinyinRules;

use super::loader::load_lexicon_table;
use super::wal_writer::AsyncWalWriter;

/// 基于 `waylan-sys` 内核 `flock` 的跨进程 WAL 文件锁实现
struct SysWalLockProvider;

impl WalLockProvider for SysWalLockProvider {
    fn acquire_exclusive(&self, path: &Path) -> std::io::Result<Box<dyn Send>> {
        let guard = waylan_sys::ProcessFileLock::acquire_exclusive(path)?;
        Ok(Box::new(guard))
    }

    fn acquire_shared(&self, path: &Path) -> std::io::Result<Box<dyn Send>> {
        let guard = waylan_sys::ProcessFileLock::acquire_shared(path)?;
        Ok(Box::new(guard))
    }
}

static SYS_WAL_LOCK_PROVIDER: SysWalLockProvider = SysWalLockProvider;

/// 确保已为算法引擎注册操作系统级 WAL 文件锁提供者
pub(crate) fn ensure_wal_lock_registered() {
    register_wal_lock_provider(&SYS_WAL_LOCK_PROVIDER);
}

/// 将全局 `AppConfig` 映射为纯算法引擎配置 `AlgoConfig`
pub fn algo_config_from_app(cfg: &AppConfig) -> AlgoConfig {
    AlgoConfig {
        page_size: cfg.ui.page_size,
        enable_v_mode: cfg.pinyin.v_mode,
        enable_u_mode: cfg.pinyin.enable_u_mode,
        enable_i_mode: cfg.pinyin.enable_i_mode,
        traditional_chinese: cfg.pinyin.traditional_chinese,
        filter_uncommon_charset: cfg.pinyin.filter_uncommon_charset,
        filter_rare_ext_chars: cfg.pinyin.filter_uncommon_charset,
        show_pinyin_comment: cfg.ui.show_pinyin_comment,
        auto_dedup: cfg.pinyin.auto_dedup,
        dynamic_adjust_freq: cfg.pinyin.dynamic_adjust_freq,
        enable_acronym: cfg.pinyin.enable_acronym,
        enable_emoji_suggest: true,
        scoring_weights: waylan_algo::ScoringWeights::default(),
        ranking_weights: waylan_algo::RankingWeightsProfile::default(),
        fuzzy: if cfg.pinyin.fuzzy_pinyin {
            cfg.pinyin.fuzzy_rules
        } else {
            FuzzyPinyinRules::default()
        },
        typo_rules: cfg.pinyin.typo_rules,
        auto_pangu_spacing: cfg.pinyin.auto_pangu_spacing,
        pangu_digit_spacing: cfg.pinyin.pangu_digit_spacing,
    }
}

/// 统一加载英文与符号表情辅助词库管理器并挂载到算法引擎（冷启动与热重载共用）
fn attach_auxiliary_suggesters(engine: &mut AlgoEngine) {
    let aux_paths = AppConfig::aux_dict_search_paths();
    let (english_suggester, symbol_suggester) =
        waylan_algo::load_auxiliary_managers_from_paths(&aux_paths);
    engine.resources_mut().english_suggester = english_suggester;
    engine.resources_mut().symbol_suggester = symbol_suggester;
}

/// 基于指定配置与装配好的基础字词库构建完整的算法引擎
pub fn create_engine_with_table(table: LexiconTable, cfg: &AppConfig) -> AlgoEngine {
    ensure_wal_lock_registered();
    let algo_config = algo_config_from_app(cfg);
    let mut engine = AlgoEngine::new(table, algo_config);
    engine.set_wal_appender(Box::new(AsyncWalWriter::new()));

    let phrase_path = user_phrases_path();
    engine.resources_mut().custom_phrases = CustomPhraseManager::load_or_init(&phrase_path);
    let user_dict = AppConfig::user_dict_path();
    engine.set_user_dict_path(&user_dict);
    if user_dict.exists() {
        info!(
            "[字库引擎] 成功载入用户自适应个性化历史词库: {:?} (词条数: {})",
            user_dict,
            engine.user_adaptive_total_entries()
        );
    }

    attach_auxiliary_suggesters(&mut engine);
    let opencc_paths = AppConfig::opencc_dict_search_paths();
    let opencc = Arc::new(OpenCcDict::load_from_search_paths(&opencc_paths));
    engine.resources_mut().set_opencc_dict(opencc);
    crate::extensions::attach_standard_extensions(&mut engine);

    if cfg.pinyin.traditional_chinese {
        info!(
            "[简繁词库] 全局简繁转换两级词库就绪 (单字映射: {} 个, 消歧短语: {} 组)",
            engine.resources().opencc_dict().chars.len(),
            engine.resources().opencc_dict().phrases_len()
        );
    }

    engine
}

/// 统一创建装配全量词库、自定义短语与用户个性化学习库的标准拼音算法引擎
pub fn create_standard_engine(cfg: &AppConfig) -> AlgoEngine {
    let table = load_lexicon_table();
    create_engine_with_table(table, cfg)
}

/// 锁外预加载的引擎热重载资源包（磁盘 I/O 与词典解析均在互斥锁外完成）
pub struct PreparedEngineResources {
    pub algo_config: AlgoConfig,
    pub custom_phrases: CustomPhraseManager,
    pub english_suggester: Arc<EnglishSuggestionManager>,
    pub symbol_suggester: Arc<SymbolSuggestionManager>,
    pub opencc_dict: Arc<OpenCcDict>,
    pub user_dict_path: PathBuf,
    pub user_dict_len: Option<u64>,
}

/// 在引擎互斥锁外执行配置映射、短语、辅助词库与简繁词典的磁盘加载
pub fn prepare_engine_resources(cfg: &AppConfig) -> PreparedEngineResources {
    let algo_config = algo_config_from_app(cfg);
    let phrase_path = user_phrases_path();
    let mut custom_phrases = CustomPhraseManager::load_or_init(&phrase_path);
    custom_phrases.set_macro_expander(Arc::new(crate::extensions::DynamicMacroExpander));

    let aux_paths = AppConfig::aux_dict_search_paths();
    let (english_suggester, symbol_suggester) =
        waylan_algo::load_auxiliary_managers_from_paths(&aux_paths);

    let opencc_paths = AppConfig::opencc_dict_search_paths();
    let opencc_dict = Arc::new(OpenCcDict::load_from_search_paths(&opencc_paths));

    let user_dict_path = AppConfig::user_dict_path();
    let user_dict_len = if user_dict_path.exists() {
        fs::metadata(&user_dict_path).ok().map(|m| m.len())
    } else {
        None
    };

    PreparedEngineResources {
        algo_config,
        custom_phrases,
        english_suggester,
        symbol_suggester,
        opencc_dict,
        user_dict_path,
        user_dict_len,
    }
}

/// 将已预加载的资源包应用到算法引擎（仅执行微秒级内存字段替换与必要的 WAL 切换）
pub fn apply_prepared_resources(engine: &mut AlgoEngine, prepared: PreparedEngineResources) {
    engine.config = prepared.algo_config;
    engine.resources_mut().custom_phrases = prepared.custom_phrases;
    engine
        .resources_mut()
        .set_suggestion_managers(prepared.english_suggester, prepared.symbol_suggester);
    engine.resources_mut().set_opencc_dict(prepared.opencc_dict);

    match prepared.user_dict_len {
        Some(0) => {
            info!("[热重载] 检测到用户词库文件为空，重置内存用户自适应模型");
            engine.reset_user_adaptive_model();
            engine.set_user_dict_path(&prepared.user_dict_path);
        }
        Some(_) => {
            if !engine.is_same_wal_file(&prepared.user_dict_path) {
                engine.set_user_dict_path(&prepared.user_dict_path);
            }
        }
        None => {
            info!("[热重载] 检测到用户词库文件已被删除或清空，重置内存用户自适应模型");
            engine.reset_user_adaptive_model();
            engine.set_user_dict_path(&prepared.user_dict_path);
        }
    }
}

/// 对已有算法引擎执行热重载（重新载入配置、自定义短语、用户自学习库与辅助词典）
pub fn reload_engine_resources(engine: &mut AlgoEngine, cfg: &AppConfig) {
    let prepared = prepare_engine_resources(cfg);
    apply_prepared_resources(engine, prepared);
}

/// 执行默认的算法引擎词库与自定义短语热重载（从磁盘重新加载最新 AppConfig 并应用）
pub fn apply_default_engine_reload(engine: &mut AlgoEngine) {
    let cfg = AppConfig::load_or_create();
    reload_engine_resources(engine, &cfg);
}

/// 执行默认的输入法运行时完整配置与词库热重载（从磁盘重新加载最新 AppConfig 并应用）
pub fn apply_default_runtime_reload(runtime: &mut crate::runtime::ImeRuntime) {
    let cfg = AppConfig::load_or_create();
    runtime.reload_config(&cfg);
}
