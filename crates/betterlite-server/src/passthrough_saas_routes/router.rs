use std::sync::Arc;

use axum::Router;
use axum::routing::get;

use super::assembly::assembly_ai_route;
use super::deps::SaasRouteDeps;
use super::fal::fal_ai_route;
use super::tinyfish::tinyfish_route;

// the four LiteLLM registrations: five Fal and AssemblyAI methods each, GET and POST for TinyFish
#[must_use]
pub fn router(deps: Arc<SaasRouteDeps>) -> Router {
    Router::new()
        .route(
            "/fal_ai/{*endpoint}",
            get(fal_ai_route)
                .post(fal_ai_route)
                .put(fal_ai_route)
                .delete(fal_ai_route)
                .patch(fal_ai_route),
        )
        .route(
            "/assemblyai/{*endpoint}",
            get(assembly_ai_route)
                .post(assembly_ai_route)
                .put(assembly_ai_route)
                .delete(assembly_ai_route)
                .patch(assembly_ai_route),
        )
        .route(
            "/eu.assemblyai/{*endpoint}",
            get(assembly_ai_route)
                .post(assembly_ai_route)
                .put(assembly_ai_route)
                .delete(assembly_ai_route)
                .patch(assembly_ai_route),
        )
        .route(
            "/tinyfish/{*endpoint}",
            get(tinyfish_route).post(tinyfish_route),
        )
        .with_state(deps)
}
