//! 纯文本空格/制表符词库流式解析器

use std::io::{BufRead, Cursor};
use std::path::Path;

use waylan_algo::types::ImportedDictEntry;

use super::DictImporter;
use crate::error::DictImportError;

/// 流式逐行解析纯文本词库并通过回调即时派发词条，全程 O(1) 内存占用
pub(super) fn parse_plain_text_reader_with<R: BufRead, F>(
    mut reader: R,
    path: &Path,
    mut on_entry: F,
) -> Result<usize, DictImportError>
where
    F: FnMut(ImportedDictEntry) -> Result<(), DictImportError>,
{
    let mut count = 0usize;
    let mut line_buf = String::new();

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

        let entry = if line.contains('\t') {
            DictImporter::parse_entry_columns(line.split('\t'))
        } else {
            DictImporter::parse_entry_columns(line.split_whitespace())
        };
        if let Some(entry) = entry {
            on_entry(entry)?;
            count += 1;
        }
    }

    Ok(count)
}

/// 流式逐行解析纯文本词库并收集为列表
pub(super) fn parse_plain_text_reader<R: BufRead>(
    reader: R,
    path: &Path,
) -> Result<Vec<ImportedDictEntry>, DictImportError> {
    let mut entries = Vec::new();
    parse_plain_text_reader_with(reader, path, |entry| {
        entries.push(entry);
        Ok(())
    })?;
    Ok(entries)
}

/// 流式解析内存中的纯文本词库
pub(super) fn parse_plain_text_with<F>(content: &str, on_entry: F) -> Result<usize, DictImportError>
where
    F: FnMut(ImportedDictEntry) -> Result<(), DictImportError>,
{
    parse_plain_text_reader_with(
        Cursor::new(content.as_bytes()),
        Path::new("<memory>"),
        on_entry,
    )
}

/// 解析内存中的纯文本词库
pub(super) fn parse_plain_text(content: &str) -> Result<Vec<ImportedDictEntry>, DictImportError> {
    parse_plain_text_reader(Cursor::new(content.as_bytes()), Path::new("<memory>"))
}
