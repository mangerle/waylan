use super::*;
use waylan_algo::types::AlgoConfig;
use waylan_dict::table::LexiconTable;

#[test]
fn test_parse_eval_tsv_and_run_eval() {
    let tsv = "\
# 注释行
nihao\t你好
beijing\t北京|背景
";
    let cases = parse_eval_tsv(tsv);
    assert_eq!(cases.len(), 2);
    assert_eq!(cases[1].expected, vec!["北京", "背景"]);

    let mut table = LexiconTable::new();
    table.insert("ni'hao", "你好", 5000);
    table.insert("bei'jing", "北京", 5000);
    let mut engine = AlgoEngine::new(table, AlgoConfig::default());

    let summary = run_eval(&mut engine, &cases);
    assert_eq!(summary.total, 2);
    assert_eq!(summary.top1_hits, 2);
    assert_eq!(summary.top3_hits, 2);
    assert!(summary.misses.is_empty());

    let probes = run_probe(&mut engine, &cases, 10);
    assert_eq!(probes.len(), 2);
    assert_eq!(probes[0].steps.len(), 4);
    assert_eq!(probes[0].steps.last().and_then(|s| s.rank), Some(1));

    let loss = compute_softmax_loss(&mut engine, &cases, 50_000.0);
    assert!(loss >= 0.0);
    let report = train_weights_softmax(&mut engine, &cases, &TrainConfig::default());
    assert!(report.final_loss <= report.initial_loss + 1e-6);
}

#[test]
fn test_parse_5col_tsv_filters_scheme() {
    let tsv = "\
# category\tscheme\tleft_ctx\tkeys\texpected
daily_spoken\tfull\t今天\tnihao\t你好
shuangpin_xiaohe\txiaohe\t\tnh\t你好
";
    let cases = parse_eval_tsv(tsv);
    assert_eq!(cases.len(), 1);
    assert_eq!(cases[0].category, "daily_spoken");
    assert_eq!(cases[0].left_ctx, "今天");
    assert_eq!(cases[0].input, "nihao");
    assert_eq!(cases[0].expected, vec!["你好"]);
}
