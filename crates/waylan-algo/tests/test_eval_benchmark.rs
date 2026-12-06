use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::Instant;

use waylan_algo::AlgoEngine;
use waylan_algo::decoder::{
    BeamDecodeInput, BeamDecodeOptions, IncrementalBeamCache, LatticeOptions,
    PositionalBeamDecoder, SyllableLattice, compute_decode_config_sig,
};
use waylan_algo::types::AlgoConfig;
use waylan_dict::custom_phrase::AuxiliaryDict;
use waylan_dict::table::LexiconTable;

#[derive(Debug, Clone)]
struct EvalRow {
    category: String,
    pinyin: String,
    expected: String,
    left_ctx: String,
}

#[derive(Debug, Default)]
struct SuiteStats {
    total: usize,
    acc1: usize,
    hit5: usize,
    mrr_sum: f64,
    latencies_us: Vec<u64>,
}

impl SuiteStats {
    fn record(&mut self, rank: Option<usize>, latency_us: u64) {
        self.total += 1;
        if let Some(r) = rank {
            if r == 1 {
                self.acc1 += 1;
            }
            if r <= 5 {
                self.hit5 += 1;
            }
            self.mrr_sum += 1.0 / (r as f64);
        }
        self.latencies_us.push(latency_us);
    }

    fn summary(&self) -> (f64, f64, f64, u64, u64) {
        if self.total == 0 {
            return (0.0, 0.0, 0.0, 0, 0);
        }
        let n = self.total as f64;
        let mut sorted = self.latencies_us.clone();
        sorted.sort_unstable();
        let p50 = sorted[sorted.len() / 2];
        let p95_idx = (sorted.len() * 95 / 100).min(sorted.len() - 1);
        let p95 = sorted[p95_idx];
        (
            100.0 * (self.acc1 as f64) / n,
            100.0 * (self.hit5 as f64) / n,
            self.mrr_sum / n,
            p50,
            p95,
        )
    }
}

fn resolve_data_file(rel: &str) -> Option<std::path::PathBuf> {
    let p1 = Path::new("../../data").join(rel);
    if p1.exists() {
        return Some(p1);
    }
    let p2 = Path::new("data").join(rel);
    if p2.exists() {
        return Some(p2);
    }
    None
}

fn matches_expected(candidate: &str, expected: &str) -> bool {
    expected
        .split('|')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|exp| candidate.eq_ignore_ascii_case(exp))
}

fn load_eval_rows(rel: &str) -> Vec<EvalRow> {
    let Some(path) = resolve_data_file(rel) else {
        return Vec::new();
    };
    let content = fs::read_to_string(&path).expect("读取评测集文件失败");
    content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return None;
            }
            let parts: Vec<&str> = line
                .trim_end_matches(&['\r', '\n'][..])
                .split('\t')
                .collect();
            if parts.len() >= 5 {
                if parts[1].trim() != "full" {
                    return None;
                }
                return Some(EvalRow {
                    category: parts[0].trim().to_string(),
                    left_ctx: parts[2].trim().to_string(),
                    pinyin: parts[3].trim().to_string(),
                    expected: parts[4].trim().to_string(),
                });
            }
            if parts.len() < 3 {
                return None;
            }
            Some(EvalRow {
                category: parts[0].trim().to_string(),
                pinyin: parts[1].trim().to_string(),
                expected: parts[2].trim().to_string(),
                left_ctx: String::new(),
            })
        })
        .collect()
}

fn build_real_engine() -> Option<AlgoEngine> {
    let dict_path = resolve_data_file("base.dict.bin")?;
    let table = LexiconTable::load_binary(&dict_path).expect("加载 base.dict.bin 失败");
    let mut engine = AlgoEngine::new(table, AlgoConfig::default());
    if let Some(aux_path) = resolve_data_file("aux.dict.bin")
        && let Ok(aux) = AuxiliaryDict::load_from_file(&aux_path)
    {
        engine.load_auxiliary_dict(aux);
    }
    Some(engine)
}

