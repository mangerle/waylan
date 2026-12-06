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
            "asr/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17-int8",
            "asr/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17",
            "asr/SenseVoice-Small",
        ],
        OfflineModelType::FunAsrNano => &[
            "asr/funasr-nano",
            "asr/fun_asr_nano",
            "asr/sherpa-onnx-funasr-nano-int8",
            "asr/sherpa-onnx-funasr-nano",
            "asr/Fun-ASR-Nano",
        ],
        OfflineModelType::Qwen3Asr => &[
            "asr/qwen3-asr",
            "asr/qwen3-asr-0.6b",
            "asr/qwen3-asr-1.7b",
            "asr/sherpa-onnx-qwen3-asr-0.6B-int8",
            "asr/sherpa-onnx-qwen3-asr-1.7B-int8",
            "asr/Qwen3-ASR",
        ],
        OfflineModelType::FireRedAsr2 => &[
            "asr/fireredasr2",
            "asr/firered-asr2",
            "asr/fire-red-asr2",
            "asr/sherpa-onnx-fire-red-asr2-ctc-zh_en-int8",
            "asr/sherpa-onnx-fire-red-asr2-ctc-zh_en",
            "asr/FireRedASR2",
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

/// 侦测到的本地离线模型文件集合（收敛为 SenseVoice、Fun-ASR-Nano、Qwen3-ASR 与 FireRedASR2 结构）
pub(super) enum DetectedOfflineModel {
    /// 阿里 SenseVoice-Small 模型（单模型 + 词表）
    SenseVoice { model: PathBuf, tokens: PathBuf },
    /// 阿里 FunASR-Nano 模型（多组件 ONNX + Tokenizer）
    FunAsrNano {
        encoder_adaptor: PathBuf,
        llm: PathBuf,
        embedding: PathBuf,
        tokenizer: PathBuf,
    },
    /// 阿里 Qwen3-ASR 模型（前端卷积 + 编码器 + 解码器 + Tokenizer）
    Qwen3Asr {
        conv_frontend: PathBuf,
        encoder: PathBuf,
        decoder: PathBuf,
        tokenizer: PathBuf,
    },
    /// 小红书 FireRedASR2 模型（单模型 CTC 或 AED + 词表）
    FireRedAsr2 {
        model: Option<PathBuf>,
        encoder: Option<PathBuf>,
        decoder: Option<PathBuf>,
        tokens: PathBuf,
    },
}

impl DetectedOfflineModel {
    /// 校验探测出的所有组件路径均为非空有效路径
    fn has_valid_paths(&self) -> bool {
        match self {
            Self::SenseVoice { model, tokens } => {
                !model.as_os_str().is_empty() && !tokens.as_os_str().is_empty()
            }
            Self::FunAsrNano {
                encoder_adaptor,
                llm,
                embedding,
                tokenizer,
            } => {
                !encoder_adaptor.as_os_str().is_empty()
                    && !llm.as_os_str().is_empty()
                    && !embedding.as_os_str().is_empty()
                    && !tokenizer.as_os_str().is_empty()
            }
            Self::Qwen3Asr {
                conv_frontend,
                encoder,
                decoder,
                tokenizer,
            } => {
                !conv_frontend.as_os_str().is_empty()
                    && !encoder.as_os_str().is_empty()
                    && !decoder.as_os_str().is_empty()
                    && !tokenizer.as_os_str().is_empty()
            }
            Self::FireRedAsr2 {
                model,
                encoder,
                decoder,
                tokens,
            } => {
                !tokens.as_os_str().is_empty()
                    && (model.as_ref().is_some_and(|p| !p.as_os_str().is_empty())
                        || (encoder.as_ref().is_some_and(|p| !p.as_os_str().is_empty())
                            && decoder.as_ref().is_some_and(|p| !p.as_os_str().is_empty())))
            }
        }
    }
}

/// 优先检查默认候选文件名中是否存在目标文件
fn resolve_candidate_file(dir: &Path, defaults: &[&str]) -> Option<PathBuf> {
    defaults.iter().map(|f| dir.join(f)).find(|p| p.exists())
}

/// 在指定目录中尝试探测 SenseVoice、Fun-ASR-Nano、Qwen3-ASR 或 FireRedASR2 架构的完整模型文件
pub(super) fn detect_offline_files(
    path: &Path,
    model_type: OfflineModelType,
) -> Option<DetectedOfflineModel> {
    match model_type {
        OfflineModelType::SenseVoice => {
            let model = resolve_candidate_file(path, &["model.int8.onnx", "model.onnx"])?;
            let tokens = resolve_candidate_file(path, &["tokens.txt"])?;
            Some(DetectedOfflineModel::SenseVoice { model, tokens })
        }
        OfflineModelType::FunAsrNano => {
            let encoder_adaptor = resolve_candidate_file(
                path,
                &["encoder_adaptor.int8.onnx", "encoder_adaptor.onnx"],
            )?;
            let llm = resolve_candidate_file(path, &["llm.int8.onnx", "llm.onnx"])?;
            let embedding =
                resolve_candidate_file(path, &["embedding.int8.onnx", "embedding.onnx"])?;
            let tokenizer_dir = path.join("tokenizer");
            let tokenizer = if tokenizer_dir.is_dir() {
                tokenizer_dir
            } else {
                path.to_path_buf()
            };

            Some(DetectedOfflineModel::FunAsrNano {
                encoder_adaptor,
                llm,
                embedding,
                tokenizer,
            })
        }
        OfflineModelType::Qwen3Asr => {
            let conv_frontend =
                resolve_candidate_file(path, &["conv_frontend.int8.onnx", "conv_frontend.onnx"])?;
            let encoder = resolve_candidate_file(path, &["encoder.int8.onnx", "encoder.onnx"])?;
            let decoder = resolve_candidate_file(path, &["decoder.int8.onnx", "decoder.onnx"])?;
            let tokenizer_dir = path.join("tokenizer");
            let tokenizer = if tokenizer_dir.is_dir() {
                tokenizer_dir
            } else {
                path.to_path_buf()
            };

            Some(DetectedOfflineModel::Qwen3Asr {
                conv_frontend,
                encoder,
                decoder,
                tokenizer,
            })
        }
        OfflineModelType::FireRedAsr2 => {
            let tokens = resolve_candidate_file(path, &["tokens.txt"])?;
            let model = resolve_candidate_file(path, &["model.int8.onnx", "model.onnx"]);
            if let Some(m) = model {
                return Some(DetectedOfflineModel::FireRedAsr2 {
                    model: Some(m),
                    encoder: None,
                    decoder: None,
                    tokens,
                });
            }
            let encoder = resolve_candidate_file(path, &["encoder.int8.onnx", "encoder.onnx"])?;
            let decoder = resolve_candidate_file(path, &["decoder.int8.onnx", "decoder.onnx"])?;
            Some(DetectedOfflineModel::FireRedAsr2 {
                model: None,
                encoder: Some(encoder),
                decoder: Some(decoder),
                tokens,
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
///
/// # 设计原理
/// - **实现初衷**：设置中心切换或导入本地自定义模型目录时，不能盲目保持上一个模型的 `model_type`，
///   需由真实文件结构自动判定架构以避免推理期参数错配。
/// - **核心优势**：优先依据唯一特征权重文件名探测，仅在权重格式共用的情况参考目录名兜底，
///   全无命中时默认回落到 `SenseVoice`。
pub fn infer_offline_model_type(path: &Path) -> OfflineModelType {
    if path.is_dir() {
        if detect_offline_files(path, OfflineModelType::Qwen3Asr).is_some() {
            return OfflineModelType::Qwen3Asr;
        }
        if detect_offline_files(path, OfflineModelType::FunAsrNano).is_some() {
            return OfflineModelType::FunAsrNano;
        }
        let lower_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_lowercase)
            .unwrap_or_default();
        if lower_name.contains("firered") || lower_name.contains("fire-red") {
            return OfflineModelType::FireRedAsr2;
        }
        if detect_offline_files(path, OfflineModelType::SenseVoice).is_some() {
            return OfflineModelType::SenseVoice;
        }
        if detect_offline_files(path, OfflineModelType::FireRedAsr2).is_some() {
            return OfflineModelType::FireRedAsr2;
        }
    }
    OfflineModelType::SenseVoice
}
