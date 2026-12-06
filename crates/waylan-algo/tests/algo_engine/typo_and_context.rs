//! 算法引擎上下文联想、空间相邻键位容错与拼写纠错集成测试

use waylan_algo::AlgoEngine;
use waylan_algo::types::{AlgoConfig, CandidateTier};

#[test]
fn test_engine_commit_context_association() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    // 插入具有同音竞争的词条："shi'jian" => "事件"（静态分 14,000）与 "时间"（静态分 10,000）
    engine.table_mut().insert("shi'jian", "事件", 14_000);
    engine.table_mut().insert("shi'jian", "时间", 10_000);

    // 1. 在无上屏历史上下文时，输入 shijian 优先命中静态分更高的“事件”
    for ch in "shijian".chars() {
        engine.push_char(ch);
    }
    assert_eq!(engine.candidates()[0].text, "事件");
    engine.reset();
    assert!(engine.last_commit_context().is_none());

    // 2. 通过一次真实连选“北京”->“时间”建立二元上下文亲和关系
    for ch in "beijing".chars() {
        engine.push_char(ch);
    }
    let (committed, remaining) = engine.select_candidate(0, 1_700_000_000).expect("选中北京");
    assert_eq!(committed, "北京");
    assert_eq!(remaining, 0);
    assert_eq!(engine.last_commit_context(), Some("北京"));

    for ch in "shijian".chars() {
        engine.push_char(ch);
    }
    let time_idx = engine
        .candidates()
        .iter()
        .position(|c| c.text == "时间")
        .expect("应包含时间");
    let _ = engine
        .select_candidate(time_idx, 1_700_000_001)
        .expect("选中时间");
    engine.reset();

    // 3. 再次先输入 beijing 上屏，紧接着输入 shijian：跨句上下文生效，“时间”逆袭首选！
    for ch in "beijing".chars() {
        engine.push_char(ch);
    }
    let _ = engine
        .select_candidate(0, 1_700_000_002)
        .expect("再次选中北京");
    for ch in "shijian".chars() {
        engine.push_char(ch);
    }
    let candidates = engine.candidates();
    assert!(!candidates.is_empty());
    assert_eq!(
        candidates[0].text, "时间",
        "在跨句上下文‘北京’的驱动下，‘时间’应成功逆袭置顶首位"
    );

    // 4. 用户按 Esc/reset，上下文重置清空
    engine.reset();
    assert!(engine.last_commit_context().is_none());
}

#[test]
fn test_engine_spatial_typo_tolerance_nihso() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    // 模拟用户键入 nihso（其中 s 为 a 的 QWERTY 键盘紧邻误触按键，原本意图为 nihao 你好）
    for ch in "nihso".chars() {
        engine.push_char(ch);
    }

    // 验证 1：原始击键字母绝对保真（绝不篡改底层输入缓冲区）
    assert_eq!(engine.raw_input(), "nihso");

    // 验证 2：预编辑格式化文本绝不被改写为 nihao，且按容错跨度切分为 ni'hso
    assert_ne!(engine.formatted_preedit(), "ni'hao");
    assert_eq!(engine.formatted_preedit(), "ni'hso");

    let candidates = engine.candidates();
    assert!(!candidates.is_empty(), "应包含智能纠错置顶候选与降级备选");

    // 验证 3：拼写断流态下，首位直接置顶带有规范圆括号拼音注音 (ni'hao) 的邻键候选词“你好”
    let typo_cand = &candidates[0];
    assert_eq!(typo_cand.text, "你好");
    assert_eq!(typo_cand.tier, CandidateTier::TypoCorrection);
    assert_eq!(
        typo_cand.comment.as_deref(),
        Some("(ni'hao)"),
        "注释应仅包含正确拼音圆括号注音，无多余汉字"
    );

    // 验证 4：选中首位容错候选上屏，完全消费掉全部 5 个误触字符并清空输入
    let (committed, remaining) = engine.select_candidate(0, 1_700_000_000).expect("选容错词");
    assert_eq!(committed, "你好");
    assert_eq!(remaining, 0, "选中纠错候选应完全清空输入缓冲区");
    assert_eq!(engine.raw_input(), "");
}

