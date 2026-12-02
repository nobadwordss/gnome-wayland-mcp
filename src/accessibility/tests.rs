use super::*;
use serde_json::{from_value, json};

#[test]
fn defaults_and_hard_limits() -> Result<()> {
    let defaults: TreeOptions = from_value(json!({}))?;
    assert!(!defaults.include_text);
    assert_eq!((defaults.max_nodes, defaults.max_depth), (256, 32));
    for (nodes, depth, valid) in [
        (1, 0, true),
        (1024, 64, true),
        (0, 1, false),
        (1025, 32, false),
        (256, 65, false),
    ] {
        let options: TreeOptions = from_value(json!({"max_nodes": nodes, "max_depth": depth}))?;
        assert_eq!(options.validate().is_ok(), valid);
    }
    Ok(())
}

#[test]
fn truncate_at_character_not_byte_offset() {
    let exact = "한🌱".repeat(128);
    let mut text = exact.clone();
    assert!(!truncate_text(&mut text));
    text.push('글');
    assert!(truncate_text(&mut text));
    assert_eq!(text, exact);
}

#[test]
fn password_role_and_unknown_or_protected_states_withhold_text() {
    let states = state_names(&[(1 << 4) | (1 << 12) | (1 << 24), 1 << 11]);
    assert_eq!(states, ["checked", "focused", "sensitive", "read-only"]);
    assert!(can_read_text(61, "text-box", &states));
    assert!(!can_read_text(PASSWORD_TEXT, "text-box", &states));
    assert!(!can_read_text(61, "password-text", &states));
    for states in [
        vec!["protected".into()],
        vec!["password".into()],
        state_names(&[0, 1 << 31]),
        state_names(&[0, 0, 1]),
    ] {
        assert!(!can_read_text(61, "text-box", &states));
    }
}

#[test]
fn json_budget_includes_escaping_and_truncation_metadata() -> Result<()> {
    let mut tree = Tree::default();
    loop {
        let id = tree.nodes.len();
        let node = Node {
            id,
            parent: None,
            depth: 0,
            role: "text".into(),
            name: "\0\"\\\n".repeat(100),
            states: vec![],
            text: Some("🌱".repeat(MAX_TEXT)),
            text_truncated: true,
        };
        if !tree.push(node)? {
            break;
        }
        assert_eq!(tree.reason, Some("max_text"));
    }
    tree.skipped = usize::MAX;
    assert!(tree.truncated && !tree.nodes.is_empty());
    assert_eq!(tree.reason, Some("max_bytes"));
    assert!(serde_json::to_vec(&tree)?.len() <= MAX_BYTES);
    Ok(())
}

#[tokio::test]
async fn skip_failed_reads_and_continue_with_the_next_widget() {
    let mut tree = Tree::default();
    assert_eq!(
        tree.widget(async { anyhow::bail!("widget disappeared") })
            .await,
        None::<usize>
    );
    assert_eq!(tree.skipped, 1);
    assert!(!tree.truncated);
    assert_eq!(tree.widget(async { Ok(42) }).await, Some(42));
}
