//! Provider continuation state is bookkeeping: it rides with the assistant
//! message that produced it and never becomes content a frontend renders.

use dx_core::{Content, Continuation, Message};
use serde_json::json;

const SENTINEL: &str = "CONTINUATION-SENTINEL";

fn state() -> Continuation {
    Continuation::new(
        "signed-provider",
        "signed-model",
        json!({ "opaque": SENTINEL }),
    )
}

#[test]
fn debug_redacts_the_payload() {
    let rendered = format!("{:?}", state());

    assert!(rendered.contains("signed-provider"), "{rendered}");
    assert!(rendered.contains("signed-model"), "{rendered}");
    assert!(rendered.contains("redacted"), "{rendered}");
    assert!(!rendered.contains(SENTINEL), "{rendered}");
}

#[test]
fn only_the_exact_origin_matches() {
    let state = state();

    assert!(state.is_from("signed-provider", "signed-model"));

    for (provider, model) in [
        ("signed-provider", "signed-model-preview"),
        ("openrouter", "signed-model"),
        ("signed-provider", ""),
    ] {
        assert!(!state.is_from(provider, model), "{provider}/{model}");
    }
}

#[test]
fn the_journal_shape_is_one_tagged_content_kind() {
    let message = Message::assistant(vec![
        Content::text("answer"),
        Content::continuation(state()),
    ]);
    let encoded = serde_json::to_value(&message).expect("encodes");

    assert_eq!(encoded["content"][1]["kind"], json!("continuation"));
    assert_eq!(encoded["content"][1]["provider"], json!("signed-provider"));
    assert_eq!(encoded["content"][1]["model"], json!("signed-model"));
    assert_eq!(encoded["content"][1]["payload"]["opaque"], json!(SENTINEL));

    let decoded: Message = serde_json::from_value(encoded).expect("decodes");

    assert_eq!(decoded, message);
}

#[test]
fn without_continuation_reports_nothing_left_to_send() {
    let state_only = Message::assistant(vec![Content::continuation(state())]);

    assert!(state_only.without_continuation().is_none());

    let already_empty = Message::assistant(Vec::new());

    assert!(already_empty.without_continuation().is_none());

    let answer = Message::assistant(vec![
        Content::text("answer"),
        Content::continuation(state()),
    ]);
    let stripped = answer
        .without_continuation()
        .expect("the visible text is still there to send");

    assert_eq!(stripped, Message::assistant(vec![Content::text("answer")]));
}

#[test]
fn continuation_state_never_becomes_visible_content() {
    let message = Message::assistant(vec![
        Content::text("answer"),
        Content::continuation(state()),
    ]);

    assert_eq!(message.text(), "answer");
    assert_eq!(message.images().count(), 0);
    assert_eq!(message.tool_calls().count(), 0);
    assert_eq!(message.results().count(), 0);
    assert_eq!(message.continuation(), Some(&state()));
}
