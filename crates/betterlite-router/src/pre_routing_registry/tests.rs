#![cfg(test)]
use super::{
    Request, Strategy,
    attempt::record,
    bindings::{Bindings, session},
    support::{Offline, load},
};
use crate::cache_cost_routing::PreRoutingResponse;
use crate::deployment_catalog::error::CatalogLookupError;
use crate::redis_failure_policy::Settings as Breaker;
use crate::router_predicates::JsonMap;
use crate::routing_state_store::{
    RedisSettings, RoutingStateStore, Settings, test_support::FakeRedis,
};
use betterlite_config::loader::ConfigLoader;
use betterlite_models::decisions::Json;
use futures_util::FutureExt as _;
use rstest::rstest;
use serde_json::from_str;
use std::{collections::BTreeMap, sync::Arc, time::Duration};
const ROUTES: &str = include_str!("fixtures/routes.json");
const KEY: &str = "claude_code_session_router:v1:caller:A_b-c123";
const PARENT: &str = r#"{"metadata":{"user_api_key_hash":"caller"},"proxy_server_request":{"headers":{"X-Claude-Code-Session-Id":"A_b-c123"}}}"#;
const CHILD: &str = r#"{"litellm_metadata":{"user_api_key_hash":"caller"},"proxy_server_request":{"headers":{"x-claude-code-session-id":"A_b-c123","X-Claude-Code-Agent-ID":""}}}"#;
fn request(tags: &str) -> Request<'static> {
    let mut call = Request::default();
    call.tags.extend(tags.split_whitespace().map(str::to_owned));
    call
}
#[rstest]
#[case::semantic("shared", "tier", false, "semantic")]
#[case::complexity("shared", "bandit", true, "complexity")]
#[case::adaptive("shared", "blue", true, "adaptive")]
#[case::quality("other", "red", true, "red")]
#[case::default("other", "", true, "default")]
#[case::plain("shared", "", true, "")]
#[case::fallback("alias", "", false, "semantic")]
#[case::absent("missing", "red", false, "")]
fn pre_routing_registry_behaviors(
    #[case] model: &str,
    #[case] tags: &str,
    #[case] filter: bool,
    #[case] expected: &str,
) {
    let view = load(ROUTES).unwrap();
    let mut call = request(tags);
    call.filter = filter;
    let Some(pick) = view.select(model, &call).unwrap() else {
        assert_eq!(expected, "");
        return;
    };
    assert_eq!(pick.marker.unwrap().id(), Some(expected));
    assert_eq!(pick.matched, !tags.is_empty());
    match pick.strategy {
        Strategy::Semantic(_) => assert_eq!(expected, "semantic"),
        Strategy::Complexity(_) => assert_eq!(expected, "complexity"),
        Strategy::Adaptive(_) => assert_eq!(expected, "adaptive"),
        Strategy::Quality(_) => assert!(matches!(expected, "red" | "default")),
    }
}
#[rstest]
#[case::short("abc1234", false)]
#[case::eight("A_b-c123", true)]
#[case::long("A_b-c123456", true)]
#[case::invalid("a.bb1234", false)]
#[case::wide("\u{e9}1234567", false)]
fn session_bounds(#[case] id: &str, #[case] valid: bool) {
    let source = PARENT.replace("A_b-c123", id);
    let mut kwargs: JsonMap = from_str(&source).unwrap();
    assert_eq!(session(&kwargs).is_some(), valid);
    kwargs.insert("fallback_depth".to_owned(), from_str("1").unwrap());
    assert!(session(&kwargs).is_none());
    kwargs.shift_remove("fallback_depth");
    kwargs.insert("litellm_metadata".to_owned(), Json::Null);
    assert!(session(&kwargs).is_none());
    assert!(session(&from_str(&source.replace("caller", "")).unwrap()).is_none());
}
fn session_key_limit() {
    let id = "a".repeat(987);
    let at = PARENT.replace("A_b-c123", &id);
    let (key, _) = session(&from_str(&at).unwrap()).unwrap();
    assert_eq!(key.as_ref(), KEY.replace("A_b-c123", &id));
    let over = PARENT.replace("A_b-c123", &"a".repeat(988));
    let (bounded, _) = session(&from_str(&over).unwrap()).unwrap();
    let expected = include_str!("fixtures/long-key.txt").trim();
    assert_eq!(bounded.as_ref(), expected);
}
#[tokio::test]
async fn pre_routing_registry_boundaries() {
    session_key_limit();
    shared_bindings().await;
    let mut view = load(ROUTES).unwrap();
    let mut call = request("bandit blue");
    view.settings.tag_filtering_match_any = false;
    let pick = view.select("shared", &call).unwrap().unwrap();
    assert!(matches!(pick.strategy, Strategy::Adaptive(_)));
    let rows = Arc::make_mut(&mut view.catalog);
    rows.remove("adaptive", 2);
    let detached = view.select("shared", &call).unwrap().unwrap();
    assert_eq!(detached.marker.unwrap().id(), Some("quality"));
    view.settings.enable_tag_filtering = Some(true);
    call.tags.clear();
    assert!(view.select("shared", &call).unwrap().is_none());
    let sets = Arc::make_mut(&mut view.strategies);
    sets.semantic.entries.clear();
    sets.complexity.entries.clear();
    sets.quality.entries.clear();
    let index = &mut Arc::make_mut(&mut view.catalog).team_index;
    index.insert(("a".to_owned(), "team".to_owned()), vec![0]);
    index.insert(("b".to_owned(), "team".to_owned()), vec![1]);
    assert!(view.select("team", &call).unwrap().is_none());
    call.authority.proxy_admin = true;
    call.tags.push("blue".to_owned());
    assert!(view.select("shared", &call).unwrap().is_some());
    let model = "team".to_owned();
    let error = view.select(&model, &call).err().unwrap();
    assert_eq!(error, CatalogLookupError::AmbiguousTeams { model });
    call.authority.team_id = Some("c");
    assert!(view.select("team", &call).unwrap().is_none());
    call.authority.team_id = None;
    let copy = Arc::clone(&view.catalog);
    view.catalog = Arc::default();
    let missing = view.select("shared", &call).unwrap().unwrap();
    assert!(missing.marker.is_none());
    view.catalog = copy;
    view.strategies = Arc::default();
    assert!(view.select("team", &call).unwrap().is_none());
}
#[test]
fn records_only_this_attempt() {
    let view = load(ROUTES).unwrap();
    let call = request("tier other");
    let mut pick = view.select("shared", &call).unwrap().unwrap();
    let params = &mut pick.marker.as_mut().unwrap().litellm_params;
    *params = from_str(include_str!("fixtures/params.json")).unwrap();
    let mut kwargs = from_str(include_str!("fixtures/kwargs.json")).unwrap();
    let mut response = PreRoutingResponse {
        model: "middle".to_owned(),
        messages: None,
        session_affinity_ttl_seconds: Some(0),
        litellm_params: Some(from_str(r#"{"rpm":4}"#).unwrap()),
        routing_decision: Some(from_str(include_str!("fixtures/decision.json")).unwrap()),
    };
    let forwarded = record(&mut kwargs, Some(&pick), Some(&response), false);
    assert_eq!(forwarded.0, ["region", "use_xai_oauth", "flag", "tags"]);
    let mut expected: JsonMap = from_str(include_str!("fixtures/expected.json")).unwrap();
    assert_eq!(kwargs, expected);
    let target = from_str(include_str!("fixtures/deployment.json")).unwrap();
    forwarded.before_deployment(&mut kwargs, &target);
    expected.shift_remove("region");
    expected.shift_remove("flag");
    assert_eq!(kwargs, expected);
    kwargs.shift_remove("standard_callback_dynamic_params");
    let decision = response.routing_decision.as_mut().unwrap();
    decision.shift_remove("savings_baseline_model");
    pick.matched = false;
    record(&mut kwargs, Some(&pick), Some(&response), false);
    let Json::Object(bucket) = &kwargs["litellm_metadata"] else {
        panic!()
    };
    assert_eq!(bucket.len(), 2);
    assert_eq!(
        bucket["routing_decision"],
        Json::Object(response.routing_decision.unwrap())
    );
    record::<Offline>(&mut kwargs, None, None, false);
    assert_eq!(kwargs["metadata"], Json::Object(JsonMap::new()));
    assert_eq!(kwargs["litellm_metadata"], Json::Object(JsonMap::new()));
}
async fn shared_bindings() {
    let server = FakeRedis::start().await;
    let port = server.port();
    let yaml = format!("router_settings: {{redis_host: 127.0.0.1, redis_port: {port}}}");
    let lookup = BTreeMap::new();
    let config = ConfigLoader { lookup }.load(&yaml).unwrap();
    let settings = Settings {
        redis: RedisSettings::try_from(&config.sections.routing_state_store).unwrap(),
        breaker: Breaker::from(&config.sections.redis_failure_policy),
    };
    let redis = RoutingStateStore::new(&settings, Arc::new(|| Duration::ZERO)).unwrap();
    let store = Bindings::Redis(&redis);
    let view = load(ROUTES).unwrap();
    bind_parent(&store, &server).await;
    let mut child = from_str(CHILD).unwrap();
    let call = request("");
    let bytes = br#""alias""#.to_vec();
    assert_eq!(server.raw(KEY), Some((bytes.clone(), 3600)));
    server.seed(KEY, &bytes, 1);
    let bound = view.resolve("other", &mut child, &store, &call);
    assert_eq!(bound.await.unwrap(), "shared");
    assert_eq!(server.raw(KEY), Some((bytes, 3600)));
    let stamped = r#"{"user_api_key_hash":"caller","model_group":"alias"}"#;
    let actual = &child["litellm_metadata"];
    assert_eq!(actual, &from_str::<Json>(stamped).unwrap());
    server.seed(KEY, br#""gone""#, 1);
    let stale = view.resolve("other", &mut child, &store, &call);
    assert_eq!(stale.await.unwrap(), "other");
    assert_eq!(server.raw(KEY).unwrap().1, 0);
    server.set_down(true);
    let fallback = view.resolve("other", &mut child, &store, &call);
    assert_eq!(fallback.await.unwrap(), "other");
    let mut parent = from_str(PARENT).unwrap();
    let written = view.resolve("alias", &mut parent, &store, &call);
    assert_eq!(written.await.unwrap(), "shared");
}
async fn bind_parent(store: &Bindings<'_>, server: &FakeRedis) {
    let view = load(ROUTES).unwrap();
    let mut parent = from_str(PARENT).unwrap();
    let mut call = request("");
    call.compaction = true;
    let compact = view.resolve("alias", &mut parent, store, &call);
    assert_eq!(compact.await.unwrap(), "shared");
    assert_eq!(server.raw(KEY), None);
    call.compaction = false;
    let pending = view.resolve("alias", &mut parent, store, &call);
    assert!(pending.now_or_never().is_none());
    assert_eq!(server.raw(KEY), None);
    let bind = view.resolve("alias", &mut parent, store, &call);
    assert_eq!(bind.await.unwrap(), "shared");
}
