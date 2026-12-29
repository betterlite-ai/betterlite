use std::collections::BTreeSet;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use betterlite_context::anthropic_catalog_lookup::exact_capability;
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_model_sets::ProviderModelSet;
use betterlite_models::reload::{BundledSource, ReloadOutcome};
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server::proxy_router::registrations::RouterRegistrations;
use betterlite_server_ops::periodic_reloads::sources::{
    HttpCatalogSource, ModelCostMapSource as _, catalog_service, catalog_source,
};
use futures_util::FutureExt as _;
use serde_json::Number;

use super::support::{BootEnv, config_with_lookup, environment, run_without_cache};
use crate::deployment_sync::ports::DeploymentRouter as _;
use crate::deployment_sync::router_port::HandleRouter;

const DEPLOYMENTS: &str = "
model_list:
  - model_name: old
    litellm_params: {model: openai/gpt-4o}
    model_info: {id: gone, input_cost_per_token: 4}
  - model_name: waiting
    litellm_params: {model: new-backend}
    model_info: {id: admitted, input_cost_per_token: 7}
";

fn boot(env: &BootEnv) -> (HandleRouter, HttpCatalogSource) {
    let mut config = config_with_lookup(DEPLOYMENTS, &[("LITELLM_LOCAL_MODEL_COST_MAP", "True")]);
    let service = catalog_service(
        &config.sections.catalog_source,
        RouterRegistrations {
            router: Arc::clone(&env.router),
        },
    );
    run_without_cache(env, &mut config).unwrap();
    *service.bundled.lock().unwrap() = BundledCatalog {
        asset: || Ok(br#"{"new-backend":{"litellm_provider":"anthropic","mode":"chat"}}"#.to_vec()),
        cached: None,
    };
    let port = HandleRouter::new(
        Arc::clone(&env.router),
        Arc::clone(&env.live_secrets.environment),
        env.secrets.clone(),
        env.timezones.clone(),
        SelfHostedLookups {
            client: env.client.clone(),
            credentials: SelfHostedCredentials::default(),
        },
    );
    let fetch = HttpFetch::new(config.litellm_settings.proxy_trust, &env.environment).unwrap();
    (port, catalog_source(service, Arc::new(fetch)).unwrap())
}

#[test]
fn reload_waits_for_a_staged_deletion_before_admitting_a_backend() {
    let env = BootEnv::new(environment(&[]));
    let (port, source) = boot(&env);
    let router = env.router().unwrap();
    assert_eq!(router.catalog_snapshot().provider_unresolved.len(), 1);
    let service = &source.service;
    let original = service.current.load();
    let sync = env.router.reconcile_lock.try_lock().unwrap();
    let kept = service.adopt_bundled(BundledSource::Local, (service.clock)());
    assert!(Arc::ptr_eq(&original, &kept));
    let mut reload = source.refetch_cost_map();
    let (observed, result) = mpsc::sync_channel(1);
    thread::scope(|scope| {
        let before = router.live_snapshot();
        let paused = router.catalog.read().unwrap();
        let deletion = scope.spawn(|| port.delete_deployment("gone"));
        // The live cost snapshot swaps after staging, before sync publishes the deployment catalog.
        while Arc::ptr_eq(&before, &router.live_snapshot()) {
            assert!(!deletion.is_finished());
            thread::yield_now();
        }
        drop(router.registry.lock().unwrap());
        let reader = scope.spawn(|| observed.send(reload.as_mut().now_or_never().is_none()));
        assert!(result.recv_timeout(Duration::from_secs(10)).unwrap());
        reader.join().unwrap().unwrap();
        assert!(Arc::ptr_eq(&original, &service.current.load()));
        drop(paused);
        deletion.join().unwrap();
    });
    drop(sync);
    let outcome = reload.now_or_never().unwrap();
    assert!(matches!(outcome, ReloadOutcome::Reloaded(_)));
    let served = router.catalog_snapshot();
    assert_eq!(served.id_index.get("admitted"), Some(&0));
    assert!(!served.id_index.contains_key("gone"));
    let registry = router.registry.lock().unwrap();
    assert!(registry.model_cost.contains_key("admitted"));
    assert!(!registry.model_cost.contains_key("gone"));
}

#[test]
fn upsert_at_the_history_limit_keeps_new_prices_and_fast_mode() {
    let env = BootEnv::new(environment(&[]));
    let (port, _source) = boot(&env);
    let router = env.router().unwrap();
    fill_history(&router);
    let deployment = serde_json::from_str(
        r#"{"model_name":"fresh","litellm_params":{"model":"openai/gpt-4o"},
        "model_info":{"id":"fresh-id","litellm_provider":"openai",
        "input_cost_per_token":7,"supports_fast_mode":true}}"#,
    )
    .unwrap();
    assert!(port.upsert_deployment(deployment));
    let costs = router.costs();
    assert!((router.inferred)("inactive-19999").is_none());
    let row: JsonObject = serde_json::from_str(costs.map.entries["fresh-id"].get()).unwrap();
    assert_eq!(
        row["input_cost_per_token"],
        Json::Number(Number::from(7_u64))
    );
    let fast = exact_capability(&costs.fast_mode, "fresh-id", "supports_fast_mode").unwrap();
    assert_eq!(fast, Some(true));
    let retained = &costs.memberships.sets;
    assert!(retained[&ProviderModelSet::OpenAiChatCompletion].contains("fresh-id"));
    assert!(!retained[&ProviderModelSet::Anthropic].contains("inactive-19999"));
}

