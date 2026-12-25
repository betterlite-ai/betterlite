#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_compression::compress::CompressionSkippedReason;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_tokenizer::count::Counter;
use betterlite_tokenizer::count::runtime::runtime_counter;
use indexmap::IndexMap;

use super::{Compressor, CompressorError};
use crate::api::compression_interception::engine::{
    CompressionCall, CompressionEngine as _, CompressionOutput,
};
use crate::routes::CallType;

const MODEL: &str = "gpt-4o";
const FIRST_STORY: &str = "The old lighthouse keeper climbed the spiral stairs every evening before sunset and wiped the salt from the great lens while gulls circled the rocks below and the tide rolled in over the shingle beach where the fishing boats waited for morning and the village children gathered driftwood for the winter fires that warmed the small stone cottages along the harbour wall where nets hung drying in the wind and old sailors told long stories about storms that had broken masts and scattered whole fleets across the grey northern sea many years before any of the children were born or the new harbour lights were built by the council";
const SECOND_STORY: &str = "Baking bread at home begins with flour water salt and a little yeast mixed slowly in a wide bowl and then kneaded on a floured table until the dough turns smooth and springs back under a gentle press of the thumb after which it rests under a cloth in a warm corner of the kitchen for an hour or two while it rises and doubles before being shaped into a round loaf scored with a sharp blade and baked in a hot oven until the crust sounds hollow when tapped underneath and the whole house smells of warm bread and toasted grain that every guest remembers";

fn compressor() -> Compressor<Counter> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("")
    .expect("config");
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("proxy");
    let client = Arc::new(ProxiedClient::outbound(&Arc::new(policy)).expect("client"));
    let catalog = BundledCatalog::default().get();
    Compressor {
        counter: runtime_counter(&config, &client, &catalog).expect("counter"),
    }
}

fn turn(role: &str, content: &str) -> Json {
    Json::Object(IndexMap::from([
        (String::from("role"), Json::Text(String::from(role))),
        (String::from("content"), Json::Text(String::from(content))),
    ]))
}

fn long_history() -> Vec<Json> {
    vec![
        turn("user", FIRST_STORY),
        turn("assistant", "Noted."),
        turn("user", SECOND_STORY),
        turn("assistant", "Noted."),
        turn("user", "What is the capital of France?"),
    ]
}

async fn compressed(
    history: &[Json],
    embedding_model: Option<&str>,
) -> Result<CompressionOutput, CompressorError> {
    let call = CompressionCall {
        model: MODEL,
        call_type: CallType::AnthropicMessages,
        messages: history,
        compression_trigger: 100,
        compression_target: None,
        embedding_model,
        embedding_model_params: None,
    };
    compressor().compress(&call).await
}

#[tokio::test]
async fn an_embedding_model_is_refused_before_counting() {
    let Err(CompressorError::EmbeddingModel { model }) =
        compressed(&long_history(), Some("text-embedding-3-small")).await
    else {
        panic!("the embedding model was not refused");
    };
    assert_eq!(model, "text-embedding-3-small");
}

#[tokio::test]
async fn a_short_history_stays_below_the_trigger() {
    let history = vec![turn("user", "hi")];
    let output = compressed(&history, None).await.expect("compress");
    assert_eq!(
        output.skipped_reason,
        Some(CompressionSkippedReason::BelowTrigger)
    );
    assert_eq!(output.messages, history);
    assert!(output.cache.is_empty());
    assert!(output.tools.is_empty());
    assert!(matches!(output.original_tokens, Json::Number(_)));
    assert_eq!(output.original_tokens, output.compressed_tokens);
}

#[tokio::test]
async fn a_long_history_stubs_the_turns_over_the_target() {
    let history = long_history();
    let output = compressed(&history, None).await.expect("compress");
    assert_eq!(output.skipped_reason, None);
    assert_eq!(
        output.cache.keys().map(String::as_str).collect::<Vec<_>>(),
        ["message_0", "message_2"]
    );
    assert_eq!(
        output.cache.get("message_0").map(String::as_str),
        Some(FIRST_STORY)
    );
    assert_eq!(output.messages.len(), history.len());
    assert_ne!(output.messages.first(), history.first());
    assert_eq!(output.messages.last(), history.last());
    assert_eq!(output.tools.len(), 1);
}