fn eval_suite(engine: &mut AlgoEngine, name: &str, rows: &[EvalRow]) {
    let mut overall = SuiteStats::default();
    let mut code_switch = SuiteStats::default();
    let mut no_hijack = SuiteStats::default();
    let mut full_sent = SuiteStats::default();
    let mut rare_total = 0usize;
    let mut rare_reachable = 0usize;

    for row in rows {
        if row.category == "incremental_cross" || row.category == "adaptive_context" {
            continue;
        }
        engine.reset();
        engine.clear_commit_context();
        engine.set_active_app(None);
        engine.set_surrounding_prefix((!row.left_ctx.is_empty()).then_some(row.left_ctx.as_str()));
        let t0 = Instant::now();
        for ch in row.pinyin.chars() {
            engine.push_char(ch);
        }
        let elapsed_us = t0.elapsed().as_micros() as u64;
        let cands = engine.candidates();
        let rank = cands
            .iter()
            .position(|c| matches_expected(&c.text, &row.expected))
            .map(|i| i + 1);

        if row.category == "single_char_rare" {
            rare_total += 1;
            if rank.is_some() {
                rare_reachable += 1;
            }
            continue;
        }

        overall.record(rank, elapsed_us);
        match row.category.as_str() {
            "full_sentence" => full_sent.record(rank, elapsed_us),
            "code_switch" => code_switch.record(rank, elapsed_us),
            "pinyin_no_hijack" => no_hijack.record(rank, elapsed_us),
            _ => {}
        }
    }

    let (o_acc1, o_hit5, o_mrr, o_p50, o_p95) = overall.summary();
    let (f_acc1, f_hit5, _, _, _) = full_sent.summary();
    let (c_acc1, c_hit5, _, _, _) = code_switch.summary();
    let (h_acc1, h_hit5, _, _, _) = no_hijack.summary();

    println!(
        "=== [{name}] 评测汇总 (非单字 {total} 条) ===",
        total = overall.total
    );
    println!(
        "  总计: Acc@1={o_acc1:.2}% Hit@5={o_hit5:.2}% MRR={o_mrr:.4} | 整句p50={o_p50}us p95={o_p95}us"
    );
    println!(
        "  full_sentence ({}): Acc@1={f_acc1:.2}% Hit@5={f_hit5:.2}%",
        full_sent.total
    );
    println!(
        "  code_switch   ({}): Acc@1={c_acc1:.2}% Hit@5={c_hit5:.2}%",
        code_switch.total
    );
    println!(
        "  no_hijack     ({}): Acc@1={h_acc1:.2}% Hit@5={h_hit5:.2}%",
        no_hijack.total
    );
    let rare_pct = if rare_total == 0 {
        0.0
    } else {
        100.0 * (rare_reachable as f64) / (rare_total as f64)
    };
    println!("  single_char_rare: 可达 {rare_reachable}/{rare_total} ({rare_pct:.2}%)");
}