fn fill_history(router: &ProxyRouter) {
    let mut before = router.registry.lock().unwrap();
    let sets = &mut before.provider_sets.sets;
    let count = router
        .costs()
        .memberships
        .sets
        .values()
        .map(BTreeSet::len)
        .sum::<usize>();
    sets.entry(ProviderModelSet::Anthropic)
        .or_default()
        .extend((count..20_000).map(|id| format!("inactive-{id}")));
    router.refresh_cost_map(&before).unwrap();
}

fn openrouter_entry(id: &str, model: &str) -> JsonObject {
    let raw = format!(
        r#"{{"model_name":"route","litellm_params":{{"model":"openrouter/{model}"}},
        "model_info":{{"id":"{id}","litellm_provider":"openrouter"}}}}"#
    );
    serde_json::from_str(&raw).unwrap()
}

#[test]
fn upsert_at_capacity_routes_normalized_openrouter_names() {
    let env = BootEnv::new(environment(&[]));
    let (port, _source) = boot(&env);
    let router = env.router().unwrap();
    let wildcard = serde_json::from_str(
        r#"{"model_name":"openrouter/*","litellm_params":{"model":"openrouter/*"},"model_info":{"id":"wild"}}"#,
    ).unwrap();
    assert!(port.upsert_deployment(wildcard));
    let stable = serde_json::from_str(
        r#"{"model_name":"fixed","litellm_params":{"model":"openai/stable-backend"},
        "model_info":{"id":"fixed/id","litellm_provider":"openai"}}"#,
    )
    .unwrap();
    assert!(port.upsert_deployment(stable));
    fill_history(&router);
    assert!(port.upsert_deployment(openrouter_entry("fresh-id", "fresh")));
    let ids = router
        .catalog_queries(&router.catalog_snapshot(), &router.indexes_snapshot())
        .lookup
        .candidate_model_ids("fresh", None)
        .unwrap();
    assert!(ids.contains("wild"));
    let costs = router.costs();
    let memberships = &costs.memberships.sets;
    assert!(memberships[&ProviderModelSet::Openrouter].contains("fresh"));
    assert!(memberships[&ProviderModelSet::OpenAiChatCompletion].contains("fixed/id"));
}

#[test]
fn upsert_at_capacity_keeps_an_inherited_openrouter_membership() {
    let env = BootEnv::new(environment(&[]));
    let (port, source) = boot(&env);
    let router = env.router().unwrap();
    let service = &source.service;
    *service.bundled.lock().unwrap() = BundledCatalog {
        asset: || {
            Ok(br#"{"openrouter/fresh":{"litellm_provider":"openrouter","mode":"chat","input_cost_per_token":2}}"#.to_vec())
        },
        cached: None,
    };
    let adopted = service.adopt_bundled(BundledSource::Local, (service.clock)());
    assert!(Arc::ptr_eq(&adopted, &router.lookup.model_cost.load()));
    let wildcard = serde_json::from_str(
        r#"{"model_name":"openrouter/*","litellm_params":{"model":"openrouter/*"},"model_info":{"id":"wild"}}"#,
    ).unwrap();
    assert!(port.upsert_deployment(wildcard));
    let off_peak = serde_json::from_str(
        r#"{"model_name":"night","litellm_params":{"model":"openrouter/fresh"},
        "model_info":{"id":"night-id","off_peak_pricing":{"window":"night"}}}"#,
    )
    .unwrap();
    assert!(port.upsert_deployment(off_peak));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    fill_history(&router);
    assert!(port.upsert_deployment(openrouter_entry("unrelated-id", "unrelated")));
    assert!((router.inferred)("inactive-19999").is_none());
    let ids = router
        .catalog_queries(&router.catalog_snapshot(), &router.indexes_snapshot())
        .lookup
        .candidate_model_ids("fresh", None)
        .unwrap();
    assert!(ids.contains("wild"));
}

