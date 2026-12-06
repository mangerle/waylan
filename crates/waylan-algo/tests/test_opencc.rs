use std::path::Path;
use waylan_algo::types::AlgoCandidate;
use waylan_opencc::{OpenCcDict, OpenCcDictBuilder};

fn load_workspace_opencc_dict() -> OpenCcDict {
    let dir = if Path::new("../../data/dicts/8_opencc").exists() {
        Path::new("../../data/dicts/8_opencc")
    } else {
        Path::new("data/dicts/8_opencc")
    };
    OpenCcDict::from_tsv_files(dir.join("STCharacters.txt"), dir.join("STPhrases.txt"))
        .expect("应能从工作区 TSV 源文件加载 OpenCC 词库")
}

#[test]
fn test_fmm_disambiguation_phrases_and_chars() {
    let dict = load_workspace_opencc_dict();

    // 一简对多繁词组消歧验证
    assert_eq!(dict.convert_text("头发"), "頭髮");
    assert_eq!(dict.convert_text("理发"), "理髮");
    assert_eq!(dict.convert_text("发展"), "發展");
    assert_eq!(dict.convert_text("皇后"), "皇后");
    assert_eq!(dict.convert_text("以后"), "以後");
    assert_eq!(dict.convert_text("面条"), "麪條");
    assert_eq!(dict.convert_text("牛肉面"), "牛肉麪");
    assert_eq!(dict.convert_text("手表"), "手錶");
    assert_eq!(dict.convert_text("干净"), "乾淨");
    assert_eq!(dict.convert_text("干部"), "幹部");
}

#[test]
fn test_single_char_multi_traditional_expansion() {
    let dict = load_workspace_opencc_dict();
    let mut cands = vec![
        AlgoCandidate::new("头发", "tou'fa", 1000),
        AlgoCandidate::new("发", "fa", 800),
        AlgoCandidate::new("后", "hou", 700),
    ];

    dict.convert_candidates(&mut cands);
    let texts: Vec<&str> = cands.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(texts[0], "頭髮");
    assert!(texts.contains(&"發"), "单字候选 发 应包含首选繁体 發");
    assert!(texts.contains(&"髮"), "单字候选 发 应展开备选繁体 髮");
    assert!(texts.contains(&"後"), "单字候选 后 应包含首选繁体 後");
    assert!(texts.contains(&"后"), "单字候选 后 应展开备选繁体 后");
}

#[test]
fn test_opencc_binary_save_and_load_roundtrip() {
    let mut builder = OpenCcDictBuilder::new();
    builder.insert_char_mapping('发', vec!['發', '髮']);
    builder.insert_char_mapping('和', vec!['和']);
    builder.insert_char_mapping('的', vec!['的']);
    builder.insert_phrase_mapping("头发".to_string(), "頭髮".to_string());
    builder.insert_phrase_mapping("牛肉面".to_string(), "牛肉麪".to_string());
    builder.insert_phrase_mapping("皇后".to_string(), "皇后".to_string());
    builder.insert_phrase_mapping("手表".to_string(), "手錶".to_string());
    let dict = builder.build();

    let dir = tempfile::tempdir().expect("创建临时测试目录失败");
    let temp_path = dir.path().join("waylan_test_opencc.dict.bin");
    dict.save_to_file(&temp_path)
        .expect("保存简繁二进制词库应成功");

    let loaded = OpenCcDict::load_from_file(&temp_path).expect("加载简繁二进制词库应成功");
    assert_eq!(loaded.convert_text("头发和牛肉面"), "頭髮和牛肉麪");
    assert_eq!(loaded.convert_text("皇后的手表"), "皇后的手錶");
}
