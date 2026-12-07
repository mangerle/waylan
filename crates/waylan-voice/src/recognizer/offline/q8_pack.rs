//! 本地 `Q8Pack` 预打包缓存读写器（支持 `memmap2` 零拷贝映射）
//!
//! # 设计原理
//! - **实现初衷**：每次启动从 1.8GB `BF16 Safetensors` 实时量化并堆分配约 600MB 权重不仅耗时，
//!   还会推高进程常驻内存（RSS）。本模块首次加载后自动原子落盘 `model.q8pack.bin`，
//!   后续直接 `mmap` 零拷贝映射使用，实现百毫秒级加载与低物理内存占用。
//! - **核心优势**：所有浮点数组按 16 字节对齐写入，可直接转换为 `&[f32]` 切片；带源模型文件大小与修改时间指纹校验。
//! - **代价与局限**：缓存文件与特定模型权重绑定，若源 `model.safetensors` 更新会自动重建。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use memmap2::Mmap;
use serde::{Deserialize, Serialize};

use super::q8_kernel::{Q8MappedSlices, Q8Matrix, Q8Slice};
use crate::error::VoiceError;

const MAGIC: &[u8; 8] = b"WYLNQ8P1";
const HEADER_LEN: usize = 32;

#[derive(Serialize, Deserialize)]
struct PackF32Entry {
    offset: usize,
    len: usize,
}

#[derive(Serialize, Deserialize)]
struct PackMatrixEntry {
    out_dim: usize,
    in_dim: usize,
    ps_off: usize,
    ps_len: usize,
    pq_off: usize,
    pq_len: usize,
    ts_off: usize,
    ts_len: usize,
    tq_off: usize,
    tq_len: usize,
    bias: Option<(usize, usize)>,
}

#[derive(Serialize, Deserialize, Default)]
struct PackIndex {
    f32_vecs: HashMap<String, PackF32Entry>,
    matrices: HashMap<String, PackMatrixEntry>,
}

/// 生成同目录下的 `model.q8pack.bin` 缓存路径
pub(super) fn q8pack_path_for(model_path: &Path) -> PathBuf {
    model_path.with_file_name("model.q8pack.bin")
}

/// 读取源权重文件的 `(文件大小, 修改时间秒)` 指纹
pub(super) fn source_fingerprint(model_path: &Path) -> Result<(u64, u64), VoiceError> {
    let meta = std::fs::metadata(model_path).map_err(|e| VoiceError::RecognizerUnavailable {
        reason: format!("读取模型元数据失败: {e}"),
    })?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Ok((meta.len(), mtime))
}

/// `Q8Pack` 只读零拷贝视图
pub(super) struct Q8PackReader {
    mmap: Arc<Mmap>,
    data_base: usize,
    index: PackIndex,
}

impl Q8PackReader {
    /// 尝试打开并校验 `model.q8pack.bin`；若不存在或指纹不匹配返回 `None`
    pub fn try_open(pack_path: &Path, expected_fp: (u64, u64)) -> Option<Self> {
        let file = File::open(pack_path).ok()?;
        // SAFETY: 缓存文件原子替换且读取期只读
        let mmap = Arc::new(unsafe { Mmap::map(&file).ok()? });
        if mmap.len() < HEADER_LEN || &mmap[..8] != MAGIC {
            return None;
        }
        let src_len = u64::from_le_bytes(mmap[8..16].try_into().ok()?);
        let src_mtime = u64::from_le_bytes(mmap[16..24].try_into().ok()?);
        if (src_len, src_mtime) != expected_fp {
            return None;
        }
        let idx_len = u64::from_le_bytes(mmap[24..32].try_into().ok()?) as usize;
        if mmap.len() < HEADER_LEN + idx_len {
            return None;
        }
        let index: PackIndex =
            serde_json::from_slice(&mmap[HEADER_LEN..HEADER_LEN + idx_len]).ok()?;
        let data_base = align16(HEADER_LEN + idx_len);
        if mmap.len() < data_base || !(mmap.as_ptr() as usize).is_multiple_of(4) {
            return None;
        }
        Some(Self {
            mmap,
            data_base,
            index,
        })
    }

    pub fn f32_vec(&self, name: &str) -> Result<Vec<f32>, VoiceError> {
        let entry =
            self.index
                .f32_vecs
                .get(name)
                .ok_or_else(|| VoiceError::RecognizerUnavailable {
                    reason: format!("Q8Pack 缺少向量 {name}"),
                })?;
        let start = self.data_base + entry.offset;
        let end = start + entry.len * 4;
        if end > self.mmap.len() || !start.is_multiple_of(4) {
            return Err(VoiceError::RecognizerUnavailable {
                reason: format!("Q8Pack 向量 {name} 偏移越界或未对齐"),
            });
        }
        // SAFETY: start 已校验 4 字节对齐且在 mmap 边界内
        let slice = unsafe {
            std::slice::from_raw_parts(self.mmap[start..end].as_ptr() as *const f32, entry.len)
        };
        Ok(slice.to_vec())
    }