#[test]
fn upsert_at_capacity_restores_a_deleted_backend_under_a_new_id() {
    let env = BootEnv::new(environment(&[]));
    let (port, _source) = boot(&env);
    let router = env.router().unwrap();
    let wildcard = serde_json::from_str(
        r#"{"model_name":"openrouter/*","litellm_params":{"model":"openrouter/*"},"model_info":{"id":"wild"}}"#,
    ).unwrap();
    assert!(port.upsert_deployment(wildcard));
    assert!(port.upsert_deployment(openrouter_entry("old-id", "fresh")));
    port.delete_deployment("old-id");
    fill_history(&router);
    assert!(port.upsert_deployment(openrouter_entry("new-id", "fresh")));
    let ids = router
        .catalog_queries(&router.catalog_snapshot(), &router.indexes_snapshot())
        .lookup
        .candidate_model_ids("fresh", None)
        .unwrap();
    assert!(ids.contains("wild"));
    assert!((router.inferred)("old-id").is_none());
    assert_eq!((router.inferred)("new-id").as_deref(), Some("openrouter"));
}

#[test]
fn unrelated_upsert_preserves_an_oversized_active_batch() {
    let env = BootEnv::new(environment(&[]));
    let (port, _source) = boot(&env);
    let router = env.router().unwrap();
    assert!(port.upsert_deployment(openrouter_entry("first-id", "fresh")));
    let mut batch = router.registry.lock().unwrap();
    let active = (0..20_001_usize)
        .map(|id| format!("active-{id}"))
        .collect::<BTreeSet<_>>();
    let info = JsonObject::from_iter([(
        "litellm_provider".to_owned(),
        Json::Text("anthropic".to_owned()),
    )]);
    batch
        .runtime_registered
        .extend(active.iter().map(|name| (name.clone(), info.clone())));
    batch
        .provider_sets
        .sets
        .insert(ProviderModelSet::Anthropic, active);
    router.refresh_cost_map(&batch).unwrap();
    drop(batch);
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    assert!(port.upsert_deployment(openrouter_entry("second-id", "unrelated")));
    assert_eq!((router.inferred)("fresh").as_deref(), Some("openrouter"));
    assert_eq!(
        (router.inferred)("unrelated").as_deref(),
        Some("openrouter")
    );
    assert_eq!(
        (router.inferred)("active-20000").as_deref(),
        Some("anthropic")
    );
}

#[test]
fn replacements_and_deletions_cannot_keep_unbounded_registration_history() {
    let env = BootEnv::new(environment(&[]));
    let (port, _source) = boot(&env);
    let router = env.router().unwrap();
    assert!(port.upsert_deployment(openrouter_entry("repointed", "first")));
    assert!(port.upsert_deployment(openrouter_entry("repointed", "second")));
    assert!(port.upsert_deployment(openrouter_entry("deleted", "third")));
    port.delete_deployment("deleted");
    fill_history(&router);
    assert!(port.upsert_deployment(openrouter_entry("last", "fourth")));
    let after = router.costs();
    let sets = &after.memberships.sets;
    assert!(sets.values().map(BTreeSet::len).sum::<usize>() <= 20_000);
    let names = &sets[&ProviderModelSet::Openrouter];
    assert!(names.contains("second"));
    assert!(names.contains("fourth"));
    assert!(!names.contains("first"));
    assert!(!names.contains("third"));
    assert!(!names.contains("deleted"));
    drop(after);
    assert!((router.inferred)("deleted").is_none());
    port.delete_deployment("last");
    fill_history(&router);
    assert!(port.upsert_deployment(openrouter_entry("replacement", "fifth")));
    assert!((router.inferred)("fourth").is_none());
    assert_eq!((router.inferred)("second").as_deref(), Some("openrouter"));
}
