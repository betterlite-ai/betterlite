use axum::Extension;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use betterlite_server_base::auth_context::AuthContext;

pub mod audit;
pub mod error;
mod handlers;
pub mod overlay;
pub mod request;
pub mod service;
pub mod state;
mod tests;

use self::service::RuntimeEdit;
use self::state::AllowedIpState;

pub const GENERAL_SETTINGS: &str = "general_settings";
pub const ALLOWED_IPS: &str = "allowed_ips";
pub const SUCCESS: &str = "success";
pub const TAG: &str = "Budget & Spend Tracking";
pub const GET_ALLOWED_IPS_PATH: &str = "/get/allowed_ips";
pub const ADD_ALLOWED_IP_PATH: &str = "/add/allowed_ip";
pub const DELETE_ALLOWED_IP_PATH: &str = "/delete/allowed_ip";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteMethod {
    Get,
    Post,
}

impl RouteMethod {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteSpec {
    pub path: &'static str,
    pub method: RouteMethod,
    pub tag: &'static str,
    pub documented: bool,
    pub authenticated: bool,
}

// LiteLLM's three decorators: every route declares user_api_key_auth, and only the GET is hidden from the schema
pub const ROUTES: [RouteSpec; 3] = [
    RouteSpec {
        path: GET_ALLOWED_IPS_PATH,
        method: RouteMethod::Get,
        tag: TAG,
        documented: false,
        authenticated: true,
    },
    RouteSpec {
        path: ADD_ALLOWED_IP_PATH,
        method: RouteMethod::Post,
        tag: TAG,
        documented: true,
        authenticated: true,
    },
    RouteSpec {
        path: DELETE_ALLOWED_IP_PATH,
        method: RouteMethod::Post,
        tag: TAG,
        documented: true,
        authenticated: true,
    },
];

pub fn routes(state: AllowedIpState) -> Router {
    let get_ips = |State(routed): State<AllowedIpState>, caller: Option<Extension<AuthContext>>| async move {
        handlers::get_response(&routed, caller)
    };
    let add = |State(routed): State<AllowedIpState>,
               caller: Option<Extension<AuthContext>>,
               headers: HeaderMap,
               body: Bytes| async move {
        Box::pin(handlers::edit_response(
            &routed,
            caller,
            &headers,
            body,
            RuntimeEdit::Add,
        ))
        .await
    };
    let delete = |State(routed): State<AllowedIpState>,
                  caller: Option<Extension<AuthContext>>,
                  headers: HeaderMap,
                  body: Bytes| async move {
        Box::pin(handlers::edit_response(
            &routed,
            caller,
            &headers,
            body,
            RuntimeEdit::Delete,
        ))
        .await
    };
    Router::new()
        .route(GET_ALLOWED_IPS_PATH, get(get_ips))
        .route(ADD_ALLOWED_IP_PATH, post(add))
        .route(DELETE_ALLOWED_IP_PATH, post(delete))
        .with_state(state)
}
