#![cfg(test)]

use super::{
    AVAILABILITY, Body, Request, RouterConstruction, ServerState, VALIDATION, empty_config, header,
    master_caller, routes, rstest, server_with, to_bytes,
};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_inference::router_preview_validation::catalog::{
    AutoRouterCatalog, AutoRouterCatalogEntry,
};
use betterlite_server_ops::deployment_sync_port::DeploymentSyncPort;
use futures_util::FutureExt as _;
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use tokio::{
    sync::Notify,
    task::yield_now,
    time::{Duration, advance, timeout},
};
use tower::ServiceExt as _;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Startup {
    Cold,
    Loaded,
    Failed,
    Disabled,
    NoDatabase,
    NoRouter,
}

struct Catalog {
    startup: Startup,
    loads: AtomicUsize,
    published: AtomicBool,
    started: Notify,
    release: Notify,
}

impl AutoRouterCatalog for Catalog {
    fn catalog(&self) -> Option<Arc<Vec<AutoRouterCatalogEntry>>> {
        if self.published.load(Ordering::SeqCst) {
            return Some(Arc::new(Vec::new()));
        }
        None
    }
}

impl DeploymentSyncPort for Catalog {
    fn add_deployment(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        self.started.notify_one();
        Box::pin(async move {
            self.release.notified().await;
            self.published
                .store(self.startup != Startup::Failed, Ordering::SeqCst);
        })
    }
}

fn server(startup: Startup) -> (Arc<Catalog>, Arc<ServerState>) {
    let catalog = Arc::new(Catalog {
        startup,
        loads: AtomicUsize::new(0),
        published: AtomicBool::new(startup == Startup::Loaded),
        started: Notify::new(),
        release: Notify::new(),
    });
    let mut config = empty_config();
    config.sections.model_patch.store_model_in_db = startup != Startup::Disabled;
    let state = server_with(&config, |services| {
        services.model_sync.deployment_sync = Arc::<Catalog>::clone(&catalog);
        services.model_sync.auto_router_catalog = Arc::<Catalog>::clone(&catalog);
        if startup != Startup::NoDatabase {
            services.db = Some(Arc::new(PostgresStore { pool: None }));
        }
        if startup != Startup::NoRouter {
            services
                .router
                .install_from_config(&config, false, RouterConstruction::default())
                .unwrap();
        }
    });
    (catalog, state)
}

fn request(path: &str, payload: &'static str) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, "application/json")
        .extension(master_caller())
        .body(Body::from(payload))
        .unwrap()
}

#[rstest]
#[case::cold(Startup::Cold, 1, 200)]
#[case::loaded(Startup::Loaded, 0, 200)]
#[case::failed(Startup::Failed, 1, 503)]
#[case::disabled(Startup::Disabled, 0, 503)]
#[case::no_database(Startup::NoDatabase, 0, 503)]
#[case::no_router(Startup::NoRouter, 0, 503)]
#[tokio::test(start_paused = true)]
async fn router_preview_validation_behaviors(
    #[case] startup: Startup,
    #[case] loads: usize,
    #[case] status: u16,
) {
    let (catalog, state) = server(startup);
    let app = routes(&state);
    if loads > 0 {
        timeout(Duration::from_secs(1), catalog.started.notified())
            .await
            .unwrap();
    }
    let send = |path: &'static str| {
        app.clone()
            .oneshot(request(path, r#"{"complexity_router_config":{}}"#))
    };
    let validation = timeout(Duration::from_secs(1), send(VALIDATION))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(validation.status().as_u16(), 200);
    let mut first = Box::pin(send(AVAILABILITY));
    if loads > 0 {
        assert!(first.as_mut().now_or_never().is_none());
    }
    catalog.release.notify_one();
    assert_eq!(first.await.unwrap().status().as_u16(), status);
    assert_eq!(send(AVAILABILITY).await.unwrap().status().as_u16(), status);
    assert_eq!(catalog.loads.load(Ordering::SeqCst), loads);
}

#[rstest]
#[case::new_router("{}", false)]
#[case::saved_router(r#"{"saved_model_id":"saved"}"#, false)]
#[case::published_during_sync("{}", true)]
#[tokio::test(start_paused = true)]
async fn router_preview_validation_boundaries(#[case] body: &'static str, #[case] published: bool) {
    let (catalog, state) = server(Startup::Cold);
    let app = routes(&state);
    let mut waiting = Box::pin(app.clone().oneshot(request(AVAILABILITY, body)));
    assert!(waiting.as_mut().now_or_never().is_none());
    yield_now().await;
    advance(Duration::from_millis(4999)).await;
    assert!(waiting.as_mut().now_or_never().is_none());
    catalog.published.store(published, Ordering::SeqCst);
    let response = timeout(Duration::from_millis(10), waiting)
        .await
        .unwrap()
        .unwrap();
    if published {
        assert_eq!(response.status().as_u16(), 200);
    } else {
        assert_eq!(response.status().as_u16(), 503);
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            r#"{"detail":"Auto-router availability is unavailable"}"#
        );
    }
    catalog.release.notify_one();
    let next = app.oneshot(request(AVAILABILITY, "{}")).await.unwrap();
    assert_eq!(next.status().as_u16(), 200);
    assert_eq!(catalog.loads.load(Ordering::SeqCst), 1);
}