fn eval_incremental_cache_equivalence(rows: &[EvalRow]) -> (usize, usize) {
    let Some(dict_path) = resolve_data_file("base.dict.bin") else {
        return (0, 0);
    };
    let table = LexiconTable::load_binary(&dict_path).expect("加载 base.dict.bin 失败");
    let lattice_opts = LatticeOptions {
        enable_mixed_jianpin: true,
        enable_typo_edges: true,
        ..Default::default()
    };
    let beam_opts = BeamDecodeOptions::default();
    let config_sig = compute_decode_config_sig(0, true, true, &beam_opts);

    let mut total_steps = 0usize;
    let mut exact_steps = 0usize;
    for row in rows.iter().filter(|r| r.category == "incremental_cross") {
        let mut cache = IncrementalBeamCache::new();
        // 逐字节追加
        for end in 1..=row.pinyin.len() {
            let prefix = &row.pinyin[..end];
            let lattice = SyllableLattice::build(prefix, &lattice_opts);
            let cold = PositionalBeamDecoder::decode(&lattice, &table, None, &beam_opts);
            let hot = PositionalBeamDecoder::decode_with_cache(
                BeamDecodeInput {
                    lattice: &lattice,
                    table: &table,
                    adaptive: None,
                    options: &beam_opts,
                },
                &mut cache,
                config_sig,
            );
            total_steps += 1;
            let cold_top = cold
                .sentences
                .iter()
                .map(|s| (&s.text, s.score))
                .collect::<Vec<_>>();
            let hot_top = hot
                .sentences
                .iter()
                .map(|s| (&s.text, s.score))
                .collect::<Vec<_>>();
            if cold_top == hot_top && cold.whole_words.len() == hot.whole_words.len() {
                exact_steps += 1;
            }
        }
        // 逐字节退格
        for end in (1..row.pinyin.len()).rev() {
            let prefix = &row.pinyin[..end];
            let lattice = SyllableLattice::build(prefix, &lattice_opts);
            let cold = PositionalBeamDecoder::decode(&lattice, &table, None, &beam_opts);
            let hot = PositionalBeamDecoder::decode_with_cache(
                BeamDecodeInput {
                    lattice: &lattice,
                    table: &table,
                    adaptive: None,
                    options: &beam_opts,
                },
                &mut cache,
                config_sig,
            );
            total_steps += 1;
            let cold_top = cold
                .sentences
                .iter()
                .map(|s| (&s.text, s.score))
                .collect::<Vec<_>>();
            let hot_top = hot
                .sentences
                .iter()
                .map(|s| (&s.text, s.score))
                .collect::<Vec<_>>();
            if cold_top == hot_top && cold.whole_words.len() == hot.whole_words.len() {
                exact_steps += 1;
            }
        }
    }
    (exact_steps, total_steps)
}

#[test]
fn test_eval_suites_zero_overlap_and_benchmark() {
    let dev = load_eval_rows("eval/dev_suite.tsv");
    let blind = load_eval_rows("eval/blind_holdout.tsv");
    assert!(!dev.is_empty(), "dev_suite.tsv 不能为空");
    assert!(!blind.is_empty(), "blind_holdout.tsv 不能为空");

    // 严格去污染校验：
    // - 无上下文用例：Dev 与 Blind Holdout 间 0% 拼音/目标重合
    // - 带上下文用例：(left_ctx, pinyin) 组合 0% 重合
    let dev_noctx_py: HashSet<&str> = dev
        .iter()
        .filter(|r| r.left_ctx.is_empty())
        .map(|r| r.pinyin.as_str())
        .collect();
    let dev_noctx_exp: HashSet<&str> = dev
        .iter()
        .filter(|r| r.left_ctx.is_empty())
        .map(|r| r.expected.as_str())
        .collect();
    let dev_ctx_pairs: HashSet<(&str, &str)> = dev
        .iter()
        .filter(|r| !r.left_ctx.is_empty())
        .map(|r| (r.left_ctx.as_str(), r.pinyin.as_str()))
        .collect();
    for row in &blind {
        if row.left_ctx.is_empty() {
            assert!(
                !dev_noctx_py.contains(row.pinyin.as_str()),
                "Blind Holdout 无上下文用例存在与 Dev 重合的拼音: {}",
                row.pinyin
            );
            assert!(
                !dev_noctx_exp.contains(row.expected.as_str()),
                "Blind Holdout 无上下文用例存在与 Dev 重合的目标文本: {}",
                row.expected
            );
        } else {
            assert!(
                !dev_ctx_pairs.contains(&(row.left_ctx.as_str(), row.pinyin.as_str())),
                "Blind Holdout 带上下文用例存在与 Dev 重合的 (left_ctx, pinyin): ({}, {})",
                row.left_ctx,
                row.pinyin
            );
        }
    }

    let Some(mut engine) = build_real_engine() else {
        println!("未检测到 data/base.dict.bin，跳过大词典评测");
        return;
    };

    eval_suite(&mut engine, "Dev Suite", &dev);
    eval_suite(&mut engine, "Blind Holdout", &blind);

    let (dev_eq, dev_steps) = eval_incremental_cache_equivalence(&dev);
    let (blind_eq, blind_steps) = eval_incremental_cache_equivalence(&blind);
    println!(
        "=== [增量束缓存冷热逐字节等价性] Dev: {dev_eq}/{dev_steps} ({:.2}%), Blind: {blind_eq}/{blind_steps} ({:.2}%) ===",
        100.0 * (dev_eq as f64) / (dev_steps.max(1) as f64),
        100.0 * (blind_eq as f64) / (blind_steps.max(1) as f64),
    );

    eval_adaptive_context_and_negative_feedback(&mut engine);
}

