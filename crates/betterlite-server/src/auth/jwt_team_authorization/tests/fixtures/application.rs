#![cfg(test)]

use super::fixtures::Scenario;
use super::fixtures::world::{World, lookups};
use super::postgres;
use crate::auth::auth_model_patterns::ModelPatternRule;
use crate::auth::jwt_team_authorization::rule::{JwtTeamAuthorizationRule, VerifiedIdentity};
use crate::auth_context::testing::MASTER_TEXT;
use crate::routes;
use crate::routes::tests::state_for;
use crate::state::jwt_provisioning::Services as IdentityServices;
use crate::state::jwt_team_authorization::Services;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Extension;
use axum::http::{Request, StatusCode};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_config::loader::ConfigLoader;
use deadpool_postgres::Pool;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tower::ServiceExt as _;

#[derive(serde::Deserialize)]
struct Envelope {
    error: ErrorFields,
}
#[derive(serde::Deserialize)]
struct ErrorFields {
    #[serde(rename = "type")]
    error_type: String,
    code: String,
    param: String,
}

async fn downstream(Extension(seen): Extension<Arc<AtomicBool>>) -> &'static str {
    seen.store(true, Ordering::Release);
    "reached"
}

pub(crate) fn serve(
    mut scene: Scenario,
    seen: &Arc<AtomicBool>,
) -> Pin<Box<dyn Future<Output = Response> + Send + '_>> {
    Box::pin(async move {
        let (fixture, pool) = postgres::database().await;
        scene.world.pool = Some(pool.clone());
        let (application, membership_lookup) = application(&scene, seen);
        let mut request = Request::builder()
            .method("POST")
            .uri(&scene.request.route)
            .header("authorization", format!("Bearer {MASTER_TEXT}"));
        for (name, value) in &scene.request.headers {
            request = request.header(name, value);
        }
        let body = scene
            .request
            .requested_model
            .as_ref()
            .map_or_else(String::new, |model| {
                serde_json::to_string(&BTreeMap::from([("model", model)])).unwrap()
            });
        let response = application
            .oneshot(
                request
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_effects(&scene, &pool).await;
        membership_lookup.tasks.close();
        membership_lookup.tasks.wait().await;
        pool.close();
        fixture.close_async().await.unwrap();
        response
    })
}

fn application(scene: &Scenario, seen: &Arc<AtomicBool>) -> (Router, Arc<MembershipLookup>) {
    let yaml = format!(
        "general_settings:\n  master_key: {MASTER_TEXT}\n  enforce_rbac: {}\n  litellm_jwtauth: {}\n",
        scene.enforce_rbac,
        serde_json::to_string(&scene.settings).unwrap()
    );
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(&yaml)
    .unwrap();
    let state = state_for(&config);
    let (installed, membership_lookup) = services(scene);
    *state.jwt_team_authorization.services.lock().unwrap() = Some(installed);
    let handover = VerifiedIdentity {
        input: scene.input.clone(),
        claim_settings: scene.claim_settings.clone(),
        trusted_issuers: Vec::new(),
    };
    let application = routes::router(
        Arc::clone(&state),
        Arc::new(AtomicBool::new(false)),
        Router::new().route(&scene.request.route, post(downstream)),
        Router::new(),
    )
    .layer(Extension(Arc::new(JwtTeamAuthorizationRule)))
    .layer(Extension(handover))
    .layer(Extension(Arc::clone(seen)));
    (application, membership_lookup)
}

fn services(scene: &Scenario) -> (Arc<Services>, Arc<MembershipLookup>) {
    let world = Arc::new(scene.world.clone());
    let (teams, memberships) = lookups(&world);
    let membership_lookup = Arc::new(memberships);
    let identity = Arc::new(IdentityServices {
        orgs: Arc::<World>::clone(&world),
        identity: Arc::<World>::clone(&world),
        end_users: Arc::<World>::clone(&world),
        writes: Arc::<World>::clone(&world),
        cache: Arc::<World>::clone(&world),
        database_connected: true,
    });
    let installed = Arc::new(Services {
        lookup: Arc::new(teams),
        memberships: Arc::clone(&membership_lookup),
        registry: scene.registry.clone(),
        identity,
        models: Arc::new(ModelPatternRule::default()),
        managed: world,
    });
    assert_eq!(format!("{installed:?}"), "JWT authorization services");
    (installed, membership_lookup)
}

async fn assert_effects(scene: &Scenario, pool: &Pool) {
    let count: i64 = pool
        .get()
        .await
        .unwrap()
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE user_id='subject'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    if scene.events().contains(&String::from("identity:true")) {
        assert_eq!(count, 1);
    } else {
        assert_eq!(count, 0);
    }
}

pub(crate) async fn assert_denied(response: Response, seen: &Arc<AtomicBool>) {
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    let envelope: Envelope = serde_json::from_slice(&body).unwrap();
    assert_eq!(envelope.error.error_type, "auth_error");
    assert_eq!(envelope.error.code, "403");
    assert_eq!(envelope.error.param, "None");
    assert!(!seen.load(Ordering::Acquire));
}
