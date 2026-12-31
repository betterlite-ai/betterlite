use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_logging::otel::proxy_runtime::slot::request_slot_scope;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_ops::cache_settings_read::route::stored_cipher;
use rstest::rstest;

use crate::app::callbacks::tenant_destinations::tests::support::{
    RecordingSinks, TENANT_A, attach, basic, build_key, build_provider, end_span, flush,
    langfuse_endpoint, langfuse_entry, logging, no_headers,
};
use crate::routes::tests::state_in;

#[rstest]
#[case::enabled("true", true)]
#[case::disabled("false", false)]
#[tokio::test]
async fn tenant_auth_uses_decrypted_credentials(#[case] flag: &str, #[case] enabled: bool) {
    let environment = BTreeMap::from([("LITELLM_OTEL_V2".to_owned(), flag.to_owned())]);
    let config = ConfigLoader {lookup: environment.clone()}.load(&format!(
        "general_settings:\n  master_key: sk-master\nlitellm_settings:\n  provider_url_destination_allowed_hosts: [{TENANT_A}]\n  allow_dynamic_callback_disabling: false\n"
    )).unwrap();
    let state = state_in(&config, environment);
    let sinks = RecordingSinks::new();
    let fan_out = attach(state.callback_loggers.runtime.as_ref().unwrap(), &sinks);
    let provider = build_provider(fan_out.clone());
    let cipher = stored_cipher(config.general_settings.cipher.clone());
    let plain =
        serde_json::from_str(&logging(&langfuse_entry(TENANT_A, "pk-test", "sk-test"))).unwrap();
    let encrypted = cipher.encrypt(&plain).unwrap();
    assert_ne!(encrypted, plain);
    let key = build_key(&serde_json::to_string(&encrypted).unwrap());
    let destinations = state.auth_admission.destinations.as_ref().unwrap();
    let _scope = request_slot_scope(async {
        destinations.seed(&key, &no_headers()).unwrap();
        end_span(&provider, "auth");
    })
    .await;
    flush(&fan_out);
    let endpoint = langfuse_endpoint(TENANT_A);
    let spans = sinks.spans(&endpoint);
    if enabled {
        let [auth] = spans.as_slice() else {
            panic!("expected exactly one auth span")
        };
        assert_eq!(auth.name, "auth");
        assert!(
            sinks
                .headers(&endpoint)
                .unwrap()
                .contains(&basic("pk-test", "sk-test"))
        );
    } else {
        assert!(spans.is_empty());
        assert!(sinks.headers(&endpoint).is_none());
    }
}
