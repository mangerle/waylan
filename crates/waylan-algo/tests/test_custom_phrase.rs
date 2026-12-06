use waylan_algo::custom_phrase::{
    AuxiliaryDict, CustomPhraseManager, EnglishSuggestionManager, SymbolSuggestionManager,
};

#[test]
fn test_custom_phrase_parse_and_lookup() {
    let mut manager = CustomPhraseManager::new();
    manager.parse_content("mymail=test@test.com\naddr 北京市海淀区");
    let mail_res = manager.lookup("mymail");
    assert_eq!(mail_res.len(), 1);
    assert_eq!(mail_res[0].text, "test@test.com");

    let addr_res = manager.lookup("addr");
    assert_eq!(addr_res.len(), 1);
    assert_eq!(addr_res[0].text, "北京市海淀区");
}

#[test]
fn test_custom_phrase_all_entries_remove_save() {
    let mut manager = CustomPhraseManager::new();
    manager.add_entry("mymail".to_string(), "a@b.com".to_string());
    manager.add_entry("addr".to_string(), "北京".to_string());

    let entries = manager.all_entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], ("addr".to_string(), "北京".to_string()));

    assert!(manager.remove_entry("addr", "北京"));
    assert_eq!(manager.all_entries().len(), 1);
    assert!(!manager.remove_entry("non_exist", "none"));
}

#[test]
fn test_english_suggestions() {
    let mut aux = AuxiliaryDict::with_default_data();
    aux.english_words.push(("rust".to_string(), 1000));
    aux.english_words.push(("waylan".to_string(), 900));
    aux.english_words.push(("wayland".to_string(), 800));
    let eng = EnglishSuggestionManager::from_words(aux.english_words);
    let exact = eng.lookup("rust");
    assert_eq!(exact.len(), 1);
    assert!(exact[0].text.eq_ignore_ascii_case("rust"));

    let prefix = eng.lookup("way");
    assert!(!prefix.is_empty());
    assert!(
        prefix
            .iter()
            .all(|c| c.text.to_ascii_lowercase().starts_with("way"))
    );
}

#[test]
fn test_symbol_suggestions() {
    let mut aux = AuxiliaryDict::with_default_data();
    aux.symbols.push((
        "dianzan".to_string(),
        "\u{1F44D}".to_string(),
        "点赞".to_string(),
    ));
    let sym = SymbolSuggestionManager::from_symbols(aux.symbols);
    let res = sym.lookup("dianzan");
    assert_eq!(res.len(), 1);
    assert_eq!(res[0].text, "\u{1F44D}");
}

#[test]
fn test_auxiliary_dict_save_and_load() {
    let mut dict = AuxiliaryDict::default();
    dict.english_words.push(("rust".to_string(), 1000));
    dict.symbols.push((
        "dianzan".to_string(),
        "\u{1F44D}".to_string(),
        "点赞".to_string(),
    ));
    assert!(!dict.english_words.is_empty());
    assert!(!dict.symbols.is_empty());

    let temp_path = std::env::temp_dir().join("test_aux_dict.bin");
    dict.save_to_file(&temp_path).expect("save aux dict");
    let loaded = AuxiliaryDict::load_from_file(&temp_path).expect("load aux dict");
    assert_eq!(dict, loaded);
    let _ = std::fs::remove_file(temp_path);
}

#[test]
fn test_custom_phrase_newline_escape_roundtrip() {
    let mut manager = CustomPhraseManager::new();
    manager.parse_content("sign=第一行\\n第二行\\t第三行\nmultiline 多行内容\\n第二行");

    let sign_cands = manager.lookup("sign");
    assert_eq!(sign_cands.len(), 1);
    assert_eq!(sign_cands[0].text, "第一行\n第二行\t第三行");

    let multi_cands = manager.lookup("multiline");
    assert_eq!(multi_cands.len(), 1);
    assert_eq!(multi_cands[0].text, "多行内容\n第二行");

    let temp_path = std::env::temp_dir().join(format!("test_phrase_{}.txt", std::process::id()));
    manager.save_to_file(&temp_path).expect("save phrase file");

    let mut reloaded = CustomPhraseManager::new();
    let content = std::fs::read_to_string(&temp_path).expect("read phrase file");
    reloaded.parse_content(&content);

    let reloaded_sign = reloaded.lookup("sign");
    assert_eq!(reloaded_sign.len(), 1);
    assert_eq!(reloaded_sign[0].text, "第一行\n第二行\t第三行");

    let _ = std::fs::remove_file(temp_path);
}