fn eval_adaptive_context_and_negative_feedback(engine: &mut AlgoEngine) {
    let mut app_hits = 0usize;
    let mut app_total = 0usize;
    let t0 = 1_700_000_000u64;

    let app_cases = [
        ("code", "daima", "代码"),
        ("code", "jiekou", "接口"),
        ("alacritty", "bianyi", "编译"),
        ("code", "ceshi", "测试"),
        ("obsidian", "wendang", "文档"),
    ];
    for (app, py, expected) in app_cases {
        app_total += 1;
        engine.reset();
        engine.clear_commit_context();
        engine.set_active_app(Some(app));
        for ch in py.chars() {
            engine.push_char(ch);
        }
        if let Some(idx) = engine.candidates().iter().position(|c| c.text == expected) {
            engine.select_candidate(idx, t0);
        }
        // 切换回同宿主应用重输入，验证预期词稳居首位
        engine.reset();
        engine.set_active_app(Some("other_unrelated_app"));
        engine.set_active_app(Some(app));
        for ch in py.chars() {
            engine.push_char(ch);
        }
        if engine.candidates().first().map(|c| c.text.as_str()) == Some(expected) {
            app_hits += 1;
        }
    }

    // 退格负反馈验证：连续两次对首位候选触发负反馈后，原首位词必须明显降权让位
    engine.reset();
    engine.clear_commit_context();
    engine.set_active_app(None);
    for ch in "ceshi".chars() {
        engine.push_char(ch);
    }
    let orig_top = engine
        .candidates()
        .first()
        .map(|c| c.text.clone())
        .unwrap_or_default();
    let orig_py = engine
        .candidates()
        .first()
        .map(|c| c.pinyin.clone())
        .unwrap_or_else(|| "ce'shi".to_string());
    engine.record_negative_feedback(&orig_py, &orig_top, t0 + 10);
    engine.record_negative_feedback("ceshi", &orig_top, t0 + 10);
    engine.reset();
    for ch in "ceshi".chars() {
        engine.push_char(ch);
    }
    let new_top = engine
        .candidates()
        .first()
        .map(|c| c.text.clone())
        .unwrap_or_default();
    let neg_demoted = !orig_top.is_empty() && new_top != orig_top;
    println!(
        "=== [宿主应用亲和度与退格负反馈] 应用亲和命中: {app_hits}/{app_total}, 退格负反馈首位让位: {neg_demoted} ({orig_top} -> {new_top}) ==="
    );
    assert_eq!(app_hits, app_total, "宿主应用亲和度学习后应稳居首位");
    assert!(neg_demoted, "退格负反馈后原首位词应降权让位");

    // 英文 1-edit 拼写自动纠错（bangworeivewzhege -> 帮我review这个，且保留原词）
    engine.reset();
    engine.clear_commit_context();
    for ch in "bangworeivewzhege".chars() {
        engine.push_char(ch);
    }
    let typo_texts: Vec<&str> = engine
        .candidates()
        .iter()
        .map(|c| c.text.as_str())
        .collect();
    assert!(
        typo_texts
            .iter()
            .any(|t| t.eq_ignore_ascii_case("帮我review这个")),
        "英文 1-edit 纠错应产出 帮我review这个，实际: {:?}",
        &typo_texts[..typo_texts.len().min(5)]
    );
}
