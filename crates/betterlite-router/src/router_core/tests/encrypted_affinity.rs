use std::sync::Mutex;

use betterlite_core::api::response_id_codecs::encrypted::{
    build_encrypted_item_id, wrap_encrypted_content,
};
use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::support::{
    Fixture, RequestSetup, group_and_ids, object, picked, run_route, seeded, text,
};
use crate::affinity_claims::identity::AffinityFlag;
use crate::deployment_affinity::DeploymentAffinity;
use crate::deployment_affinity::tests::support::{
    Fixture as AffinityFixture, pin, settings, user_pin,
};
use crate::responses_affinity::config::{AffinitySettings, ENABLED_FLAG};
use crate::responses_affinity::history::AffinityRequest;
use crate::router_core::attempt::AttemptResult;
use crate::router_core::services::RouteServices;
use crate::strategy_dispatch::strategy::RoutingStrategy;

// A router with EncryptedContentAffinityCheck registered, and DeploymentAffinityCheck beside it when given.
struct EncryptedRegistered {
    settings: AffinitySettings,
    affinity: Option<DeploymentAffinity>,
}

impl RouteServices for EncryptedRegistered {
    fn responses_affinity(&self) -> Option<&AffinitySettings> {
        Some(&self.settings)
    }

    fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        self.affinity.as_ref()
    }
}

// A follow-up Responses request whose input carries the reasoning item the origin minted, with a litellm_metadata dict.
fn follow_up(origin: &str) -> Mutex<AffinityRequest> {
    let reasoning = object(&[
        ("type", text("reasoning")),
        ("id", text(&build_encrypted_item_id(origin, "r1"))),
        (
            "encrypted_content",
            text(&wrap_encrypted_content("cipher", origin)),
        ),
    ]);
    Mutex::new(AffinityRequest {
        input: Some(Record::from_json(Json::List(vec![Json::Object(reasoning)]))),
        messages: None,
        request_messages: None,
        metadata: Some(Json::Object(JsonObject::new())),
        pinned: false,
    })
}

async fn route_follow_up(services: &EncryptedRegistered, setup: &RequestSetup) -> AttemptResult {
    let fixture = Fixture::plain(group_and_ids(&[("gpt-4o", "a"), ("gpt-4o", "b")]));
    let mut random = seeded();
    run_route(
        &fixture,
        setup,
        services,
        RoutingStrategy::SimpleShuffle,
        &mut random,
    )
    .await
    .unwrap()
}

// The check pins the follow-up to its origin, so no strategy picks, and flags the request for the response path.
#[tokio::test]
async fn encrypted_affinity_pins_the_origin_and_flags_the_metadata() {
    let services = EncryptedRegistered {
        settings: AffinitySettings::default(),
        affinity: None,
    };
    let mut setup = RequestSetup::new("gpt-4o");
    setup.affinity = Some(follow_up("b"));
    let result = route_follow_up(&services, &setup).await;
    assert_eq!(picked(&result), "b");
    assert!(result.strategy.is_none());
    let parts = setup.affinity.unwrap().into_inner().unwrap();
    assert!(parts.pinned);
    let flagged = object(&[(ENABLED_FLAG, Json::Bool(true))]);
    assert_eq!(parts.metadata, Some(Json::Object(flagged)));
}

// _add_encrypted_content_affinity_check moves the check ahead of DeploymentAffinityCheck, so the origin beats the caller's pin; a route without the request parts leaves the pin to decide.
#[tokio::test]
async fn encrypted_affinity_runs_before_the_deployment_affinity_pin() {
    let affinity = AffinityFixture::new(settings(&[AffinityFlag::Deployment]), &[]);
    affinity.seed(&user_pin("key"), &pin("a"), 600);
    let services = EncryptedRegistered {
        settings: AffinitySettings::default(),
        affinity: Some(affinity.service),
    };
    let mut setup = RequestSetup::new("gpt-4o");
    setup.request_kwargs =
        Some(serde_json::from_str(r#"{"metadata": {"user_api_key_hash": "key"}}"#).unwrap());
    let caller_only = route_follow_up(&services, &setup).await;
    setup.affinity = Some(follow_up("b"));
    let follow_up_result = route_follow_up(&services, &setup).await;
    assert_eq!(picked(&caller_only), "a");
    assert_eq!(picked(&follow_up_result), "b");
}
