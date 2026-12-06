//! 英文免切混输 1-edit 拼写自动纠错探测器
//!
//! # 设计原理
//! - **实现初衷**：中英混输场景下用户常快速敲错英文字母顺序或误触邻键（如 `reivew -> review`、
//!   `githun -> github`、`kubernets -> kubernetes`），需要零额外内存的 1-edit 自动纠错，
//!   同时保留原词作为次选。
//! - **核心优势**：全部候选变体在栈上 `[u8; 18]` 生成，零堆分配；先查内置高频技术词表，
//!   再查辅助英文词典，兼顾有无外部 `aux.dict.bin` 环境。
//! - **代价与局限**：仅覆盖 1-edit 替换/换位/重键去重，不覆盖多处错误或超短词（`< 4` 字节）。

use crate::custom_phrase::EnglishSuggestionManager;
use crate::syllables::can_segment_into_syllables_unbounded;

/// 判断两小写 ASCII 字母在标准 QWERTY 键盘上是否物理相邻
#[inline]
const fn is_qwerty_neighbor(a: u8, b: u8) -> bool {
    let neighbors: &[u8] = match a {
        b'q' => b"wa",
        b'w' => b"qeas",
        b'e' => b"wrsd",
        b'r' => b"etdf",
        b't' => b"ryfg",
        b'y' => b"tugh",
        b'u' => b"yijh",
        b'i' => b"uojk",
        b'o' => b"ipkl",
        b'p' => b"ol",
        b'a' => b"qwsz",
        b's' => b"awedxz",
        b'd' => b"serfcx",
        b'f' => b"drtgvc",
        b'g' => b"ftyhbv",
        b'h' => b"gyujnb",
        b'j' => b"huikmn",
        b'k' => b"jiolm",
        b'l' => b"kop",
        b'z' => b"asx",
        b'x' => b"zsdc",
        b'c' => b"xdfv",
        b'v' => b"cfgb",
        b'b' => b"vghn",
        b'n' => b"bhjm",
        b'm' => b"njk",
        _ => b"",
    };
    let mut i = 0;
    while i < neighbors.len() {
        if neighbors[i] == b {
            return true;
        }
        i += 1;
    }
    false
}

/// 在英文词典中零分配验证小写纠错变体是否精确命中，返回 `(词面, 词频)`
#[inline]
fn lookup_exact_english_word(cand: &str, eng: &EnglishSuggestionManager) -> Option<(String, u32)> {
    eng.lookup_exact_lowercase(cand)
        .map(|(word, freq)| (word.to_string(), freq.max(60_000)))
}

/// 更新最优纠错候选词
fn update_best_hit(best: &mut Option<(String, u32)>, cand: &str, eng: &EnglishSuggestionManager) {
    if let Some((word, freq)) = lookup_exact_english_word(cand, eng)
        && best.as_ref().is_none_or(|(_, bf)| freq > *bf)
    {
        *best = Some((word, freq));
    }
}

fn probe_transpositions(bytes: &[u8], eng: &EnglishSuggestionManager) -> Option<(String, u32)> {
    let len = bytes.len();
    let mut best = None;
    let mut buf = [0u8; 18];
    buf[..len].copy_from_slice(bytes);
    for i in 0..(len - 1) {
        if buf[i] == buf[i + 1] {
            continue;
        }
        buf.swap(i, i + 1);
        if let Ok(cand) = std::str::from_utf8(&buf[..len]) {
            update_best_hit(&mut best, cand, eng);
        }
        buf.swap(i, i + 1);
    }
    best
}

fn probe_dedup_repeats(bytes: &[u8], eng: &EnglishSuggestionManager) -> Option<(String, u32)> {
    let len = bytes.len();
    let mut best = None;
    let mut shrunk = [0u8; 18];
    for i in 0..(len - 1) {
        if bytes[i] == bytes[i + 1] {
            shrunk[..i].copy_from_slice(&bytes[..i]);
            shrunk[i..(len - 1)].copy_from_slice(&bytes[i + 1..]);
            if let Ok(cand) = std::str::from_utf8(&shrunk[..len - 1]) {
                update_best_hit(&mut best, cand, eng);
            }
        }
    }
    best
}

fn probe_neighbor_replacements(
    bytes: &[u8],
    eng: &EnglishSuggestionManager,
) -> Option<(String, u32)> {
    let len = bytes.len();
    let mut best = None;
    let mut buf = [0u8; 18];
    buf[..len].copy_from_slice(bytes);
    for i in 0..len {
        let orig = buf[i];
        for key in b'a'..=b'z' {
            if key != orig && is_qwerty_neighbor(orig, key) {
                buf[i] = key;
                if let Ok(cand) = std::str::from_utf8(&buf[..len]) {
                    update_best_hit(&mut best, cand, eng);
                }
            }
        }
        buf[i] = orig;
    }
    best
}

fn probe_double_consonant_shift(
    bytes: &[u8],
    eng: &EnglishSuggestionManager,
) -> Option<(String, u32)> {
    let len = bytes.len();
    let mut best = None;
    for i in 0..len.saturating_sub(2) {
        if bytes[i] != bytes[i + 1] {
            continue;
        }
        for j in (i + 2)..len {
            if bytes[j] != bytes[i]
                && (j + 1 >= len || bytes[j + 1] != bytes[j])
                && (j == 0 || bytes[j - 1] != bytes[j])
            {
                let mut tmp = [0u8; 18];
                let mut pos = 0usize;
                for (k, &b) in bytes.iter().enumerate() {
                    if k == i {
                        continue;
                    }
                    tmp[pos] = b;
                    pos += 1;
                    if k == j {
                        tmp[pos] = b;
                        pos += 1;
                    }
                }
                if pos == len
                    && let Ok(cand) = std::str::from_utf8(&tmp[..len])
                {
                    update_best_hit(&mut best, cand, eng);
                }
            }
        }
    }
    best
}

fn probe_missing_insertions(bytes: &[u8], eng: &EnglishSuggestionManager) -> Option<(String, u32)> {
    let len = bytes.len();
    if !(5..=17).contains(&len) {
        return None;
    }
    let mut best = None;
    let mut expanded = [0u8; 18];
    for i in 1..len {
        expanded[..i].copy_from_slice(&bytes[..i]);
        expanded[(i + 1)..=len].copy_from_slice(&bytes[i..]);
        for key in b'a'..=b'z' {
            expanded[i] = key;
            if let Ok(cand) = std::str::from_utf8(&expanded[..=len]) {
                update_best_hit(&mut best, cand, eng);
            }
        }
    }
    best
}

/// 尝试对未命中英文词库的片段执行 1-edit 拼写纠错探测
///
/// 返回得分最高的纠错结果 `(正确英文词, 提权词频)`；若片段本身为合法拼音或未命中则返回 `None`。
pub(super) fn probe_english_typo_correction(
    raw_slice: &str,
    eng: &EnglishSuggestionManager,
) -> Option<(String, u32)> {
    if eng.is_empty() {
        return None;
    }
    let bytes = raw_slice.as_bytes();
    let len = bytes.len();
    if !(4..=18).contains(&len)
        || !bytes.iter().all(u8::is_ascii_lowercase)
        || can_segment_into_syllables_unbounded(raw_slice)
        || lookup_exact_english_word(raw_slice, eng).is_some()
    {
        return None;
    }
    probe_transpositions(bytes, eng)
        .or_else(|| probe_dedup_repeats(bytes, eng))
        .or_else(|| probe_neighbor_replacements(bytes, eng))
        .or_else(|| probe_double_consonant_shift(bytes, eng))
        .or_else(|| probe_missing_insertions(bytes, eng))
}
