use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::callback_logger::resolver::LoggerResolver as _;

use crate::app::callbacks::start;
use crate::routes::tests::state_in;

const OTEL_CALLBACK: &str = "litellm_settings:\n  callbacks: [\"otel\"]\n";
const V2: [(&str, &str); 2] = [("LITELLM_OTEL_V2", "true"), ("OTEL_EXPORTER", "in_memory")];

struct Publication {
    published: bool,
    generic: bool,
}

// build_logging's fill_registry resolves the configured names through the catalog before app::start runs callbacks::start
async fn after_start(source: &str, environment: &[(&str, &str)], configured: bool) -> Publication {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .unwrap();
    let variables = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let state = state_in(&config, variables);
    if configured {
        let otel = state.callback_loggers.resolve("otel", &BTreeMap::new());
        assert!(otel.unwrap().is_some());
    }
    start(&state).await.unwrap();
    let runtime = state.callback_loggers.runtime.as_ref().unwrap();
    let published = runtime.published.lock().unwrap().is_some();
    let generic = runtime.generic.lock().unwrap().is_some();
    Publication { published, generic }
}

#[tokio::test]
async fn otel_v2_off_publishes_no_provider() {
    let after = after_start(OTEL_CALLBACK, &[("OTEL_EXPORTER", "in_memory")], true).await;
    assert!(!after.published);
    assert!(!after.generic);
}

// the server span then shares the catalog logger's provider, and no second generic logger is built
#[tokio::test]
async fn otel_v2_publishes_the_logger_the_catalog_built() {
    let after = after_start(OTEL_CALLBACK, &V2, true).await;
    assert!(after.published);
    assert!(!after.generic);
}

// with no V2 callback configured LiteLLM builds the one generic logger and publishes that
#[tokio::test]
async fn otel_v2_without_a_callback_publishes_the_generic_logger() {
    let after = after_start("", &V2, false).await;
    assert!(after.published);
    assert!(after.generic);
}
