#![cfg(test)]

#[tokio::test]
async fn text_headers() {
    use crate::prepared::tests::text_headers as fixture;

    use super::subscription_prepared;
    use super::{
        CHAT, REPLY_BODY, Subscription, chat_operation, copilot_key, execute, fixture as server,
        prepared_chat, subscriber,
    };
    use crate::provider::subscription::SubscriptionOperation;
    let root = tempfile::tempdir().unwrap();
    let (serving, base) = server(REPLY_BODY);
    copilot_key(root.path(), "copilot-key", &base);
    let target = subscriber(root.path(), "https://chatgpt.example", false);
    let operation = chat_operation("gpt-4o", CHAT, false);
    let member = Subscription::GithubCopilot;
    let prepared = prepared_chat(member, &operation, &target);
    fixture::supplied(&operation)
        .scope(execute(member, &prepared, &target))
        .await
        .unwrap();
    let SubscriptionOperation::Chat(retained) = &subscription_prepared(&prepared).operation else {
        panic!("expected chat")
    };
    fixture::private(&retained.request);
    let sent = serving.finish().unwrap();
    assert!(sent.head.contains("x-trace: visible"));
    assert!(sent.head.contains("cookie: credential-sentinel"));
    fixture::clean(sent.body.as_bytes());
}