#[test]
fn test_engine_typo_adjacent_transpose_cehng() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    // 词库准备目标词条："cheng" => "成"
    engine.table_mut().insert("cheng", "成", 10_000);

    // 模拟用户键入 cehng（eh 为相邻字母颠倒误敲，原本意图为 cheng）
    for ch in "cehng".chars() {
        engine.push_char(ch);
    }

    let candidates = engine.candidates();
    assert!(!candidates.is_empty(), "候选列表不应为空");
    assert_eq!(candidates[0].text, "成");
    assert_eq!(candidates[0].tier, CandidateTier::TypoCorrection);
}

#[test]
fn test_engine_typo_transpose_yingxaing_top_ranked() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.table_mut().insert("ying'xiang", "影响", 50_000);
    engine.table_mut().insert("ying'xiang", "影像", 40_000);
    engine.table_mut().insert("ying", "应", 30_000);
    engine.table_mut().insert("xian", "先", 30_000);
    engine.table_mut().insert("ai", "爱", 30_000);
    engine.table_mut().insert("neng'gou", "能够", 35_000);
    engine.table_mut().insert("na'ge", "那个", 34_000);

    for ch in "yingxaing".chars() {
        engine.push_char(ch);
    }

    // 预编辑文本应按两音节跨度格式化为 ying'xaing，而非碎切为 ying'x'ai'n'g
    assert_eq!(engine.formatted_preedit(), "ying'xaing");

    let candidates = engine.candidates();
    assert!(candidates.len() >= 2);
    // 前两位必须直接置顶纠错成词“影响”、“影像”
    assert_eq!(candidates[0].text, "影响");
    assert_eq!(candidates[1].text, "影像");
    // 绝不允许出现由碎切路径捏造出的“应先爱能够”、“应先爱那个”
    assert!(!candidates.iter().any(|c| c.text.starts_with("应先爱")));
}

#[test]
fn test_engine_typo_guard_suppression_on_valid_prefix() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.table_mut().insert("shi'jian", "时间", 50_000);
    engine.table_mut().insert("de", "的", 80_000);

    for ch in "womendeshij".chars() {
        engine.push_char(ch);
    }

    let candidates = engine.candidates();
    // 验证状态机门禁：合法前缀打字中，前排候选绝不包含荒谬的 TypoCorrection 容错词
    for (idx, c) in candidates.iter().take(3).enumerate() {
        assert_ne!(
            c.tier,
            CandidateTier::TypoCorrection,
            "第 {} 位候选不应为容错词: {:?}",
            idx + 1,
            c
        );
    }
}

#[test]
fn test_engine_habitual_alias_en_and_adaptive_boost() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());

    // 1. 首次冷启动输入 en：标准全拼“恩”排第 1，“嗯”作为习惯音排第 2
    for ch in "en".chars() {
        engine.push_char(ch);
    }
    let candidates = engine.candidates();
    assert!(candidates.len() >= 2);
    assert_eq!(candidates[0].text, "恩");
    assert_eq!(candidates[1].text, "嗯");
    assert_eq!(candidates[1].comment.as_deref(), Some("(n)"));

    // 2. 用户选择“嗯”上屏（索引 1）
    let (committed, remaining) = engine.select_candidate(1, 1_700_000_000).expect("选中‘嗯’");
    assert_eq!(committed, "嗯");
    assert_eq!(remaining, 0);
    assert!(engine.raw_input().is_empty());

    // 3. 用户再次输入 en：在用户自适应模型加权驱动下，“嗯”成功跃升置顶至第 1 位
    for ch in "en".chars() {
        engine.push_char(ch);
    }
    let candidates_after = engine.candidates();
    assert!(!candidates_after.is_empty());
    assert_eq!(
        candidates_after[0].text, "嗯",
        "经过一次选择后，用户自适应模型应将‘嗯’置顶至首选第 1 位"
    );
}

