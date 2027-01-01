//! Multimodal image attachments: base64 encoding, agent history conversion,
//! and the real OpenAI-compatible request payload produced against the mock
//! model server.

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{MockModelResponse, MockModelServer};
use metis_agent::adapter::{encode_base64, history_to_agent_messages};
use metis_agent::contracts::{ChatMessage, ImageAttachment, ImageReference, MessageRole};
use metis_agent::{AdapterConfig, AgentAdapter, ProviderConfig, ReadOnlyToolPolicy, RunRequest};
use serde_json::Value;
use tokio::sync::mpsc;
use yoagent::{AgentMessage, Content, Message};

fn provider(model: &MockModelServer) -> ProviderConfig {
    ProviderConfig::new(model.base_url(), "mock-model", "sk-test-secret-key")
        .expect("provider")
        .with_timeout(Duration::from_secs(5))
        .with_system_prompt("You are a test assistant.")
}

fn attachment(number: u32, bytes: &[u8]) -> ImageAttachment {
    ImageAttachment {
        source: None,
        id: format!("img-{number}"),
        number,
        mime_type: "image/png".into(),
        width: 2,
        height: 2,
        bytes: bytes.to_vec(),
        reference: Some(ImageReference { start: 0, end: 0 }),
    }
}

fn chat_user(content: &str, attachments: Vec<ImageAttachment>) -> ChatMessage {
    ChatMessage {
        id: format!("u-{}", content.len()),
        session_id: "session-mm".into(),
        role: MessageRole::User,
        content: content.into(),
        sources: Vec::new(),
        format_version: 1,
        provider_metadata: None,
        created_at: chrono::Utc::now(),
        attachments,
    }
}

fn user_request_content(body: &Value) -> Vec<Value> {
    let messages = body["messages"].as_array().expect("messages array");
    let user = messages
        .iter()
        .rev()
        .find(|message| message["role"] == "user")
        .expect("user message");
    user["content"].as_array().cloned().unwrap_or_else(|| {
        vec![serde_json::json!({"type": "text", "text": user["content"].clone()})]
    })
}

#[test]
fn base64_encoder_matches_rfc4648_vectors() {
    assert_eq!(encode_base64(b""), "");
    assert_eq!(encode_base64(b"f"), "Zg==");
    assert_eq!(encode_base64(b"fo"), "Zm8=");
    assert_eq!(encode_base64(b"foo"), "Zm9v");
    assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    assert_eq!(encode_base64(&[0, 255, 128]), "AP+A");
}

