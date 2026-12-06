use axum::Router;
use axum::routing::{get, post};

pub mod audit;
pub mod error;
mod handlers;
pub mod overlay;
pub mod request;
pub mod service;
pub mod state;
mod tests;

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
    Router::new()
        .route(GET_ALLOWED_IPS_PATH, get(handlers::get_handler))
        .route(ADD_ALLOWED_IP_PATH, post(handlers::add_handler))
        .route(DELETE_ALLOWED_IP_PATH, post(handlers::delete_handler))
        .with_state(state)
}
