use std::collections::BTreeMap;

use betterlite_auth::auth_admission::ports::TenantDestinations as _;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::otel::proxy_runtime::slot::request_slot_scope;
use betterlite_models::decisions::Json;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use opentelemetry_sdk::trace::SpanData;

use crate::app::callbacks::tenant_destinations::tests::support::{
    RecordingSinks, TENANT_A, attach, basic, build_key, build_provider, end_span, flush,
    langfuse_endpoint, langfuse_entry, logging, no_headers,
};
use crate::routes::tests::state_in;
use crate::state::ServerState;

const CONFIG: &str = "general_settings:\n  master_key: sk-tenant-master\nlitellm_settings:\n  provider_url_destination_allowed_hosts:\n    - tenant-a.example\n";

// key generation stores callback_vars encrypted under the server's cipher, the shape the adapter reads back
fn sealed_key(state: &ServerState) -> UserAPIKeyAuth {
    let cipher = stored_cipher(state.config.general_settings.cipher.clone());
    let plain: Json =
        serde_json::from_str(&logging(&langfuse_entry(TENANT_A, "pk-a", "sk-a"))).unwrap();
    let sealed = cipher.encrypt(&plain).unwrap();
    build_key(&serde_json::to_string(&sealed).unwrap())
}

// B8870's sequence over the slots ServerState::new built: the sinks sit on the catalog's runtime, the seed on the admission slot
async fn tenant_export(environment: &[(&str, &str)]) -> (Vec<SpanData>, Option<String>) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(CONFIG)
    .unwrap();
    let variables = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let state = state_in(&config, variables);
    let runtime = state.callback_loggers.runtime.as_ref().unwrap();
    let sinks = RecordingSinks::new();
    let fan_out = attach(runtime, &sinks);
    let provider = build_provider(fan_out.clone());
    let destinations = state.auth_admission.destinations.as_ref().unwrap();
    let key = sealed_key(&state);
    request_slot_scope(async {
        destinations.seed(&key, &no_headers()).unwrap();
        end_span(&provider, "auth");
    })
    .await;
    flush(&fan_out);
    let endpoint = langfuse_endpoint(TENANT_A);
    (sinks.spans(&endpoint), sinks.headers(&endpoint))
}

#[tokio::test]
async fn the_admission_slot_seeds_decrypted_tenant_destinations_over_the_catalog_runtime() {
    let (spans, headers) = tenant_export(&[("LITELLM_OTEL_V2", "true")]).await;
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].name.as_ref(), "auth");
    let credentials = basic("pk-a", "sk-a");
    let encoded = credentials.strip_prefix("Basic ").unwrap();
    assert!(headers.unwrap().contains(encoded));
}

#[tokio::test]
async fn otel_v2_off_seeds_no_tenant_span() {
    let (spans, headers) = tenant_export(&[]).await;
    assert!(spans.is_empty());
    assert!(headers.is_none());
}
