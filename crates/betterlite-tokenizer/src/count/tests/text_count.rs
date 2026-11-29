use std::sync::Arc;

use betterlite_models::catalog::ModelCatalog;
use futures_util::FutureExt as _;

use crate::count::messages::{count_messages, message_params};
use crate::count::request::Message;
use crate::count::text::TextCount as _;
use crate::count::text::{Counted, Texter};
use crate::engine::Engine;
use crate::engine::assets;
use crate::engine::tiktoken::{Encoding, TiktokenEngine};

use super::support;

fn cl100k() -> Engine {
    let data = assets::bundled(Encoding::Cl100kBase).unwrap();
    Engine::Tiktoken(Arc::new(
        TiktokenEngine::from_bpe_file(Encoding::Cl100kBase, &data).unwrap(),
    ))
}

fn messages() -> Vec<Message> {
    serde_json::from_str(r#"[{"role": "user", "content": "Hello"}]"#).unwrap()
}

#[test]
fn the_message_walk_counts_through_a_bare_engine_in_one_poll() {
    let engine = cl100k();
    let params = message_params("gpt-4o", &ModelCatalog::default());
    let counted = count_messages(&engine, params, &messages()).now_or_never();
    // 3 tokens per message, the role and the content, counted without yielding
    assert_eq!(counted.expect("the walk is ready").unwrap(), 5);
}

#[tokio::test]
async fn the_message_walk_counts_the_same_through_the_texter() {
    let settings = support::settings(4_000_000, 100_000, false);
    let service = support::service(settings);
    let counted = Counted {
        engine: cl100k(),
        chunks: None,
    };
    let texter = Texter {
        counter: service.as_ref(),
        counted: &counted,
        max_exact_chars: settings.max_exact_chars,
    };
    let params = message_params("gpt-4o", &ModelCatalog::default());
    assert_eq!(
        count_messages(&texter, params, &messages()).await.unwrap(),
        5
    );
}

#[tokio::test]
async fn a_bare_engine_counts_a_text_in_one_poll() {
    let engine = cl100k();
    assert_eq!(engine.count_text("hello world").await.unwrap(), 2);
}