#[test]
fn history_maps_attachments_to_real_image_blocks_with_explicit_numbers() {
    let first = b"\x89PNG-first";
    let third = b"\x89PNG-third";
    let message = chat_user(
        "请看 #图片1 与 #图片3",
        vec![attachment(1, first), attachment(3, third)],
    );
    let converted = history_to_agent_messages(&[message]);
    assert_eq!(converted.len(), 1);
    let AgentMessage::Llm(Message::User { content, .. }) = &converted[0] else {
        panic!("expected user message");
    };
    assert_eq!(content.len(), 3);
    let Content::Text { text } = &content[0] else {
        panic!("expected text legend");
    };
    assert!(text.contains("请看 #图片1 与 #图片3"));
    assert!(text.contains("[附图说明]"));
    assert!(text.contains("#图片1（第1张）"));
    assert!(text.contains("#图片3（第2张）"));
    assert!(!text.contains("#图片2"));
    let Content::Image { data, mime_type } = &content[1] else {
        panic!("expected first image");
    };
    assert_eq!(mime_type, "image/png");
    assert_eq!(data, &encode_base64(first));
    let Content::Image { data, mime_type } = &content[2] else {
        panic!("expected second image");
    };
    assert_eq!(mime_type, "image/png");
    assert_eq!(data, &encode_base64(third));

    // Plain text history stays a single text block (no legend added).
    let plain = history_to_agent_messages(&[chat_user("hello", Vec::new())]);
    let AgentMessage::Llm(Message::User { content, .. }) = &plain[0] else {
        panic!("expected user message");
    };
    assert_eq!(content.len(), 1);
    assert!(matches!(&content[0], Content::Text { text } if text == "hello"));

    // Only-image messages with empty text still convert to multimodal content.
    let only_image = history_to_agent_messages(&[chat_user("", vec![attachment(2, first)])]);
    assert_eq!(only_image.len(), 1);
    let AgentMessage::Llm(Message::User { content, .. }) = &only_image[0] else {
        panic!("expected user message");
    };
    assert_eq!(content.len(), 2);
    let Content::Text { text } = &content[0] else {
        panic!("expected legend");
    };
    assert!(text.contains("#图片2（第1张）"));
    assert!(matches!(content[1], Content::Image { .. }));

    // Invalid mime payloads are dropped; an empty prompt with only invalid
    // attachments produces no message.
    let mut invalid = attachment(4, first);
    invalid.mime_type = "text/plain".into();
    assert!(history_to_agent_messages(&[chat_user("", vec![invalid])]).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_turn_sends_real_image_payload_and_history_images() {
    let model = MockModelServer::start(vec![
        MockModelResponse::text("看到了两张图"),
        MockModelResponse::text("还记得上图"),
    ])
    .await;
    let adapter = AgentAdapter::new(AdapterConfig::new(
        provider(&model),
        Arc::new(ReadOnlyToolPolicy::default()),
    ));
    let first = b"first-png-bytes";
    let third = b"third-png-bytes";
    let attachments = vec![attachment(1, first), attachment(3, third)];
    let (tx, _rx) = mpsc::unbounded_channel();
    let outcome = adapter
        .run_turn(
            RunRequest::new("session-mm", "run-mm-1", "对比 #图片1 和 #图片3")
                .with_attachments(attachments.clone()),
            tx,
        )
        .await
        .expect("multimodal run");
    assert_eq!(outcome.status, metis_agent::contracts::RunStatus::Succeeded);
    let body = model.request_body(0);
    let parts = user_request_content(&body);
    assert_eq!(parts.len(), 3, "legend text + two image parts: {parts:?}");
    assert_eq!(parts[0]["type"], "text");
    let text = parts[0]["text"].as_str().unwrap();
    assert!(text.contains("对比 #图片1 和 #图片3"));
    assert!(text.contains("#图片1（第1张）"));
    assert!(text.contains("#图片3（第2张）"));
    assert_eq!(parts[1]["type"], "image_url");
    assert_eq!(
        parts[1]["image_url"]["url"].as_str().unwrap(),
        format!("data:image/png;base64,{}", encode_base64(first))
    );
    assert_eq!(
        parts[2]["image_url"]["url"].as_str().unwrap(),
        format!("data:image/png;base64,{}", encode_base64(third))
    );

    // A follow-up turn restores the persisted image message into history and
    // only sends the new prompt for the current turn.
    let history = vec![chat_user("对比 #图片1 和 #图片3", attachments)];
    let (tx2, _rx2) = mpsc::unbounded_channel();
    adapter
        .run_turn(
            RunRequest::new("session-mm", "run-mm-2", "刚才第二张编号是什么？")
                .with_history(history),
            tx2,
        )
        .await
        .expect("follow-up run");
    let body2 = model.request_body(1);
    let messages = body2["messages"].as_array().unwrap();
    let user_messages: Vec<&Value> = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .collect();
    assert_eq!(user_messages.len(), 2);
    let history_parts = user_messages[0]["content"].as_array().unwrap();
    assert!(
        history_parts.iter().any(|part| part["type"] == "image_url"),
        "history user message should carry images: {history_parts:?}"
    );
    let last_parts = user_messages[1]["content"]
        .as_array()
        .cloned()
        .unwrap_or_else(|| {
            vec![serde_json::json!({"type": "text", "text": user_messages[1]["content"].clone()})]
        });
    assert_eq!(last_parts.len(), 1);
    assert_eq!(last_parts[0]["type"], "text");
    assert!(
        last_parts[0]["text"]
            .as_str()
            .unwrap()
            .contains("刚才第二张编号是什么？")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_image_turn_without_text_is_accepted() {
    let model = MockModelServer::start(vec![MockModelResponse::text("收到图片")]).await;
    let adapter = AgentAdapter::new(AdapterConfig::new(
        provider(&model),
        Arc::new(ReadOnlyToolPolicy::default()),
    ));
    let (tx, _rx) = mpsc::unbounded_channel();
    adapter
        .run_turn(
            RunRequest::new("session-only-image", "run-only-image", "")
                .with_attachments(vec![attachment(1, b"only-image")]),
            tx,
        )
        .await
        .expect("only-image run");
    let parts = user_request_content(&model.request_body(0));
    assert_eq!(parts.len(), 2);
    let legend = parts[0]["text"].as_str().unwrap();
    assert!(legend.contains("#图片1（第1张）"));
    assert_eq!(parts[1]["type"], "image_url");
}
