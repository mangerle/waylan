//! 用户自适应应用亲和度与退格负反馈 WAL 集成测试

use std::time::{SystemTime, UNIX_EPOCH};

use waylan_algo::{AlgoConfig, AlgoEngine};
use waylan_dict::UserAdaptiveModel;

#[test]
fn test_app_affinity_and_negative_feedback_wal_roundtrip() {
    let tmp = tempfile::NamedTempFile::new().expect("创建临时 WAL 文件失败");
    let wal_path = tmp.path().to_path_buf();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(1_700_000_000);

    let committed_word: String;
    {
        let mut engine = AlgoEngine::with_sample_data(AlgoConfig::default());
        engine.set_user_dict_path(&wal_path);
        engine.set_active_app(Some("Code"));
        engine.push_char('n');
        engine.push_char('i');
        committed_word = engine.candidates()[0].text.clone();
        engine.select_candidate(0, now);
        engine.record_negative_feedback("ce'shi", "侧室", now);
        engine.persist_user_dict().expect("同步压缩 WAL 快照失败");
    }

    let restored = UserAdaptiveModel::load_or_replay_wal(&wal_path).expect("重放 WAL 失败");
    assert!(
        restored.app_affinity_boost_score("code", &committed_word, now + 10) > 0,
        "应用亲和度应规范化大小写并持久保留"
    );
    assert!(
        restored.negative_feedback_penalty_score("ce'shi", "侧室", now + 10) > 0,
        "退格负反馈应持久保留"
    );
}