    pub fn q8_matrix(&self, name: &str) -> Result<Q8Matrix, VoiceError> {
        let e = self
            .index
            .matrices
            .get(name)
            .ok_or_else(|| VoiceError::RecognizerUnavailable {
                reason: format!("Q8Pack 缺少矩阵 {name}"),
            })?;
        let ps = self.mapped_f32(e.ps_off, e.ps_len)?;
        let pq = self.mapped_i8(e.pq_off, e.pq_len)?;
        let ts = self.mapped_f32(e.ts_off, e.ts_len)?;
        let tq = self.mapped_i8(e.tq_off, e.tq_len)?;
        let bias = match e.bias {
            Some((off, len)) => Some(self.mapped_f32(off, len)?),
            None => None,
        };
        Ok(Q8Matrix::from_mapped_slices(
            e.out_dim,
            e.in_dim,
            Q8MappedSlices {
                packed_scales: ps,
                packed_quants: pq,
                tail_scales: ts,
                tail_quants: tq,
                bias,
            },
        ))
    }

    fn mapped_f32(&self, offset: usize, len: usize) -> Result<Q8Slice<f32>, VoiceError> {
        let start = self.data_base + offset;
        let end = start + len * 4;
        if end > self.mmap.len() || !start.is_multiple_of(4) {
            return Err(VoiceError::RecognizerUnavailable {
                reason: "Q8Pack f32 切片越界或未对齐".to_string(),
            });
        }
        Ok(Q8Slice::Mapped {
            mmap: Arc::clone(&self.mmap),
            byte_offset: start,
            len,
        })
    }

    fn mapped_i8(&self, offset: usize, len: usize) -> Result<Q8Slice<i8>, VoiceError> {
        let start = self.data_base + offset;
        let end = start + len;
        if end > self.mmap.len() {
            return Err(VoiceError::RecognizerUnavailable {
                reason: "Q8Pack i8 切片越界".to_string(),
            });
        }
        Ok(Q8Slice::Mapped {
            mmap: Arc::clone(&self.mmap),
            byte_offset: start,
            len,
        })
    }
}

/// `Q8Pack` 增量序列化构建器
pub(super) struct Q8PackBuilder {
    index: PackIndex,
    blobs: Vec<Vec<u8>>,
    cursor: usize,
}

impl Q8PackBuilder {
    pub fn new() -> Self {
        Self {
            index: PackIndex::default(),
            blobs: Vec::with_capacity(256),
            cursor: 0,
        }
    }

    pub fn push_f32(&mut self, name: impl Into<String>, data: &[f32]) {
        let (offset, len) = self.append_f32_slice(data);
        self.index
            .f32_vecs
            .insert(name.into(), PackF32Entry { offset, len });
    }

    pub fn push_matrix(&mut self, name: impl Into<String>, mat: &Q8Matrix) {
        let raw = mat.as_raw_slices();
        let (ps_off, ps_len) = self.append_f32_slice(raw.packed_scales);
        let (pq_off, pq_len) = self.append_i8_slice(raw.packed_quants);
        let (ts_off, ts_len) = self.append_f32_slice(raw.tail_scales);
        let (tq_off, tq_len) = self.append_i8_slice(raw.tail_quants);
        let bias_entry = raw.bias.map(|b| self.append_f32_slice(b));
        self.index.matrices.insert(
            name.into(),
            PackMatrixEntry {
                out_dim: mat.out_dim,
                in_dim: mat.in_dim,
                ps_off,
                ps_len,
                pq_off,
                pq_len,
                ts_off,
                ts_len,
                tq_off,
                tq_len,
                bias: bias_entry,
            },
        );
    }