#[test]
fn test_engine_habitual_alias_compound_words_enen_and_enhao() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());

    // 1. 测试连打词组 enen => “嗯嗯”
    for ch in "enen".chars() {
        engine.push_char(ch);
    }
    let candidates_enen = engine.candidates();
    assert!(!candidates_enen.is_empty());
    assert_eq!(candidates_enen[0].text, "嗯嗯");
    let (committed, rem) = engine
        .select_candidate(0, 1_700_000_000)
        .expect("选中‘嗯嗯’");
    assert_eq!(committed, "嗯嗯");
    assert_eq!(rem, 0);

    // 2. 测试复合词组 enhao => “嗯好”
    for ch in "enhao".chars() {
        engine.push_char(ch);
    }
    let candidates_enhao = engine.candidates();
    assert!(!candidates_enhao.is_empty());
    assert_eq!(candidates_enhao[0].text, "嗯好");
    let (committed2, rem2) = engine
        .select_candidate(0, 1_700_000_000)
        .expect("选中‘嗯好’");
    assert_eq!(committed2, "嗯好");
    assert_eq!(rem2, 0);

    // 3. 测试其他叹词音别名 me => 召回“么”与“呣”
    for ch in "me".chars() {
        engine.push_char(ch);
    }
    let cands_me = engine.candidates();
    let texts_me: Vec<&str> = cands_me.iter().map(|c| c.text.as_str()).collect();
    assert!(texts_me.contains(&"么"));
    assert!(texts_me.contains(&"呣"));
}

#[test]
fn test_engine_long_typo_and_english_fallback_connectivity() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.table_mut().insert("wo", "我", 80_000);
    engine.table_mut().insert("de", "的", 90_000);
    engine.table_mut().insert("da", "大", 60_000);
    engine.table_mut().insert("fa", "发", 50_000);
    engine.table_mut().insert("sha", "傻", 45_000);
    engine.table_mut().insert("du", "读", 40_000);
    engine.table_mut().insert("wan", "完", 45_000);
    engine.table_mut().insert("shi", "是", 75_000);
    engine.table_mut().insert("sa", "撒", 30_000);

    let input = "wodedasdefasdhadwduwdsdwdadwdsdasdadsad";
    for ch in input.chars() {
        engine.push_char(ch);
    }

    let preedit = engine.formatted_preedit();
    assert!(
        preedit.contains("s'de") && preedit.contains("du'w"),
        "preedit 应将非法音节拆分为合法前缀与简拼，实际: {preedit}"
    );

    let cands = engine.candidates();
    assert!(!cands.is_empty());
    assert_eq!(
        cands[0].consumed_len,
        Some(input.len()),
        "第 1 候选必须完整覆盖全长输入（整句置顶），实际: {:?}",
        cands[0]
    );
    assert!(
        cands[0].text.starts_with("我的") && cands[0].text.ends_with("sad"),
        "第 1 候选应保留前段中文解码并在末尾兜底英文 sad，实际: {}",
        cands[0].text
    );
}

