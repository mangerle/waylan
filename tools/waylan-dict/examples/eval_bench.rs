//! 微澜统一离线量化评测、基线回归对比与逐键探针工具
//!
//! 默认加载 `data/eval/dev_suite.tsv` 与 `data/eval/blind_holdout.tsv` 全量评测集，
//! 若存在基线文件（默认 `target/eval_baseline.tsv`），自动输出提升/持平/退化对比报告。

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use waylan_algo::{AlgoConfig, AlgoEngine, ScoringWeights};
use waylan_dict::{CompactMmapBigram, LexiconTable, load_auxiliary_managers_from_paths};
use waylan_dict_cli::eval_bench::{
    EvalCase, EvalCaseResult, EvalSummary, TrainConfig, parse_eval_tsv, run_eval, run_probe,
    train_weights_softmax,
};

const DEFAULT_BASELINE_PATH: &str = "data/eval/baseline.tsv";

#[derive(Debug, Clone)]
struct SuiteInput {
    name: String,
    cases: Vec<EvalCase>,
}

#[derive(Debug, Clone)]
struct BaselineRecord {
    best_rank: Option<usize>,
    top1_text: String,
}

type BaselineKey = (String, String, String, String);
type BaselineMap = HashMap<BaselineKey, BaselineRecord>;

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|pos| args.get(pos + 1))
        .map(String::as_str)
}

fn resolve_data_file(rel: &str) -> Option<PathBuf> {
    let p1 = Path::new("data").join(rel);
    if p1.exists() {
        return Some(p1);
    }
    let p2 = Path::new("../../data").join(rel);
    if p2.exists() {
        return Some(p2);
    }
    None
}

fn load_suite_file(name: &str, path: &Path) -> Result<SuiteInput, String> {
    let content = fs::read_to_string(path)
        .map_err(|e| format!("读取评测集文件 {} 失败: {e}", path.display()))?;
    let cases = parse_eval_tsv(&content);
    if cases.is_empty() {
        return Err(format!("评测集文件 {} 中未解析出有效用例", path.display()));
    }
    Ok(SuiteInput {
        name: name.to_string(),
        cases,
    })
}

fn load_suites(args: &[String]) -> Result<Vec<SuiteInput>, String> {
    if let Some(custom_path) = arg_value(args, "--cases") {
        let suite = load_suite_file(custom_path, Path::new(custom_path))?;
        return Ok(vec![suite]);
    }
    let mode = arg_value(args, "--suite").unwrap_or("all");
    let targets: &[(&str, &str)] = match mode {
        "dev" => &[("dev_suite", "eval/dev_suite.tsv")],
        "blind" => &[("blind_holdout", "eval/blind_holdout.tsv")],
        "contextual" => &[("contextual_suite", "eval/contextual_suite.tsv")],
        "all" => &[
            ("dev_suite", "eval/dev_suite.tsv"),
            ("blind_holdout", "eval/blind_holdout.tsv"),
            ("contextual_suite", "eval/contextual_suite.tsv"),
        ],
        other => {
            return Err(format!(
                "不支持的 --suite 参数: {other}（可选: dev | blind | contextual | all）"
            ));
        }
    };

    let mut suites = Vec::with_capacity(targets.len());
    for &(name, rel) in targets {
        let path = resolve_data_file(rel)
            .ok_or_else(|| format!("未找到 data/{rel}，请在仓库根目录运行"))?;
        suites.push(load_suite_file(name, &path)?);
    }
    Ok(suites)
}

fn load_engine(args: &[String]) -> Result<AlgoEngine, String> {
    let base_path = resolve_data_file("base.dict.bin")
        .ok_or_else(|| "未找到 data/base.dict.bin，请在仓库根目录运行".to_string())?;
    let t0 = Instant::now();
    let mut table =
        LexiconTable::load_binary(&base_path).map_err(|e| format!("打开主词典失败: {e}"))?;
    if let Some(bigram_path) = resolve_data_file("bigram.table.bin") {
        let bigram =
            CompactMmapBigram::open(&bigram_path).map_err(|e| format!("打开 Bigram 失败: {e}"))?;
        table.compact_bigram = Some(bigram);
    }
    let aux_mgrs = resolve_data_file("aux.dict.bin")
        .map(|aux_path| load_auxiliary_managers_from_paths(&[aux_path]));
    println!(
        "词库加载耗时: {:.2} ms",
        t0.elapsed().as_secs_f64() * 1000.0
    );

    let mut cfg = AlgoConfig::default();
    if let Some(wpath) = arg_value(args, "--weights") {
        let content = fs::read_to_string(wpath).map_err(|e| format!("读取权重文件失败: {e}"))?;
        cfg.scoring_weights = ScoringWeights::from_kv_str(&content)?;
    }
    let mut engine = AlgoEngine::new(table, cfg);
    if let Some((en, sym)) = aux_mgrs {
        engine.resources_mut().set_suggestion_managers(en, sym);
    }
    Ok(engine)
}

