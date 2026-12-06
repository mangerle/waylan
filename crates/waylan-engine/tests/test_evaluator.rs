use chrono::{Local, TimeZone};
use waylan_engine::extensions::evaluator::*;

#[test]
fn test_date_evaluator_riqi() {
    let cand = DateTimeEvaluator::try_evaluate("riqi").expect("应匹配日期");
    assert!(cand.text.contains("年"));
    assert!(cand.is_expandable);
    assert_eq!(cand.sub_candidates.len(), 7);
    assert_eq!(cand.text, cand.sub_candidates[0]);
}

#[test]
fn test_date_evaluator_shijian() {
    let cand = DateTimeEvaluator::try_evaluate("shijian").expect("应匹配时间");
    assert!(cand.text.contains(':'));
    assert!(cand.is_expandable);
    assert!(!cand.sub_candidates.is_empty());
    assert_eq!(cand.text, cand.sub_candidates[0]);
}

#[test]
fn test_chinese_date_format() {
    let fake = Local.with_ymd_and_hms(2026, 10, 9, 16, 3, 26).unwrap();
    let subs = DateTimeEvaluator::format_date_formats(fake);
    assert_eq!(subs[0], "2026年10月9日");
    assert_eq!(subs[1], "20261009");
    assert_eq!(subs[2], "2026-10-09");
    assert_eq!(subs[3], "2026/10/09");
    assert_eq!(subs[4], "2026.10.09");
    assert_eq!(subs[5], "二〇二六年十月九日");
    assert_eq!(subs[6], "丙午[马]年八月廿九");
}

#[test]
fn test_datetime_formats() {
    let fake = Local.with_ymd_and_hms(2026, 10, 9, 16, 3, 26).unwrap();
    let subs = DateTimeEvaluator::format_datetime_formats(fake);
    assert_eq!(subs[0], "2026年10月9日16:03:26");
    assert_eq!(subs[1], "2026-10-09 16:03:26");
    assert_eq!(subs[2], "20261009160326");
    assert_eq!(subs[3], "16:03:26");
}

#[test]
fn test_financial_evaluator() {
    // 1. 常见带角分金额
    let cands = FinancialEvaluator::try_evaluate("12345.67").expect("应解析金额");
    assert_eq!(cands[0].text, "壹万贰仟叁佰肆拾伍元陆角柒分");
    assert_eq!(cands[0].comment.as_deref(), None);
    assert_eq!(cands[1].text, "壹万贰仟叁佰肆拾伍点陆柒");
    assert_eq!(cands[2].text, "12,345.67");

    // 2. 整数金额（带整）
    let cands_int = FinancialEvaluator::try_evaluate("1005").expect("应解析整数");
    assert_eq!(cands_int[0].text, "壹仟零伍元整");
    assert_eq!(cands_int[1].text, "壹仟零伍");

    // 3. 亿级金额与零处理
    let cands_billion = FinancialEvaluator::try_evaluate("100000000").expect("应解析亿级");
    assert_eq!(cands_billion[0].text, "壹亿元整");

    // 4. 纯角分小数
    let cands_frac = FinancialEvaluator::try_evaluate("0.5").expect("应解析角");
    assert_eq!(cands_frac[0].text, "伍角整");
    let cands_fen = FinancialEvaluator::try_evaluate("0.05").expect("应解析分");
    assert_eq!(cands_fen[0].text, "伍分");

    // 5. 零元整
    let cands_zero = FinancialEvaluator::try_evaluate("0").expect("应解析零");
    assert_eq!(cands_zero[0].text, "零元整");
}

#[test]
fn test_custom_phrase_dynamic_macro_expansion() {
    let mut manager = waylan_algo::custom_phrase::CustomPhraseManager::new();
    manager.set_macro_expander(std::sync::Arc::new(
        waylan_engine::extensions::DynamicMacroExpander,
    ));
    manager.parse_content(
        "dt=#date\n\
         cn_dt=#date(YYYY年MM月DD日)\n\
         tm=#time(HH:mm)\n\
         sig=签名：\\n#date\\n#time",
    );

    let now = chrono::Local::now();

    let dt_cands = manager.lookup("dt");
    assert_eq!(dt_cands.len(), 1);
    assert_eq!(dt_cands[0].text, now.format("%Y-%m-%d").to_string());

    let cn_cands = manager.lookup("cn_dt");
    assert_eq!(cn_cands.len(), 1);
    assert_eq!(cn_cands[0].text, now.format("%Y年%m月%d日").to_string());

    let tm_cands = manager.lookup("tm");
    assert_eq!(tm_cands.len(), 1);
    assert_eq!(tm_cands[0].text, now.format("%H:%M").to_string());

    let sig_cands = manager.lookup("sig");
    assert_eq!(sig_cands.len(), 1);
    assert!(sig_cands[0].text.starts_with("签名：\n"));
    assert!(
        sig_cands[0]
            .text
            .contains(&now.format("%Y-%m-%d").to_string())
    );
}

#[test]
fn test_engine_v_mode() {
    let mut engine = waylan_algo::AlgoEngine::with_sample_data(waylan_algo::AlgoConfig::default());
    waylan_engine::extensions::attach_standard_extensions(&mut engine);
    for ch in "v20*5".chars() {
        engine.push_char(ch);
    }

    let candidates = engine.candidates();
    assert!(!candidates.is_empty());
    assert_eq!(candidates[0].text, "100");

    let (text, remaining) = engine.select_candidate(0, 1_700_000_000).expect("选词");
    assert_eq!(text, "100");
    assert_eq!(remaining, 0);
    assert!(engine.raw_input().is_empty());
}

#[test]
fn test_engine_dynamic_date_expand_and_select() {
    let mut engine = waylan_algo::AlgoEngine::with_sample_data(waylan_algo::AlgoConfig::default());
    waylan_engine::extensions::attach_standard_extensions(&mut engine);
    for ch in "riqi".chars() {
        engine.push_char(ch);
    }

    let candidates = engine.candidates();
    assert!(candidates.len() >= 2);
    assert!(candidates[1].text.contains('年'));
    assert!(candidates[1].is_expandable);
    assert_eq!(candidates[1].sub_candidates.len(), 7);

    let (chosen_text, remaining) = engine.select_expanded_item(1, 2).expect("选择连字符日期");
    assert!(chosen_text.contains('-'));
    assert_eq!(remaining, 0);
}
