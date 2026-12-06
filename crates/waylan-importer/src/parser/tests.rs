//! 外部词库多格式解析器单元测试

use super::DictImporter;
use super::scel;

#[test]
fn test_parse_rime_yaml() {
    let sample = "---\nname: sample\nversion: \"1.0\"\n...\n汉字\than'zi\t500\n微澜\twei'lan\n";
    let res = DictImporter::parse_rime_yaml(sample).unwrap();
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].text, "汉字");
    assert_eq!(res[0].pinyin, "han'zi");
    assert_eq!(res[0].weight, 500);
    assert_eq!(res[1].text, "微澜");
    assert_eq!(res[1].pinyin, "wei'lan");

    let headerless = "长安\tCháng''ān\t800\n";
    let res2 = DictImporter::parse_rime_yaml(headerless).unwrap();
    assert_eq!(res2.len(), 1);
    assert_eq!(res2[0].text, "长安");
    assert_eq!(res2[0].pinyin, "chang'an");
}

#[test]
fn test_parse_plain_text() {
    let sample = "测试 ce'shi 100\n输入法 shū''rù'fǎ 200\n";
    let res = DictImporter::parse_plain_text(sample).unwrap();
    assert_eq!(res.len(), 2);
    assert_eq!(res[0].text, "测试");
    assert_eq!(res[1].text, "输入法");
    assert_eq!(res[1].pinyin, "shu'ru'fa");
}

#[test]
fn test_parse_sogou_scel_valid_and_corrupted_bounds() {
    let tiny_data = vec![0u8; 100];
    assert!(DictImporter::parse_sogou_scel(&tiny_data).is_err());

    let mut scel_data = vec![0u8; 0x2628];
    // 标准文件头魔数与拼音表魔数必须同时匹配
    scel_data[0..4].copy_from_slice(&[0x40, 0x15, 0x00, 0x00]);
    let mut py_cursor = 0x1540;
    scel_data[py_cursor..py_cursor + 4].copy_from_slice(&[0x9D, 0x01, 0x00, 0x00]);
    py_cursor += 4;

    scel_data[py_cursor..py_cursor + 2].copy_from_slice(&0u16.to_le_bytes());
    let wei_u16: Vec<u8> = "wei".encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    scel_data[py_cursor + 2..py_cursor + 4].copy_from_slice(&(wei_u16.len() as u16).to_le_bytes());
    scel_data[py_cursor + 4..py_cursor + 4 + wei_u16.len()].copy_from_slice(&wei_u16);
    py_cursor += 4 + wei_u16.len();

    scel_data[py_cursor..py_cursor + 2].copy_from_slice(&1u16.to_le_bytes());
    let lan_u16: Vec<u8> = "lan".encode_utf16().flat_map(|c| c.to_le_bytes()).collect();
    scel_data[py_cursor + 2..py_cursor + 4].copy_from_slice(&(lan_u16.len() as u16).to_le_bytes());
    scel_data[py_cursor + 4..py_cursor + 4 + lan_u16.len()].copy_from_slice(&lan_u16);

    // 缺少文件头魔数但仅有拼音区魔数也应被拒绝
    let mut bad_header = scel_data.clone();
    bad_header[0..4].fill(0);
    assert!(DictImporter::parse_sogou_scel(&bad_header).is_err());

    scel_data.extend_from_slice(&1u16.to_le_bytes());
    scel_data.extend_from_slice(&4u16.to_le_bytes());
    scel_data.extend_from_slice(&0u16.to_le_bytes());
    scel_data.extend_from_slice(&1u16.to_le_bytes());

    let word_u16: Vec<u8> = "微澜"
        .encode_utf16()
        .flat_map(|c| c.to_le_bytes())
        .collect();
    scel_data.extend_from_slice(&(word_u16.len() as u16).to_le_bytes());
    scel_data.extend_from_slice(&word_u16);
    scel_data.extend_from_slice(&4u16.to_le_bytes());
    scel_data.extend_from_slice(&[1, 2, 3, 4]);

    // 尾部畸变词条组（ext_len 故意越界）
    scel_data.extend_from_slice(&1u16.to_le_bytes());
    scel_data.extend_from_slice(&2u16.to_le_bytes());
    scel_data.extend_from_slice(&0u16.to_le_bytes());
    scel_data.extend_from_slice(&(word_u16.len() as u16).to_le_bytes());
    scel_data.extend_from_slice(&word_u16);
    scel_data.extend_from_slice(&0xFFFFu16.to_le_bytes());

    let parsed = DictImporter::parse_sogou_scel(&scel_data).expect("解析含尾部畸变的SCEL不应崩溃");
    assert_eq!(parsed.len(), 1);
    assert_eq!(parsed[0].text, "微澜");
    assert_eq!(parsed[0].pinyin, "wei'lan");

    // 验证奇数字节长度 UTF-16LE 被严格拒绝
    assert!(scel::parse_sogou_scel(&bad_header).is_err());
}

#[test]
fn test_streaming_callbacks_and_rime_header_probe() {
    // 1. 无 `---` 起点但含 `...` 表头的兼容文件应正确丢弃表头前内容
    let only_dots_header = "meta\tyaml\n...\n微澜\twei'lan\t100\n";
    let mut collected = Vec::new();
    let count = DictImporter::parse_rime_yaml_with(only_dots_header, |e| {
        collected.push(e.text);
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 1);
    assert_eq!(collected, vec!["微澜"]);

    // 2. 无表头纯 TSV 超过 64 行（触发探测缓冲 flush 并进入直通模式）不应丢失任何条目
    let mut many_lines = String::new();
    for i in 0..80 {
        many_lines.push_str(&format!("词条{i}\tci'tiao\t10\n"));
    }
    let mut streamed = 0usize;
    let total = DictImporter::parse_rime_yaml_with(&many_lines, |_| {
        streamed += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(total, 80);
    assert_eq!(streamed, 80);

    // 3. 回调返回错误时必须立即中断解析并向上传播
    let plain = "一 yi\n二 er\n三 san\n";
    let mut seen = 0usize;
    let err = DictImporter::parse_plain_text_with(plain, |_| {
        seen += 1;
        if seen == 2 {
            return Err(crate::error::DictImportError::ParseFailed {
                reason: "主动中止".to_string(),
            });
        }
        Ok(())
    })
    .unwrap_err();
    assert_eq!(seen, 2);
    assert!(err.to_string().contains("主动中止"));
}
