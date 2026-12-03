use super::*;

fn prompt_text(blocks: &[ContentBlock]) -> Vec<&str> {
    blocks
        .iter()
        .map(|block| match block {
            ContentBlock::Text(text) => text.text.as_str(),
            _ => panic!("expected a text prompt"),
        })
        .collect()
}

#[test]
fn only_native_restoration_uses_the_saved_turn_to_select_the_prompt() {
    let mut saved = Conversation {
        harness: "codex".into(),
        id: "session".into(),
        turn: 4,
        unfinished: true,
    };
    let fresh = TurnIntent::start(None, false);
    let fallback = TurnIntent::start(Some(&saved), false);
    for intent in [fresh, fallback] {
        assert!(!intent.runnable("paused", 5));
        assert!(intent.runnable("in_handoff", 0));
        assert!(matches!(intent, TurnIntent::First));
    }
    let interrupted = TurnIntent::start(Some(&saved), true);
    assert!(interrupted.runnable("in_work", 0));
    assert!(!interrupted.runnable("paused", 1));
    assert!(matches!(interrupted, TurnIntent::Interrupted));

    saved.unfinished = false;
    let completed = TurnIntent::start(Some(&saved), true);
    assert!(!completed.runnable("in_work", 0));
    assert!(!completed.runnable("paused", 3));
    assert!(completed.runnable("in_work", 3));
    assert!(matches!(completed, TurnIntent::Inbox));
}

#[test]
fn declined_permission_continues_even_with_an_empty_inbox_after_pause() {
    let declined = TurnIntent::after_success(StopReason::Cancelled, true);
    assert!(!declined.runnable("paused", 2));
    assert!(declined.runnable("in_work", 0));
    assert!(matches!(declined, TurnIntent::Declined));
    assert!(matches!(
        TurnIntent::after_success(StopReason::Cancelled, false),
        TurnIntent::Inbox
    ));
}

#[test]
fn retry_keeps_the_replay_or_continuation_through_pause() {
    let until = SystemTime::now();
    let original = "first prompt";
    for continued in [false, true] {
        let retry = TurnIntent::retry(vec![text(original)], continued, "failed\nmore", until);
        assert!(!retry.runnable("paused", 5));
        assert!(retry.runnable("in_work", 0));
        let TurnIntent::Retry {
            blocks,
            until: deadline,
        } = retry
        else {
            panic!("expected a retry");
        };
        assert_eq!(deadline, until);
        let expected = if continued {
            prompt::continue_after("failed")
        } else {
            original.into()
        };
        assert_eq!(prompt_text(&blocks), [expected.as_str()]);
    }
}