#[test]
fn test_engine_mixed_english_and_erhua_and_reranker() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.resources_mut().english_suggester = std::sync::Arc::new(
        waylan_dict::custom_phrase::EnglishSuggestionManager::from_words(vec![(
            "Google".to_string(),
            100_000,
        )]),
    );
    engine.table_mut().insert("wo", "我", 80_000);
    engine.table_mut().insert("xiang", "想", 75_000);
    engine.table_mut().insert("qu", "去", 75_000);
    engine.table_mut().insert("wan'er", "玩儿", 60_000);
    engine.table_mut().insert("zhe'er", "这儿", 60_000);
    engine.table_mut().insert("wan'ren", "万人", 70_000);

    // 1. 词图级中英混输：woxiangqugoogle -> 我想去google
    for ch in "woxiangqugoogle".chars() {
        engine.push_char(ch);
    }
    let cands_mix = engine.candidates();
    assert!(!cands_mix.is_empty());
    assert_eq!(cands_mix[0].text, "我想去Google");
    assert_eq!(cands_mix[0].consumed_len, Some("woxiangqugoogle".len()));

    // 2. 儿化音专项边：wanr -> 玩儿，zher -> 这儿
    engine.reset();
    for ch in "wanr".chars() {
        engine.push_char(ch);
    }
    let cands_wanr = engine.candidates();
    assert!(
        cands_wanr.iter().any(|c| c.text == "玩儿"),
        "wanr 应召回‘玩儿’，实际: {:?}",
        cands_wanr
            .iter()
            .take(5)
            .map(|c| &c.text)
            .collect::<Vec<_>>()
    );

    engine.reset();
    for ch in "zher".chars() {
        engine.push_char(ch);
    }
    let cands_zher = engine.candidates();
    assert!(
        cands_zher.iter().any(|c| c.text == "这儿"),
        "zher 应召回‘这儿’，实际: {:?}",
        cands_zher
            .iter()
            .take(5)
            .map(|c| &c.text)
            .collect::<Vec<_>>()
    );

    // 3. 反向防误触：wanren 仍正常召回‘万人’，不被误切为 wan'er'en
    engine.reset();
    for ch in "wanren".chars() {
        engine.push_char(ch);
    }
    let cands_wanren = engine.candidates();
    assert_eq!(cands_wanren[0].text, "万人");
}

#[test]
fn test_engine_mixed_english_guard_pinyin_and_boost_bug() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.resources_mut().english_suggester = std::sync::Arc::new(
        waylan_dict::custom_phrase::EnglishSuggestionManager::from_words(vec![
            ("bug".to_string(), 90_000),
            ("pinyin".to_string(), 50_000),
        ]),
    );
    engine.table_mut().insert("qing", "请", 70_000);
    engine.table_mut().insert("shu'ru", "输入", 80_000);
    engine.table_mut().insert("wan'zheng", "完整", 75_000);
    engine.table_mut().insert("de", "的", 95_000);
    engine.table_mut().insert("pin'yin", "拼音", 85_000);
    engine.table_mut().insert("wo'men", "我们", 90_000);
    engine.table_mut().insert("xu'yao", "需要", 85_000);
    engine.table_mut().insert("ba", "把", 80_000);
    engine.table_mut().insert("zhe'ge", "这个", 88_000);
    engine.table_mut().insert("xiu'fu", "修复", 78_000);
    engine.table_mut().insert("diao", "掉", 65_000);
    engine.table_mut().insert("bu", "不", 90_000);

    // 1. 高频中文词“拼音”绝不被英文词表中的 pinyin 截胡
    for ch in "qingshuruwanzhengdepinyin".chars() {
        engine.push_char(ch);
    }
    let cands_py = engine.candidates();
    assert!(!cands_py.is_empty());
    assert_eq!(cands_py[0].text, "请输入完整的拼音");

    // 2. 高频短 IT 词 bug 应在中文长句中准确召回
    engine.reset();
    for ch in "womenxuyaobazhegebugxiufudiao".chars() {
        engine.push_char(ch);
    }
    let cands_bug = engine.candidates();
    assert!(!cands_bug.is_empty());
    assert_eq!(cands_bug[0].text, "我们需要把这个bug修复掉");
}