    pub fn write_atomic(self, pack_path: &Path, fp: (u64, u64)) -> Result<(), VoiceError> {
        let index_bytes =
            serde_json::to_vec(&self.index).map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!("序列化 Q8Pack 索引失败: {e}"),
            })?;
        let tmp_path = pack_path.with_extension("bin.tmp");
        let file = File::create(&tmp_path).map_err(|e| VoiceError::RecognizerUnavailable {
            reason: format!("创建 Q8Pack 缓存失败: {e}"),
        })?;
        let mut w = BufWriter::with_capacity(1024 * 1024, file);
        w.write_all(MAGIC)
            .and_then(|_| w.write_all(&fp.0.to_le_bytes()))
            .and_then(|_| w.write_all(&fp.1.to_le_bytes()))
            .and_then(|_| w.write_all(&(index_bytes.len() as u64).to_le_bytes()))
            .and_then(|_| w.write_all(&index_bytes))
            .map_err(|e| VoiceError::RecognizerUnavailable {
                reason: format!("写入 Q8Pack 头部失败: {e}"),
            })?;

        let raw_end = HEADER_LEN + index_bytes.len();
        let pad = align16(raw_end) - raw_end;
        if pad > 0 {
            w.write_all(&vec![0u8; pad])
                .map_err(|e| VoiceError::RecognizerUnavailable {
                    reason: format!("写入 Q8Pack 对齐填充失败: {e}"),
                })?;
        }
        for blob in &self.blobs {
            w.write_all(blob)
                .map_err(|e| VoiceError::RecognizerUnavailable {
                    reason: format!("写入 Q8Pack 数据块失败: {e}"),
                })?;
            let b_pad = align16(blob.len()) - blob.len();
            if b_pad > 0 {
                w.write_all(&vec![0u8; b_pad])
                    .map_err(|e| VoiceError::RecognizerUnavailable {
                        reason: format!("写入 Q8Pack 块对齐失败: {e}"),
                    })?;
            }
        }
        w.flush().map_err(|e| VoiceError::RecognizerUnavailable {
            reason: format!("刷新 Q8Pack 缓冲失败: {e}"),
        })?;
        std::fs::rename(&tmp_path, pack_path).map_err(|e| VoiceError::RecognizerUnavailable {
            reason: format!("原子替换 Q8Pack 失败: {e}"),
        })?;
        Ok(())
    }

    fn append_f32_slice(&mut self, slice: &[f32]) -> (usize, usize) {
        let bytes =
            // SAFETY: `f32` 为 POD 类型，按原生字节序写入同一宿主机 mmap 缓存
            unsafe { std::slice::from_raw_parts(slice.as_ptr() as *const u8, slice.len() * 4) };
        let offset = self.cursor;
        self.blobs.push(bytes.to_vec());
        self.cursor += align16(bytes.len());
        (offset, slice.len())
    }

    fn append_i8_slice(&mut self, slice: &[i8]) -> (usize, usize) {
        let bytes =
            // SAFETY: `i8` 与 `u8` 内存表示完全相同
            unsafe { std::slice::from_raw_parts(slice.as_ptr() as *const u8, slice.len()) };
        let offset = self.cursor;
        self.blobs.push(bytes.to_vec());
        self.cursor += align16(bytes.len());
        (offset, slice.len())
    }
}

use super::qwen3_cpu_loader::{FastAudioTower, FastDecoderLayer, FastEncoderLayer};

/// 将量化后的完整模型打包并原子写入本地 `Q8Pack` 缓存
pub(super) fn save_model_q8pack(
    pack_path: &Path,
    fp: (u64, u64),
    audio: &FastAudioTower,
    embed_q8: &Q8Matrix,
    layers: &[FastDecoderLayer],
    norm_w: &[f32],
) -> Result<(), VoiceError> {
    let mut b = Q8PackBuilder::new();
    b.push_f32("audio.conv1_w", &audio.conv1_w);
    b.push_f32("audio.conv1_b", &audio.conv1_b);
    b.push_matrix("audio.conv2_q8", &audio.conv2_q8);
    b.push_matrix("audio.conv3_q8", &audio.conv3_q8);
    b.push_matrix("audio.conv_out", &audio.conv_out);
    b.push_f32("audio.ln_post_w", &audio.ln_post_w);
    b.push_f32("audio.ln_post_b", &audio.ln_post_b);
    b.push_matrix("audio.proj1", &audio.proj1);
    b.push_matrix("audio.proj2", &audio.proj2);
    for (i, l) in audio.layers.iter().enumerate() {
        let p = format!("audio.l.{i}");
        b.push_f32(format!("{p}.attn_ln_w"), &l.attn_ln_w);
        b.push_f32(format!("{p}.attn_ln_b"), &l.attn_ln_b);
        b.push_matrix(format!("{p}.q_proj"), &l.q_proj);
        b.push_matrix(format!("{p}.k_proj"), &l.k_proj);
        b.push_matrix(format!("{p}.v_proj"), &l.v_proj);
        b.push_matrix(format!("{p}.out_proj"), &l.out_proj);
        b.push_f32(format!("{p}.final_ln_w"), &l.final_ln_w);
        b.push_f32(format!("{p}.final_ln_b"), &l.final_ln_b);
        b.push_matrix(format!("{p}.fc1"), &l.fc1);
        b.push_matrix(format!("{p}.fc2"), &l.fc2);
    }

    b.push_matrix("embed_q8", embed_q8);
    b.push_f32("norm_w", norm_w);
    for (i, l) in layers.iter().enumerate() {
        let p = format!("dec.l.{i}");
        b.push_f32(format!("{p}.in_ln_w"), &l.in_ln_w);
        b.push_matrix(format!("{p}.qkv_proj"), &l.qkv_proj);
        b.push_matrix(format!("{p}.o_proj"), &l.o_proj);
        b.push_f32(format!("{p}.q_norm_w"), &l.q_norm_w);
        b.push_f32(format!("{p}.k_norm_w"), &l.k_norm_w);
        b.push_f32(format!("{p}.post_ln_w"), &l.post_ln_w);
        b.push_matrix(format!("{p}.gate_up_proj"), &l.gate_up_proj);
        b.push_matrix(format!("{p}.down_proj"), &l.down_proj);
    }
    b.write_atomic(pack_path, fp)
}

