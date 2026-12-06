//! sherpa-onnx 离线 ASR 识别器实例装配构建器

use log::info;
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig};
use waylan_config::OfflineAsrConfig;

use super::detector::DetectedOfflineModel;

/// 根据探测到的模型文件配置并创建 sherpa-onnx 离线识别器
pub(super) fn create_offline_recognizer(
    detected: &DetectedOfflineModel,
    config: &OfflineAsrConfig,
) -> Option<OfflineRecognizer> {
    let mut rec_cfg = OfflineRecognizerConfig::default();
    rec_cfg.feat_config.sample_rate = 16000;
    rec_cfg.feat_config.feature_dim = 80;
    rec_cfg.decoding_method = Some("greedy_search".to_string());
    rec_cfg.model_config.num_threads = config.num_threads.max(1) as i32;
    rec_cfg.model_config.provider = Some("cpu".to_string());

    match detected {
        DetectedOfflineModel::SenseVoice { model, tokens } => {
            rec_cfg.model_config.tokens = Some(tokens.to_string_lossy().to_string());
            rec_cfg.model_config.sense_voice.model = Some(model.to_string_lossy().to_string());
            rec_cfg.model_config.sense_voice.language = Some(config.language.clone());
            rec_cfg.model_config.sense_voice.use_itn = true;
        }
        DetectedOfflineModel::FunAsrNano {
            encoder_adaptor,
            llm,
            embedding,
            tokenizer,
        } => {
            rec_cfg.model_config.funasr_nano.encoder_adaptor =
                Some(encoder_adaptor.to_string_lossy().to_string());
            rec_cfg.model_config.funasr_nano.llm = Some(llm.to_string_lossy().to_string());
            rec_cfg.model_config.funasr_nano.embedding =
                Some(embedding.to_string_lossy().to_string());
            rec_cfg.model_config.funasr_nano.tokenizer =
                Some(tokenizer.to_string_lossy().to_string());
            rec_cfg.model_config.funasr_nano.language = Some(config.language.clone());
            rec_cfg.model_config.funasr_nano.itn = 1;
        }
        DetectedOfflineModel::Qwen3Asr {
            conv_frontend,
            encoder,
            decoder,
            tokenizer,
        } => {
            rec_cfg.model_config.qwen3_asr.conv_frontend =
                Some(conv_frontend.to_string_lossy().to_string());
            rec_cfg.model_config.qwen3_asr.encoder = Some(encoder.to_string_lossy().to_string());
            rec_cfg.model_config.qwen3_asr.decoder = Some(decoder.to_string_lossy().to_string());
            rec_cfg.model_config.qwen3_asr.tokenizer =
                Some(tokenizer.to_string_lossy().to_string());
            rec_cfg.model_config.qwen3_asr.max_total_len = 512;
            rec_cfg.model_config.qwen3_asr.max_new_tokens = 128;
        }
        DetectedOfflineModel::FireRedAsr2 {
            model,
            encoder,
            decoder,
            tokens,
        } => {
            rec_cfg.model_config.tokens = Some(tokens.to_string_lossy().to_string());
            if let Some(m) = model {
                rec_cfg.model_config.fire_red_asr_ctc.model = Some(m.to_string_lossy().to_string());
            } else {
                if let Some(enc) = encoder {
                    rec_cfg.model_config.fire_red_asr.encoder =
                        Some(enc.to_string_lossy().to_string());
                }
                if let Some(dec) = decoder {
                    rec_cfg.model_config.fire_red_asr.decoder =
                        Some(dec.to_string_lossy().to_string());
                }
            }
        }
    }

    let recognizer = OfflineRecognizer::create(&rec_cfg)?;
    info!(
        "[本地 ASR] 成功创建 sherpa-onnx 原生离线识别引擎 ({})",
        config.model_type.as_str()
    );
    Some(recognizer)
}
