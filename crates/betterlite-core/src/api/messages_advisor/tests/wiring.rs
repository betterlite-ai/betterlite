use std::sync::{Arc, Mutex, Weak};

use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::credentials::AdvisorCredentials;
use super::super::sub_call::{AdvisorSubCall, install, status_class, wired_port};

#[test]
fn supplied_reads_the_key_and_base_text() {
    let empty = AdvisorCredentials {
        api_key: Some(SecretString::from("")),
        api_base: Some(String::new()),
    };
    assert!(!empty.supplied());
    let key_only = AdvisorCredentials {
        api_key: Some(SecretString::from("deploy-key")),
        api_base: Some(String::new()),
    };
    assert!(key_only.supplied());
    let base_only = AdvisorCredentials {
        api_key: Some(SecretString::from("")),
        api_base: Some("https://advisor.example".to_owned()),
    };
    assert!(base_only.supplied());
}

#[test]
fn status_class_maps_a_sub_call_status() {
    assert_eq!(status_class(Some(401_u16)), "authentication_error");
    assert_eq!(status_class(Some(403_u16)), "permission_error");
    assert_eq!(status_class(Some(429_u16)), "rate_limit_error");
    assert_eq!(status_class(Some(400_u16)), "invalid_request_error");
    assert_eq!(status_class(Some(500_u16)), "internal_server_error");
    assert_eq!(status_class(None), "internal_server_error");
}

#[test]
fn install_writes_the_port_slot() {
    let slot = Mutex::new(None);
    install(&slot, "wired".to_owned());
    assert_eq!(slot.lock().unwrap().as_deref(), Some("wired"));
}

#[test]
fn dropping_the_last_strong_port_releases_the_slot() {
    let slot: Mutex<Option<Weak<String>>> = Mutex::new(None);
    let strong = Arc::new("wired".to_owned());
    install(&slot, Arc::downgrade(&strong));
    assert_eq!(
        wired_port(&slot).as_deref().map(String::as_str),
        Some("wired")
    );
    drop(strong);
    assert!(wired_port(&slot).is_none());
}

#[test]
fn a_sub_call_stays_out_of_the_wire_form_until_the_transport() {
    let key = SecretString::from("caller-key");
    let messages: &[Json] = &[];
    let kwargs = IndexMap::new();
    let call = AdvisorSubCall {
        model: "advisor-1",
        messages,
        tools: None,
        stream: false,
        max_tokens: 16,
        custom_llm_provider: None,
        api_key: Some(&key),
        api_base: None,
        metadata: Json::Null,
        stop_sequences: None,
        system: None,
        temperature: None,
        thinking: None,
        tool_choice: None,
        top_k: None,
        top_p: None,
        kwargs: &kwargs,
    };
    let encoded = serde_json::to_string(&call).unwrap();
    assert!(!encoded.contains("caller-key"), "{encoded}");
    assert!(!encoded.contains("\"api_key\""), "{encoded}");
    assert_eq!(
        call.api_key.map(|secret| secret.expose_secret().to_owned()),
        Some("caller-key".to_owned())
    );
}
