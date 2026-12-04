//! WAL 预写日志底层常数定义
//!
//! # 设计原理
//! - **实现初衷**：集中管理预写日志魔数标识与校验和计算种子，杜绝魔数散落。
//! - **核心优势**：纯常量声明，无副作用，无隐式全局可变状态。

/// 旧版 WAL 预写日志魔数标识（16 字节，V1 记录未携带频次字段）
pub const WAL_MAGIC_V1: &[u8; 16] = b"WAYLAN_USERWAL01";

/// 当前 WAL 预写日志魔数标识（16 字节，V2 记录原生支持 4 字节频次字段）
pub const WAL_MAGIC: &[u8; 16] = b"WAYLAN_USERWAL02";

/// 校验和初始种子（非零常数，防止全零填充块通过校验和检查）
pub const WAL_CHECKSUM_SEED: u32 = 0x5a5a_a5a5;

/// WAL 词对搭配控制帧拼音键前缀
pub const WAL_PAIR_PREFIX: &str = "\x01PAIR\x01";

/// WAL 精准忘词控制帧拼音键前缀（count = 0）
pub const WAL_FORGET_PREFIX: &str = "\x01FORGET\x01";

/// WAL 宿主应用词频亲和度控制帧拼音键前缀
pub const WAL_APP_PREFIX: &str = "\x01APP\x01";

/// WAL 退格负反馈控制帧拼音键前缀
pub const WAL_NEG_PREFIX: &str = "\x01NEG\x01";
