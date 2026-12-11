use self::{
    decode::{BODY_LIMIT, InputKind, decode_user_banner_input},
    error::BannerError,
    model::{Banner, Published},
    store::BannerStore,
};
use crate::config_override_support::audit::ConfigOverrideAudit;
use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Extension, State},
    response::{IntoResponse as _, Response},
    routing::{get, patch},
};
use betterlite_server_base::{
    auth_context::AuthContext,
    caller_identity::{PROXY_ADMIN_ROLE, audit_identity, caller_identity},
    error_body::unauthenticated,
};
use std::sync::Arc;
use uuid::Uuid;

mod audit;
pub mod decode;
pub mod error;
pub mod model;
pub mod store;
mod tests;

#[derive(Clone)]
pub struct BannerState {
    pub store: Option<Arc<dyn BannerStore>>,
    pub audit: Arc<dyn ConfigOverrideAudit>,
    pub revision: Arc<dyn Fn() -> Uuid + Send + Sync>,
}

pub fn router(state: BannerState) -> Router {
    Router::new()
        .route("/get/user_banner", get(read))
        .route("/update/user_banner", patch(update))
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

async fn read(
    State(state): State<BannerState>,
    caller: Option<Extension<AuthContext>>,
) -> Result<Response, BannerError> {
    if caller.is_none() {
        return Ok(unauthenticated());
    }
    let banner = match state.store.as_deref() {
        Some(store) => stored_banner(store).await?,
        None => Banner::default(),
    };
    Ok(Json(banner).into_response())
}

async fn stored_banner(store: &dyn BannerStore) -> Result<Banner, BannerError> {
    let raw = store.read().await?;
    Ok(decode_user_banner_input(
        raw.as_deref().unwrap_or("null").as_bytes(),
        InputKind::Stored,
    )?)
}

async fn update(
    State(state): State<BannerState>,
    caller: Option<Extension<AuthContext>>,
    bytes: Bytes,
) -> Result<Response, BannerError> {
    let Some(Extension(context)) = caller else {
        return Ok(unauthenticated());
    };
    let mut banner = decode_user_banner_input(&bytes, InputKind::Update)?;
    if caller_identity(&context.principal)?.user_role.as_deref() != Some(PROXY_ADMIN_ROLE) {
        return Err(BannerError::Forbidden);
    }
    let store = state.store.as_deref().ok_or(BannerError::NoDatabase)?;
    let identity = audit_identity(&context.principal)?;
    let before = stored_banner(store).await?;
    banner.revision = (state.revision)().simple().to_string();
    let payload = serde_json::to_string(&banner)?;
    store.save(&payload).await?;
    audit::submit(state.audit.as_ref(), &identity, &before, &banner)?;
    Ok(Json(Published {
        message: "User banner updated successfully",
        banner,
    })
    .into_response())
}