fn run_train_mode(engine: &mut AlgoEngine, args: &[String], cases: &[EvalCase]) {
    let report = train_weights_softmax(engine, cases, &TrainConfig::default());
    println!(
        "Softmax 权重训练完成: loss {:.4} -> {:.4}, Top-1 {}/{} -> {}/{}",
        report.initial_loss,
        report.final_loss,
        report.initial_top1,
        cases.len(),
        report.final_top1,
        cases.len()
    );
    let kv_text = report.best_weights.to_kv_string();
    println!("最优权重:\n{kv_text}");
    if let Some(out_path) = arg_value(args, "--weights-out") {
        if let Err(e) = fs::write(out_path, kv_text) {
            eprintln!("写入权重文件失败: {e}");
        } else {
            println!("已保存权重至 {out_path}");
        }
    }
}

fn run_probe_mode(engine: &mut AlgoEngine, suites: &[SuiteInput]) {
    for suite in suites {
        let probes = run_probe(engine, &suite.cases, 10);
        let disappeared_count = probes.iter().filter(|p| p.disappeared).count();
        println!(
            "[{}] 逐键探针完成: 共 {} 条, 出现中途消失退化 {} 条",
            suite.name,
            probes.len(),
            disappeared_count
        );
        for p in probes.iter().filter(|p| p.disappeared).take(20) {
            println!("  [退化] {} -> {:?}", p.input, p.expected);
            for step in &p.steps {
                println!(
                    "    {} => rank={:?}, top1={}",
                    step.prefix, step.rank, step.top1_text
                );
            }
        }
    }
}

fn load_baseline(path: &Path) -> Option<BaselineMap> {
    let content = fs::read_to_string(path).ok()?;
    let mut map = HashMap::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line
            .trim_end_matches(&['\r', '\n'][..])
            .split('\t')
            .collect();
        if cols.len() < 6 {
            continue;
        }
        let best_rank = cols[4].trim().parse::<usize>().ok();
        map.insert(
            (
                cols[0].to_string(),
                cols[1].to_string(),
                cols[2].to_string(),
                cols[3].to_string(),
            ),
            BaselineRecord {
                best_rank,
                top1_text: cols[5].to_string(),
            },
        );
    }
    Some(map)
}

fn save_baseline(path: &Path, entries: &[(&str, &EvalSummary)]) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("创建基线目录失败: {e}"))?;
    }
    let mut buf = String::from("# suite\tcategory\tleft_ctx\tinput\tbest_rank\ttop1_text\n");
    for (suite_name, summary) in entries {
        for r in &summary.results {
            let rank_str = r
                .best_rank
                .map_or_else(|| "none".to_string(), |v| v.to_string());
            let clean_ctx = r.left_ctx.replace(['\t', '\n', '\r'], " ");
            let clean_top1 = r.top1_text.replace(['\t', '\n', '\r'], " ");
            buf.push_str(&format!(
                "{suite_name}\t{}\t{clean_ctx}\t{}\t{rank_str}\t{clean_top1}\n",
                r.category, r.input
            ));
        }
    }
    fs::write(path, buf).map_err(|e| format!("写入基线文件 {} 失败: {e}", path.display()))
}

fn pct(hits: usize, total: usize) -> f64 {
    if total == 0 {
        0.0
    } else {
        hits as f64 * 100.0 / total as f64
    }
}

fn print_suite_summary(name: &str, summary: &EvalSummary) {
    println!("\n=== [{name}] 评测汇总 ({} 条常规用例) ===", summary.total);
    println!(
        "  Top-1 : {}/{} ({:.2}%)",
        summary.top1_hits,
        summary.total,
        pct(summary.top1_hits, summary.total)
    );
    println!(
        "  Top-3 : {}/{} ({:.2}%)",
        summary.top3_hits,
        summary.total,
        pct(summary.top3_hits, summary.total)
    );
    println!(
        "  Top-10: {}/{} ({:.2}%)",
        summary.top10_hits,
        summary.total,
        pct(summary.top10_hits, summary.total)
    );
    if summary.rare_total > 0 {
        println!(
            "  生僻单字全量召回 (single_char_rare): {}/{} ({:.2}%)",
            summary.rare_recalled,
            summary.rare_total,
            pct(summary.rare_recalled, summary.rare_total)
        );
    }
    println!(
        "  平均耗时: {:.1} us | P99 耗时: {} us",
        summary.avg_us, summary.p99_us
    );
    if !summary.category_stats.is_empty() {
        println!("  分场景统计:");
        for stat in &summary.category_stats {
            println!(
                "    {:<28} Top-1 {:>4}/{:<4} ({:>5.1}%) | Top-3 {:>4}/{:<4} ({:>5.1}%)",
                stat.category,
                stat.top1_hits,
                stat.total,
                pct(stat.top1_hits, stat.total),
                stat.top3_hits,
                stat.total,
                pct(stat.top3_hits, stat.total),
            );
        }
    }
}

