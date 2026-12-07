//! 本地离线 ASR 模型路径探测与架构推断模块

use std::path::{Path, PathBuf};

use waylan_config::OfflineModelType;

/// 解析指定的本地 ASR 模型目录路径（优先使用上层注入路径，其次探测本地 `models/` 目录）
pub fn resolve_asr_model_dir(
    custom_dir: Option<&str>,
    model_type: OfflineModelType,
) -> Option<PathBuf> {
    if let Some(p) = custom_dir
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        && p.exists()
    {
        return Some(p);
    }

    let subnames: &[&str] = match model_type {
        OfflineModelType::SenseVoice => &[
            "asr/sensevoice-small",
            "asr/sensevoice",
            "asr/SenseVoice-Small",
        ],
        OfflineModelType::FunAsrNano => {
            &["asr/funasr-nano", "asr/fun_asr_nano", "asr/Fun-ASR-Nano"]
        }
        OfflineModelType::Qwen3Asr => &[
            "asr/qwen3-asr",
            "asr/qwen3-asr-0.6b",
            "asr/qwen3-asr-1.7b",
            "asr/Qwen3-ASR",
        ],
    };

    for sub in subnames {
        let p = Path::new("models").join(sub);
        if p.exists() {
            return Some(p);
        }
        let up = Path::new("../../models").join(sub);
        if up.exists() {
            return Some(up);
        }
    }
    None
}

/// 分词器文件来源（兼容 HuggingFace 单文件 `tokenizer.json` 与 BPE `vocab.json + merges.txt`）
#[derive(Debug, Clone)]
pub(super) enum TokenizerFiles {
    /// 标准 HuggingFace `tokenizer.json`
    Json(PathBuf),
    /// GPT-2 / Qwen BPE `vocab.json` + `merges.txt`
    Bpe { vocab: PathBuf, merges: PathBuf },
}

impl TokenizerFiles {
    /// 校验分词器路径均为非空有效路径
    fn is_valid(&self) -> bool {
        match self {
            Self::Json(p) => !p.as_os_str().is_empty(),
            Self::Bpe { vocab, merges } => {
                !vocab.as_os_str().is_empty() && !merges.as_os_str().is_empty()
            }
        }
    }
}

/// 侦测到的本地离线模型文件集合（收敛为 SenseVoice、Fun-ASR-Nano 与 Qwen3-ASR 纯 Rust Burn 权重）
pub(super) enum DetectedOfflineModel {
    /// 阿里 SenseVoice-Small 模型（safetensors/bpk + 词表）
    SenseVoice { model: PathBuf, tokens: PathBuf },
    /// 阿里 FunASR-Nano 模型（safetensors/bpk + Tokenizer）
    FunAsrNano {
        model: PathBuf,
        tokenizer: TokenizerFiles,
    },
    /// 阿里 Qwen3-ASR 模型（safetensors/bpk + Tokenizer + 可选 config.json）
    Qwen3Asr {
        model: PathBuf,
        tokenizer: TokenizerFiles,
        config: Option<PathBuf>,
    },
}

impl DetectedOfflineModel {
    /// 校验探测出的所有组件路径均为非空有效路径
    fn has_valid_paths(&self) -> bool {
        match self {
            Self::SenseVoice { model, tokens } => {
                !model.as_os_str().is_empty() && !tokens.as_os_str().is_empty()
            }
            Self::FunAsrNano { model, tokenizer }
            | Self::Qwen3Asr {
                model, tokenizer, ..
            } => !model.as_os_str().is_empty() && tokenizer.is_valid(),
        }
    }
}

/// 优先检查默认候选文件名中是否存在目标文件
fn resolve_candidate_file(dir: &Path, defaults: &[&str]) -> Option<PathBuf> {
    defaults.iter().map(|f| dir.join(f)).find(|p| p.exists())
}

/// 探测目录中的分词器文件（优先 `tokenizer.json`，其次 `vocab.json` + `merges.txt`）
fn resolve_tokenizer_files(dir: &Path) -> Option<TokenizerFiles> {
    if let Some(json) = resolve_candidate_file(dir, &["tokenizer.json"]) {
        return Some(TokenizerFiles::Json(json));
    }
    let vocab = resolve_candidate_file(dir, &["vocab.json"])?;
    let merges = resolve_candidate_file(dir, &["merges.txt"])?;
    Some(TokenizerFiles::Bpe { vocab, merges })
}

/// 在指定目录中尝试探测 SenseVoice、Fun-ASR-Nano 或 Qwen3-ASR 架构的完整模型文件
pub(super) fn detect_offline_files(
    path: &Path,
    model_type: OfflineModelType,
) -> Option<DetectedOfflineModel> {
    match model_type {
        OfflineModelType::SenseVoice => {
            let model = resolve_candidate_file(path, &["model.bpk", "model.safetensors"])?;
            let tokens = resolve_candidate_file(path, &["tokens.txt"])?;
            Some(DetectedOfflineModel::SenseVoice { model, tokens })
        }
        OfflineModelType::FunAsrNano => {
            let model = resolve_candidate_file(path, &["model.bpk", "model.safetensors"])?;
            let tokenizer = resolve_tokenizer_files(path)?;
            Some(DetectedOfflineModel::FunAsrNano { model, tokenizer })
        }
        OfflineModelType::Qwen3Asr => {
            let model = resolve_candidate_file(path, &["model.bpk", "model.safetensors"])?;
            let tokenizer = resolve_tokenizer_files(path)?;
            let config = resolve_candidate_file(path, &["config.json"]);
            Some(DetectedOfflineModel::Qwen3Asr {
                model,
                tokenizer,
                config,
            })
        }
    }
}

/// 校验离线 ASR 模型目录对指定模型架构是否文件完整
///
/// # 设计原理
/// - **实现初衷**：与运行期 [`detect_offline_files`] 共享同一套权重文件探测规则，消除下载器与加载器两套校验标准漂移风险。
/// - **核心优势**：保证安装状态判定与离线识别器真实可加载状态严格一致。
/// - **代价与局限**：需对目录内候选文件名执行少量元数据 `exists()` 探测。
pub fn is_offline_model_dir_complete(path: &Path, model_type: OfflineModelType) -> bool {
    path.is_dir() && detect_offline_files(path, model_type).is_some_and(|m| m.has_valid_paths())
}

/// 根据模型目录内部权重文件布局及目录命名自动推断离线 ASR 架构类型
pub fn infer_offline_model_type(path: &Path) -> OfflineModelType {
    if path.is_dir() {
        let lower_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        if lower_name.contains("qwen3") {
            return OfflineModelType::Qwen3Asr;
        }
        if lower_name.contains("funasr") || lower_name.contains("fun_asr") {
            return OfflineModelType::FunAsrNano;
        }
        if detect_offline_files(path, OfflineModelType::SenseVoice).is_some() {
            return OfflineModelType::SenseVoice;
        }
        if detect_offline_files(path, OfflineModelType::Qwen3Asr).is_some() {
            return OfflineModelType::Qwen3Asr;
        }
    }
    OfflineModelType::SenseVoice
}
