//! 微澜 (WayLan) 外部词库解析、增量合入与概况统计服务
//!
//! # 设计原理
//! - **实现初衷**：将搜狗细胞词库（.scel）、Rime YAML、纯文本及辅助词典的解析合入流水线，
//!   以及词库条目统计门面从全量会话引擎 `waylan-engine` 中剥离为独立轻量包。
//! - **核心优势**：偏好设置中心 (`waylan-settings`) 与离线词库工具 (`waylan-dict`) 无需再
//!   引入输入法按键状态机与扩展求值器，大幅缩短编译依赖链与职责边界。

pub mod error;
pub mod parser;
pub mod service;
pub mod summary;

pub use error::DictImportError;
pub use parser::DictImporter;
pub use service::{AuxImportReport, DictImportReport, DictImportService};
pub use summary::{LexiconSummaryService, load_auxiliary_dict};
pub use waylan_algo::types::ImportedDictEntry;
