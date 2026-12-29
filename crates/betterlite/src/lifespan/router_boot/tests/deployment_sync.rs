use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_http::proxy::self_hosted_metadata::SelfHostedCredentials;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::reload::{BundledSource, ReloadOutcome};
use betterlite_router_ports::proxy_router::model_info::SelfHostedLookups;
use betterlite_server::proxy_router::registrations::RouterRegistrations;
use betterlite_server_ops::periodic_reloads::sources::{
    HttpCatalogSource, ModelCostMapSource as _, catalog_service, catalog_source,
};
use futures_util::FutureExt as _;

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
