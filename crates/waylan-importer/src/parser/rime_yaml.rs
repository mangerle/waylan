//! Rime YAML 词典流式解析器

use std::io::{BufRead, Cursor};
use std::path::Path;

use waylan_algo::types::ImportedDictEntry;

use super::DictImporter;
use crate::error::DictImportError;

/// 无 `---` 显式起点的兼容表头探测缓冲上限（超过此条数仍未见 `...` 即判定为无表头纯 TSV）
const HEADER_PROBE_LIMIT: usize = 64;

/// 流式逐行解析 Rime 词典 YAML 并即时回调派发词条，兼容三种表头格式且内存严格 O(1)
pub(super) fn parse_rime_yaml_reader_with<R: BufRead, F>(
    mut reader: R,
    path: &Path,
    mut on_entry: F,
) -> Result<usize, DictImportError>
where
    F: FnMut(ImportedDictEntry) -> Result<(), DictImportError>,
{
    let mut count = 0usize;
    let mut line_buf = String::new();
    let mut in_yaml_header = false;
    let mut header_resolved = false;
    let mut probe_buf: Vec<ImportedDictEntry> = Vec::new();

    loop {
        line_buf.clear();
        let n = reader
            .read_line(&mut line_buf)
            .map_err(|e| DictImportError::Io {
                path: path.to_path_buf(),
                source: e,
            })?;
        if n == 0 {
            break;
        }
        let line = line_buf.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "---" {
            if !header_resolved {
                in_yaml_header = true;
                probe_buf.clear();
            }
            continue;
        }
        if line == "..." {
            if !header_resolved {
                in_yaml_header = false;
                header_resolved = true;
                probe_buf.clear();
            }
            continue;
        }
        if in_yaml_header {
            continue;
        }

        let Some(entry) = DictImporter::parse_entry_columns(line.split('\t')) else {
            continue;
        };
        if header_resolved {
            on_entry(entry)?;
            count += 1;
        } else {
            probe_buf.push(entry);
            if probe_buf.len() >= HEADER_PROBE_LIMIT {
                header_resolved = true;
                count += flush_probe_buf(&mut probe_buf, &mut on_entry)?;
            }
        }
    }

    if !probe_buf.is_empty() {
        count += flush_probe_buf(&mut probe_buf, &mut on_entry)?;
    }

    Ok(count)
}

/// 将探测缓冲中的词条按序派发至回调并清空缓冲
fn flush_probe_buf<F>(
    probe_buf: &mut Vec<ImportedDictEntry>,
    on_entry: &mut F,
) -> Result<usize, DictImportError>
where
    F: FnMut(ImportedDictEntry) -> Result<(), DictImportError>,
{
    let mut emitted = 0usize;
    for entry in probe_buf.drain(..) {
        on_entry(entry)?;
        emitted += 1;
    }
    Ok(emitted)
}

/// 流式逐行解析 Rime 词典 YAML（单遍扫描，复用行缓冲，避免大文件全量读入内存）
pub(super) fn parse_rime_yaml_reader<R: BufRead>(
    reader: R,
    path: &Path,
) -> Result<Vec<ImportedDictEntry>, DictImportError> {
    let mut entries = Vec::new();
    parse_rime_yaml_reader_with(reader, path, |entry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok(entries)
}

/// 流式解析内存中的 Rime YAML 词典文本
pub(super) fn parse_rime_yaml_with<F>(content: &str, on_entry: F) -> Result<usize, DictImportError>
where
    F: FnMut(ImportedDictEntry) -> Result<(), DictImportError>,
{
    parse_rime_yaml_reader_with(
        Cursor::new(content.as_bytes()),
        Path::new("<memory>"),
        on_entry,
    )
}

/// 解析内存中的 Rime YAML 词典文本
pub(super) fn parse_rime_yaml(content: &str) -> Result<Vec<ImportedDictEntry>, DictImportError> {
    parse_rime_yaml_reader(Cursor::new(content.as_bytes()), Path::new("<memory>"))
}