/// 从 `Q8Pack` 加载的完整模型组件
pub(super) struct LoadedQ8Pack {
    pub audio: FastAudioTower,
    pub embed_q8: Q8Matrix,
    pub layers: Vec<FastDecoderLayer>,
    pub norm_w: Vec<f32>,
}

/// 从本地 `Q8Pack` 缓存零拷贝映射加载完整模型
pub(super) fn load_model_q8pack(
    pack_path: &Path,
    fp: (u64, u64),
    n_enc_layers: usize,
    n_dec_layers: usize,
) -> Result<Option<LoadedQ8Pack>, VoiceError> {
    let Some(r) = Q8PackReader::try_open(pack_path, fp) else {
        return Ok(None);
    };

    let mut enc_layers = Vec::with_capacity(n_enc_layers);
    for i in 0..n_enc_layers {
        let p = format!("audio.l.{i}");
        enc_layers.push(FastEncoderLayer {
            attn_ln_w: r.f32_vec(&format!("{p}.attn_ln_w"))?,
            attn_ln_b: r.f32_vec(&format!("{p}.attn_ln_b"))?,
            q_proj: r.q8_matrix(&format!("{p}.q_proj"))?,
            k_proj: r.q8_matrix(&format!("{p}.k_proj"))?,
            v_proj: r.q8_matrix(&format!("{p}.v_proj"))?,
            out_proj: r.q8_matrix(&format!("{p}.out_proj"))?,
            final_ln_w: r.f32_vec(&format!("{p}.final_ln_w"))?,
            final_ln_b: r.f32_vec(&format!("{p}.final_ln_b"))?,
            fc1: r.q8_matrix(&format!("{p}.fc1"))?,
            fc2: r.q8_matrix(&format!("{p}.fc2"))?,
        });
    }

    let audio = FastAudioTower {
        conv1_w: r.f32_vec("audio.conv1_w")?,
        conv1_b: r.f32_vec("audio.conv1_b")?,
        conv2_q8: r.q8_matrix("audio.conv2_q8")?,
        conv3_q8: r.q8_matrix("audio.conv3_q8")?,
        conv_out: r.q8_matrix("audio.conv_out")?,
        layers: enc_layers,
        ln_post_w: r.f32_vec("audio.ln_post_w")?,
        ln_post_b: r.f32_vec("audio.ln_post_b")?,
        proj1: r.q8_matrix("audio.proj1")?,
        proj2: r.q8_matrix("audio.proj2")?,
    };
    let embed_q8 = r.q8_matrix("embed_q8")?;
    let norm_w = r.f32_vec("norm_w")?;

    let mut dec_layers = Vec::with_capacity(n_dec_layers);
    for i in 0..n_dec_layers {
        let p = format!("dec.l.{i}");
        dec_layers.push(FastDecoderLayer {
            in_ln_w: r.f32_vec(&format!("{p}.in_ln_w"))?,
            qkv_proj: r.q8_matrix(&format!("{p}.qkv_proj"))?,
            o_proj: r.q8_matrix(&format!("{p}.o_proj"))?,
            q_norm_w: r.f32_vec(&format!("{p}.q_norm_w"))?,
            k_norm_w: r.f32_vec(&format!("{p}.k_norm_w"))?,
            post_ln_w: r.f32_vec(&format!("{p}.post_ln_w"))?,
            gate_up_proj: r.q8_matrix(&format!("{p}.gate_up_proj"))?,
            down_proj: r.q8_matrix(&format!("{p}.down_proj"))?,
        });
    }

    Ok(Some(LoadedQ8Pack {
        audio,
        embed_q8,
        layers: dec_layers,
        norm_w,
    }))
}

#[inline]
const fn align16(n: usize) -> usize {
    (n + 15) & !15
}
