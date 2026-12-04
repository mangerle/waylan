//! 词库长尾裁剪与 Bigram 共享词串池无损重映射工具
//!
//! 1. 使用 `DictBuildOptions::production()` 重新编译精简 `base.dict.bin`（全量保留单字，裁剪低频多字词并剔除历史僵尸词）；
//! 2. 读取原 `base.dict.bin` 与 `bigram.table.bin`，按新 `word_id` 无损重映射所有有效二元边、一元分及回退权重；
//! 3. 输出共享同一份紧凑 `word_id` 体系的新版 `data/bigram.table.bin`。

use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Instant;
use waylan_algo::builder::{DictBuildOptions, DictBuilder};
use waylan_algo::table::CompactMmapLexicon;

const BIGRAM_MAGIC: &[u8; 16] = b"WAYLAN_BIGRAM02\0";
const BIGRAM_HEADER_SIZE: usize = 64;
const CODEBOOK_SIZE: usize = 1024;

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().expect("u32 切片越界"))
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().expect("u64 切片越界"))
}

fn main() {
    let start = Instant::now();
    let old_dict_path = Path::new("/tmp/waylan_dict_backup/base.dict.bin");
    let old_bigram_path = Path::new("/tmp/waylan_dict_backup/bigram.table.bin");
    let new_dict_path = Path::new("data/base.dict.bin");
    let new_bigram_path = Path::new("data/bigram.table.bin");

    println!("=== 1. 编译裁剪后紧凑主词库 (base.dict.bin) ===");
    let input_paths = [
        "data/dicts/1_chars/rime_mint.chars.dict.yaml",
        "data/dicts/2_base/rime_mint.base.dict.yaml",
        "data/dicts/3_ext/rime_mint.ext.dict.yaml",
        "data/dicts/3_ext/rime_mint.places.dict.yaml",
    ];
    let stats = DictBuilder::build_compact_binary_dict_with_options(
        &input_paths,
        new_dict_path,
        DictBuildOptions::production(),
    )
    .expect("编译精简主词库失败");
    println!(
        "主词库完成: 扫描={}行, 有效词条={}条, 唯一拼音键={}个, 耗时={}ms",
        stats.total_lines, stats.total_words, stats.total_keys, stats.elapsed_ms
    );

    println!("=== 2. 加载新旧词典建立 Word ID 重映射表 ===");
    let old_lex = CompactMmapLexicon::open(old_dict_path).expect("打开备份旧词典失败");
    let new_lex = CompactMmapLexicon::open(new_dict_path).expect("打开新词典失败");
    let old_vocab = old_lex.vocab_size;
    let new_vocab = new_lex.vocab_size;
    let mut old_to_new = vec![u32::MAX; old_vocab];
    let mut mapped_words = 0usize;
    for (old_id, slot) in old_to_new.iter_mut().enumerate() {
        if let Some(word) = old_lex.get_word(old_id as u32)
            && let Some(new_id) = new_lex.get_id(word)
        {
            *slot = new_id;
            mapped_words += 1;
        }
    }
    println!(
        "Word ID 映射完成: old_vocab={}, new_vocab={}, 命中映射={}",
        old_vocab, new_vocab, mapped_words
    );

    println!("=== 3. 无损重映射 Bigram 矩阵与一元/回退表 ===");
    let bg_bytes = fs::read(old_bigram_path).expect("读取备份 Bigram 文件失败");
    assert_eq!(&bg_bytes[0..16], BIGRAM_MAGIC, "Bigram 魔数不匹配");
    let bg_ver = read_u32_le(&bg_bytes, 16);
    let bg_old_vocab = read_u32_le(&bg_bytes, 20) as usize;
    let bg_old_pairs = read_u32_le(&bg_bytes, 24) as usize;
    let old_cb_off = read_u64_le(&bg_bytes, 28) as usize;
    let old_row_off = read_u64_le(&bg_bytes, 36) as usize;
    let old_col_off = read_u64_le(&bg_bytes, 44) as usize;
    let old_uni_off = read_u64_le(&bg_bytes, 52) as usize;
    assert_eq!(bg_ver, 3, "仅支持 Bigram v3 格式重映射");
    assert_eq!(
        bg_old_vocab, old_vocab,
        "旧 Bigram 与旧词典 vocab_size 不一致"
    );

    let mut new_rows: Vec<Vec<(u32, u8)>> = vec![Vec::new(); new_vocab];
    let mut kept_pairs = 0usize;
    for (old_prev, &new_prev) in old_to_new.iter().enumerate() {
        if new_prev == u32::MAX {
            continue;
        }
        let start_idx = read_u32_le(&bg_bytes, old_row_off + old_prev * 4) as usize;
        let end_idx = read_u32_le(&bg_bytes, old_row_off + (old_prev + 1) * 4) as usize;
        let target = &mut new_rows[new_prev as usize];
        for idx in start_idx..end_idx.min(bg_old_pairs) {
            let entry = read_u32_le(&bg_bytes, old_col_off + idx * 4);
            let old_curr = (entry & 0x00FF_FFFF) as usize;
            let q_score = (entry >> 24) as u8;
            if old_curr < old_to_new.len() {
                let new_curr = old_to_new[old_curr];
                if new_curr != u32::MAX {
                    target.push((new_curr, q_score));
                    kept_pairs += 1;
                }
            }
        }
        target.sort_unstable_by_key(|x| x.0);
    }

    let old_back_off = old_uni_off + CODEBOOK_SIZE + old_vocab;
    let mut new_uni_q = vec![u8::MAX; new_vocab];
    let mut new_back_q = vec![u8::MAX; new_vocab];
    for (old_id, &new_id) in old_to_new.iter().enumerate() {
        if new_id != u32::MAX {
            new_uni_q[new_id as usize] = bg_bytes[old_uni_off + CODEBOOK_SIZE + old_id];
            new_back_q[new_id as usize] = bg_bytes[old_back_off + CODEBOOK_SIZE + old_id];
        }
    }

    let cb_offset = BIGRAM_HEADER_SIZE as u64;
    let row_offset = cb_offset + CODEBOOK_SIZE as u64;
    let cols_offset = row_offset + ((new_vocab + 1) * 4) as u64;
    let uni_offset = cols_offset + (kept_pairs * 4) as u64;

    let mut writer = BufWriter::new(File::create(new_bigram_path).expect("创建新 Bigram 文件失败"));
    writer.write_all(BIGRAM_MAGIC).unwrap();
    writer.write_all(&3u32.to_le_bytes()).unwrap();
    writer.write_all(&(new_vocab as u32).to_le_bytes()).unwrap();
    writer
        .write_all(&(kept_pairs as u32).to_le_bytes())
        .unwrap();
    writer.write_all(&cb_offset.to_le_bytes()).unwrap();
    writer.write_all(&row_offset.to_le_bytes()).unwrap();
    writer.write_all(&cols_offset.to_le_bytes()).unwrap();
    writer.write_all(&uni_offset.to_le_bytes()).unwrap();
    writer.write_all(&0u32.to_le_bytes()).unwrap();

    // 写边码本
    writer
        .write_all(&bg_bytes[old_cb_off..old_cb_off + CODEBOOK_SIZE])
        .unwrap();
    // 写行偏移
    let mut cursor: u32 = 0;
    for row in &new_rows {
        writer.write_all(&cursor.to_le_bytes()).unwrap();
        cursor = cursor.saturating_add(row.len() as u32);
    }
    writer.write_all(&cursor.to_le_bytes()).unwrap();
    // 写边列表
    for row in &new_rows {
        for &(curr_id, q_score) in row {
            let packed = ((q_score as u32) << 24) | (curr_id & 0x00FF_FFFF);
            writer.write_all(&packed.to_le_bytes()).unwrap();
        }
    }
    // 写 Unigram 与 Backoff
    writer
        .write_all(&bg_bytes[old_uni_off..old_uni_off + CODEBOOK_SIZE])
        .unwrap();
    writer.write_all(&new_uni_q).unwrap();
    writer
        .write_all(&bg_bytes[old_back_off..old_back_off + CODEBOOK_SIZE])
        .unwrap();
    writer.write_all(&new_back_q).unwrap();
    writer.flush().unwrap();

    let dict_size = fs::metadata(new_dict_path).map(|m| m.len()).unwrap_or(0);
    let bg_size = fs::metadata(new_bigram_path).map(|m| m.len()).unwrap_or(0);
    println!(
        "=== 完成 (总耗时 {}ms) ===\n  base.dict.bin   : {:.2} MB\n  bigram.table.bin: {:.2} MB (保留二元边 {}/{})\n  总计            : {:.2} MB",
        start.elapsed().as_millis(),
        dict_size as f64 / 1024.0 / 1024.0,
        bg_size as f64 / 1024.0 / 1024.0,
        kept_pairs,
        bg_old_pairs,
        (dict_size + bg_size) as f64 / 1024.0 / 1024.0,
    );
}