#[test]
fn test_engine_rare_phrase_isolated_in_sentence_but_exact_query_preserved() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.table_mut().insert("wo", "我", 80_000);
    engine.table_mut().insert("qu", "去", 75_000);
    engine.table_mut().insert("wan", "玩", 70_000);
    engine.table_mut().insert("yi", "一", 90_000);
    engine.table_mut().insert("hui'er", "会儿", 60_000);
    // 注入极低频生僻多字词（freq = 3）模拟长尾噪声词
    engine.table_mut().insert("hui'er", "鹅儿", 3);

    // 1. 单独精确查表时，生僻词依然允许召回
    for ch in "huier".chars() {
        engine.push_char(ch);
    }
    let exact_cands = engine.candidates();
    assert!(
        exact_cands.iter().any(|c| c.text == "鹅儿"),
        "精确整词查表时应保留低频生僻词"
    );

    // 2. 长句拼接时，生僻多字词被隔离，首选保持干净高频整句
    engine.reset();
    for ch in "woquwanyihuier".chars() {
        engine.push_char(ch);
    }
    let sent_cands = engine.candidates();
    assert!(!sent_cands.is_empty());
    assert_eq!(sent_cands[0].text, "我去玩一会儿");
    assert!(
        !sent_cands[0].text.contains("鹅儿"),
        "长句拼接不应被极低频生僻多字词污染: {}",
        sent_cands[0].text
    );
}

#[test]
fn test_engine_typo_yixai_outranks_mixed_sentence() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    // 注入词汇：
    // yi'xia => "一下"（高频词，作为 xai->xia 倒置纠错候选）
    // yi'xian'ai => "胰腺癌"（混拼候选，yi + x(声母) + ai）
    engine.table_mut().insert("yi'xia", "一下", 60_000);
    engine.table_mut().insert("yi'xian'ai", "胰腺癌", 30_000);
    engine.table_mut().insert("yi", "一", 90_000);
    engine.table_mut().insert("xian", "线", 50_000);
    engine.table_mut().insert("ai", "癌", 40_000);

    for ch in "yixai".chars() {
        engine.push_char(ch);
    }

    let cands = engine.candidates();
    assert!(!cands.is_empty(), "输入 yixai 应召回候选");
    assert_eq!(
        cands[0].text, "一下",
        "在输入非法音节 xai 时，得分更高的单次纠错候选‘一下’应排在混拼候选前面，实际首位为: {}",
        cands[0].text
    );
}

#[test]
fn test_engine_prefix_head_does_not_outrank_typo_full_sentence() {
    let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
    engine.table_mut().insert("bang'wo", "帮我", 70_000);
    engine.table_mut().insert("xiu'fu", "修复", 65_000);
    engine.table_mut().insert("yi'xia", "一下", 80_000);
    engine.table_mut().insert("zhe'ge", "这个", 75_000);

    // 模拟用户多次高频选词“帮我”，使其具备高用户词频权重
    for i in 0..5 {
        engine.reset();
        for ch in "bangwo".chars() {
            engine.push_char(ch);
        }
        if let Some(idx) = engine.candidates().iter().position(|c| c.text == "帮我") {
            engine.select_candidate(idx, 1_700_000_000 + i);
        }
    }

    engine.reset();
    engine.clear_commit_context();
    for ch in "bangwoxiufuyixaizheg".chars() {
        engine.push_char(ch);
    }

    let cands = engine.candidates();
    assert!(cands.len() >= 2, "长句应同时包含全覆盖整句与句首词段");
    assert_eq!(
        cands[0].text,
        "帮我修复一下这个",
        "全覆盖整句（含容错与半音节尾）应稳居 #1，不应被高频 2 字句首词段抢占首位，实际候选: {:?}",
        cands.iter().take(4).map(|c| &c.text).collect::<Vec<_>>()
    );
    assert_eq!(cands[1].text, "帮我", "句首词段应退居 #2 供快捷截断选词");
    // 长句仅展示发生修正的差异音节，而非整句冗长拼音
    if let Some(comment) = cands[0].comment.as_deref() {
        assert!(
            comment.len() <= 12,
            "长句容错注释应保持精简，实际过长: {comment}"
        );
    }
}
