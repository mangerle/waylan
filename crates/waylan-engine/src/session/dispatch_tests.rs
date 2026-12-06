use super::*;

#[test]
fn test_should_auto_passthrough_english_contexts() {
    // URL 与邮箱
    assert!(should_auto_passthrough_english("打开 https://github.com/"));
    assert!(should_auto_passthrough_english("www.rust-lang."));
    assert!(should_auto_passthrough_english("admin@example."));

    // 路径与代码符号
    assert!(should_auto_passthrough_english("cd /home/wsl/coding/"));
    assert!(should_auto_passthrough_english("./src/main"));
    assert!(should_auto_passthrough_english("std::collections::"));
    assert!(should_auto_passthrough_english("ptr->"));

    // 蛇形变量、成员访问与驼峰标识符
    assert!(should_auto_passthrough_english("let user_name"));
    assert!(should_auto_passthrough_english("self.config."));
    assert!(should_auto_passthrough_english("HashMap"));
    assert!(should_auto_passthrough_english("myVar"));

    // 正常中文、空白结尾与空上下文绝不误触发
    assert!(!should_auto_passthrough_english(""));
    assert!(!should_auto_passthrough_english("你好世界"));
    assert!(!should_auto_passthrough_english("https://github.com/ "));
    assert!(!should_auto_passthrough_english("HashMap "));
    assert!(!should_auto_passthrough_english("纯小写abc"));
}

#[test]
fn test_undo_last_commit_restores_pinyin() {
    let mut session = ImeCoreSession::default();
    // 输入 "wo" (evdev: w=17, o=24) + 空格上屏
    for key in [17u32, 24u32] {
        let act = session.process_key(
            KeyProcessContext {
                keycode: key,
                is_press: true,
                is_password_or_locked: false,
                surrounding_prefix: None,
            },
            1000,
        );
        assert!(matches!(act, ImeOutputAction::Handled { update_ui: true }));
    }
    let commit_act = session.process_key(
        KeyProcessContext {
            keycode: KEY_SPACE,
            is_press: true,
            is_password_or_locked: false,
            surrounding_prefix: None,
        },
        1001,
    );
    let committed = match commit_act {
        ImeOutputAction::Commit(t) => t,
        other => panic!("期望 Commit，实际: {:?}", other),
    };
    assert!(session.engine.raw_input().is_empty());

    // 紧接着按 Ctrl+Backspace 触发“选错即撤回”
    session.process_key(
        KeyProcessContext {
            keycode: KEY_LEFTCTRL,
            is_press: true,
            is_password_or_locked: false,
            surrounding_prefix: None,
        },
        1002,
    );
    let undo_act = session.process_key(
        KeyProcessContext {
            keycode: KEY_BACKSPACE,
            is_press: true,
            is_password_or_locked: false,
            surrounding_prefix: None,
        },
        1002,
    );
    assert_eq!(
        undo_act,
        ImeOutputAction::UndoCommitAndRestore {
            delete_bytes: committed.len() as u32
        }
    );
    assert_eq!(session.engine.raw_input(), "wo");
    assert!(!session.engine.candidates().is_empty());
}

#[test]
fn test_keyboard_commit_records_pending_and_triggers_passive_negative_feedback() {
    let mut session = ImeCoreSession::default();
    let type_wo = |s: &mut ImeCoreSession, ts: u64| {
        for key in [17u32, 24u32] {
            let act = s.process_key(
                KeyProcessContext {
                    keycode: key,
                    is_press: true,
                    is_password_or_locked: false,
                    surrounding_prefix: None,
                },
                ts,
            );
            assert!(matches!(act, ImeOutputAction::Handled { update_ui: true }));
        }
    };

    // 1. 键盘输入 "wo" 并按空格提交首候选
    type_wo(&mut session, 1000);
    let first_committed = match session.process_key(
        KeyProcessContext {
            keycode: KEY_SPACE,
            is_press: true,
            is_password_or_locked: false,
            surrounding_prefix: None,
        },
        1001,
    ) {
        ImeOutputAction::Commit(t) => t,
        other => panic!("期望 Commit，实际: {:?}", other),
    };

    // 验证键盘提交后已通过 record_undo_snapshot 建立 pending_neg_feedback
    let pending = session
        .pending_neg_feedback
        .as_ref()
        .expect("键盘提交后应同步记录被动负反馈待定快照");
    assert_eq!(pending.reading, "wo");
    assert_eq!(pending.rejected_text, first_committed);
    assert!(!pending.triggered_by_backspace);

    // 2. 空闲状态按一次退格，标记 triggered_by_backspace = true
    let bs_act = session.process_key(
        KeyProcessContext {
            keycode: KEY_BACKSPACE,
            is_press: true,
            is_password_or_locked: false,
            surrounding_prefix: None,
        },
        1002,
    );
    assert_eq!(bs_act, ImeOutputAction::PassThrough);
    assert!(
        session
            .pending_neg_feedback
            .as_ref()
            .is_some_and(|p| p.triggered_by_backspace),
        "退格后应激活 triggered_by_backspace"
    );

    // 3. 重新输入 "wo" 并用数字键 2 (KEY_2 = 3) 提交不同候选词
    type_wo(&mut session, 1003);
    assert!(session.engine.candidates().len() >= 2);
    let second_committed = match session.process_key(
        KeyProcessContext {
            keycode: 3, // evdev KEY_2
            is_press: true,
            is_password_or_locked: false,
            surrounding_prefix: None,
        },
        1004,
    ) {
        ImeOutputAction::Commit(t) => t,
        other => panic!("期望数字键 2 Commit，实际: {:?}", other),
    };
    assert_ne!(second_committed, first_committed);

    // 新提交应覆盖更新 pending_neg_feedback 为第二次提交的候选词
    let updated_pending = session
        .pending_neg_feedback
        .as_ref()
        .expect("第二次键盘提交应刷新 pending_neg_feedback");
    assert_eq!(updated_pending.rejected_text, second_committed);
    assert!(!updated_pending.triggered_by_backspace);
}
