use super::{
    AlphaRunPinyinCache, EnglishEdgeContext, EnglishSuggestionManager, SyllableLattice,
    append_english_lexicon_edges, is_chinese_pinyin_hijack, is_tech_word_inside_pinyin_run,
};

#[test]
fn 可切分长区间应判定为截胡() {
    let c1 = AlphaRunPinyinCache::new("xiguapi");
    assert!(is_chinese_pinyin_hijack("xiguapi", 0, 5, &c1));
    let c2 = AlphaRunPinyinCache::new("keyide");
    assert!(is_chinese_pinyin_hijack("keyide", 0, 6, &c2));
    let c3 = AlphaRunPinyinCache::new("mainage");
    assert!(is_chinese_pinyin_hijack("mainage", 0, 4, &c3));
}

#[test]
fn 非对齐碎片但整段可切分应判定为截胡() {
    let c = AlphaRunPinyinCache::new("xiguapi");
    assert!(is_chinese_pinyin_hijack("xiguapi", 0, 4, &c));
}

#[test]
fn 真实英文词不应被误拦() {
    let c1 = AlphaRunPinyinCache::new("google");
    assert!(!is_chinese_pinyin_hijack("google", 0, 6, &c1));
    let c2 = AlphaRunPinyinCache::new("googlewoai");
    assert!(!is_chinese_pinyin_hijack("googlewoai", 0, 6, &c2));
}

#[test]
fn 技术词位于纯拼音长串内部应被拒绝() {
    let s = "xiguapilifangdongxileba";
    let c1 = AlphaRunPinyinCache::new(s);
    assert!(is_tech_word_inside_pinyin_run(4, 7, &c1));
    let s2 = "wodasanyaxianzaihaoduomeimeidedifangya";
    let c2 = AlphaRunPinyinCache::new(s2);
    assert!(is_tech_word_inside_pinyin_run(27, 30, &c2));
}

#[test]
fn 技术词独立或所在串无法读成拼音应保留() {
    let c1 = AlphaRunPinyinCache::new("bug");
    assert!(!is_tech_word_inside_pinyin_run(0, 3, &c1));
    let c2 = AlphaRunPinyinCache::new("wodebugyouduo");
    assert!(!is_tech_word_inside_pinyin_run(4, 7, &c2));
    let c3 = AlphaRunPinyinCache::new("woxihuanrust");
    assert!(!is_tech_word_inside_pinyin_run(8, 12, &c3));
}

#[test]
fn 双向规范音节边界掩码拦截音节内部误切() {
    let c_beijing = AlphaRunPinyinCache::new("beijing");
    assert!(c_beijing.breaks_canonical_boundary(2, 4));
    assert!(c_beijing.breaks_canonical_boundary(4, 6));
    assert!(!c_beijing.breaks_canonical_boundary(0, 3));

    let c_shijian = AlphaRunPinyinCache::new("shijian");
    assert!(c_shijian.breaks_canonical_boundary(1, 4));
    assert!(!c_shijian.breaks_canonical_boundary(0, 3));
}

#[test]
fn 英文1_edit自动纠错与原词保留边同时注入() {
    let lattice = SyllableLattice::build("bangworeivew", &Default::default());
    let eng = EnglishSuggestionManager::from_words(vec![("review".into(), 80_000)]);
    let cache = AlphaRunPinyinCache::new(&lattice.raw);
    let mut matches = Vec::new();
    append_english_lexicon_edges(
        &EnglishEdgeContext {
            lattice: &lattice,
            pos: 6,
            eng: &eng,
            run_cache: &cache,
            tech_word_min_freq: 70_000,
        },
        &mut matches,
    );
    assert!(
        matches
            .iter()
            .any(|m| m.word.eq_ignore_ascii_case("review") && m.edge_cost == 24),
        "应注入 review 纠错边"
    );
    assert!(
        matches
            .iter()
            .any(|m| m.word == "reivew" && m.edge_cost == 40),
        "应同时注入 reivew 原词保留边"
    );
}

#[test]
fn 孤立声母与纯小写通用短词不得插入中文长句内部() {
    let eng = EnglishSuggestionManager::from_words(vec![
        ("Rust".into(), 80_000),
        ("chip".into(), 50_000),
        ("Ian".into(), 50_000),
        ("don".into(), 50_000),
        ("and".into(), 50_000),
    ]);
    let lat_chip = SyllableLattice::build("meitianjianchip", &Default::default());
    let cache_chip = AlphaRunPinyinCache::new(&lat_chip.raw);
    let mut m_chip = Vec::new();
    append_english_lexicon_edges(
        &EnglishEdgeContext {
            lattice: &lat_chip,
            pos: 11,
            eng: &eng,
            run_cache: &cache_chip,
            tech_word_min_freq: 70_000,
        },
        &mut m_chip,
    );
    assert!(
        !m_chip.iter().any(|m| m.word.eq_ignore_ascii_case("chip")),
        "meitianjianchip 中不应注入 chip: {m_chip:?}"
    );
    let mut m_ian = Vec::new();
    append_english_lexicon_edges(
        &EnglishEdgeContext {
            lattice: &lat_chip,
            pos: 8,
            eng: &eng,
            run_cache: &cache_chip,
            tech_word_min_freq: 70_000,
        },
        &mut m_ian,
    );
    assert!(
        !m_ian.iter().any(|m| m.word.eq_ignore_ascii_case("ian")),
        "meitianjianchip 中不应注入 Ian: {m_ian:?}"
    );

    for (input, pos, forbidden) in [("dongtian", 0, "don"), ("fangandajia", 4, "and")] {
        let lat = SyllableLattice::build(input, &Default::default());
        let cache = AlphaRunPinyinCache::new(&lat.raw);
        let mut m = Vec::new();
        append_english_lexicon_edges(
            &EnglishEdgeContext {
                lattice: &lat,
                pos,
                eng: &eng,
                run_cache: &cache,
                tech_word_min_freq: 70_000,
            },
            &mut m,
        );
        assert!(
            !m.iter().any(|x| x.word.eq_ignore_ascii_case(forbidden)),
            "{input} 中不应注入 {forbidden}"
        );
    }

    let lat_rust = SyllableLattice::build("woxihuanrust", &Default::default());
    let cache_rust = AlphaRunPinyinCache::new(&lat_rust.raw);
    let mut m_rust = Vec::new();
    append_english_lexicon_edges(
        &EnglishEdgeContext {
            lattice: &lat_rust,
            pos: 8,
            eng: &eng,
            run_cache: &cache_rust,
            tech_word_min_freq: 70_000,
        },
        &mut m_rust,
    );
    assert!(
        m_rust.iter().any(|m| m.word.eq_ignore_ascii_case("rust")),
        "woxihuanrust 中应保留技术词 rust"
    );
}