fn print_baseline_diff(name: &str, summary: &EvalSummary, baseline: &BaselineMap) {
    let mut matched = 0usize;
    let mut base_top1 = 0usize;
    let mut curr_top1 = 0usize;
    let mut improved: Vec<(&EvalCaseResult, &BaselineRecord)> = Vec::new();
    let mut regressed: Vec<(&EvalCaseResult, &BaselineRecord)> = Vec::new();
    let mut by_cat: BTreeMap<&str, (usize, usize, usize)> = BTreeMap::new();

    for r in &summary.results {
        if r.category == "single_char_rare" {
            continue;
        }
        let key = (
            name.to_string(),
            r.category.clone(),
            r.left_ctx.clone(),
            r.input.clone(),
        );
        let Some(prev) = baseline.get(&key) else {
            continue;
        };
        matched += 1;
        let prev_is_top1 = prev.best_rank == Some(1);
        let curr_is_top1 = r.best_rank == Some(1);
        if prev_is_top1 {
            base_top1 += 1;
        }
        if curr_is_top1 {
            curr_top1 += 1;
        }
        let cat_entry = by_cat.entry(r.category.as_str()).or_insert((0, 0, 0));
        cat_entry.0 += 1;
        if !prev_is_top1 && curr_is_top1 {
            cat_entry.1 += 1;
            improved.push((r, prev));
        } else if prev_is_top1 && !curr_is_top1 {
            cat_entry.2 += 1;
            regressed.push((r, prev));
        }
    }

    if matched == 0 {
        println!("  [基线对比] 未匹配到历史基线条目，跳过对比。");
        return;
    }

    let prev_pct = pct(base_top1, matched);
    let curr_pct = pct(curr_top1, matched);
    let delta_pct = curr_pct - prev_pct;
    let verdict = if delta_pct > 0.001 {
        "整体提升"
    } else if delta_pct < -0.001 {
        "整体退化"
    } else if improved.is_empty() && regressed.is_empty() {
        "完全持平"
    } else {
        "总分持平（内部存在互换）"
    };

    println!(
        "  [基线对比 - {verdict}] 匹配 {matched} 条: Top-1 {prev_pct:.2}% -> {curr_pct:.2}% ({delta_pct:+.2}%, 提升 +{} / 退化 -{})",
        improved.len(),
        regressed.len()
    );
    for (cat, (total, imp, reg)) in &by_cat {
        if *imp > 0 || *reg > 0 {
            println!("    变化场景 {cat} ({total} 条): 提升 +{imp}, 退化 -{reg}");
        }
    }
    for (r, prev) in regressed.iter().take(15) {
        println!(
            "    [退化] [{}] ctx=\"{}\" {} => 期望 {:?} | 原#1=\"{}\" -> 现#1=\"{}\" (现排名={:?})",
            r.category, r.left_ctx, r.input, r.expected, prev.top1_text, r.top1_text, r.best_rank
        );
    }
    for (r, prev) in improved.iter().take(15) {
        println!(
            "    [提升] [{}] ctx=\"{}\" {} => 期望 {:?} | 原#1=\"{}\" (原排名={:?}) -> 现#1=\"{}\"",
            r.category,
            r.left_ctx,
            r.input,
            r.expected,
            prev.top1_text,
            prev.best_rank,
            r.top1_text
        );
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let suites = match load_suites(&args) {
        Ok(s) => s,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    };
    let mut engine = match load_engine(&args) {
        Ok(e) => e,
        Err(msg) => {
            eprintln!("{msg}");
            std::process::exit(1);
        }
    };

    if args.iter().any(|a| a == "--train") {
        let all_cases: Vec<EvalCase> = suites.iter().flat_map(|s| s.cases.clone()).collect();
        run_train_mode(&mut engine, &args, &all_cases);
        return;
    }
    if args.iter().any(|a| a == "--probe") {
        run_probe_mode(&mut engine, &suites);
        return;
    }

    let baseline_path = if let Some(custom) = arg_value(&args, "--baseline") {
        PathBuf::from(custom)
    } else {
        resolve_data_file("eval/baseline.tsv")
            .unwrap_or_else(|| PathBuf::from(DEFAULT_BASELINE_PATH))
    };
    let baseline = if args.iter().any(|a| a == "--no-diff") {
        None
    } else {
        load_baseline(&baseline_path)
    };

    let mut summaries = Vec::with_capacity(suites.len());
    for suite in &suites {
        let summary = run_eval(&mut engine, &suite.cases);
        print_suite_summary(&suite.name, &summary);
        if let Some(ref base) = baseline {
            print_baseline_diff(&suite.name, &summary, base);
        }
        summaries.push((suite.name.as_str(), summary));
    }

    if baseline.is_none() && !args.iter().any(|a| a == "--save-baseline") {
        println!(
            "\n提示: 尚未检测到基线文件 {}，可执行 `--save-baseline` 保存当前结果用于后续回归对比。",
            baseline_path.display()
        );
    }
    if args.iter().any(|a| a == "--save-baseline") {
        let refs: Vec<(&str, &EvalSummary)> = summaries.iter().map(|(n, s)| (*n, s)).collect();
        if let Err(e) = save_baseline(&baseline_path, &refs) {
            eprintln!("{e}");
            std::process::exit(1);
        }
        println!("\n已保存基线至 {}", baseline_path.display());
    }
}
