use std::sync::Arc;

use async_trait::async_trait;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::routes::CallType;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;

use super::error::DecisionsRouteError;

// LiteLLM's route_type for each pair of paths, as the router's call type table names it
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecisionRoute {
    SystemOne,
    Decisions,
}

impl DecisionRoute {
    #[must_use]
    pub const fn call_type(self) -> CallType {
        match self {
            Self::SystemOne => CallType::Asystemone,
            Self::Decisions => CallType::Adecisions,
        }
    }
}

pub struct PreparationInput<'call> {
    pub caller: &'call AuthContext,
    pub data: &'call RequestData,
    pub path: &'call str,
    pub headers: &'call HeaderMap,
}

pub struct PreCallInput<'call> {
    pub caller: &'call AuthContext,
    pub data: &'call RequestData,
    pub route: DecisionRoute,
}

pub struct DispatchInput<'call> {
    pub caller: &'call AuthContext,
    pub data: &'call RequestData,
    pub route: DecisionRoute,
}

pub struct ExceptionInput<'call> {
    pub caller: &'call AuthContext,
    pub data: &'call RequestData,
    pub error: DecisionsRouteError,
}

// The two pre-dispatch stages keep one port so the state holds the three handles B085's route state holds
#[async_trait]
pub trait DecisionPreparation: Send + Sync {
    async fn prepare(
        &self,
        input: PreparationInput<'_>,
    ) -> Result<RequestData, DecisionsRouteError>;

    async fn pre_call_hook(
        &self,
        input: PreCallInput<'_>,
    ) -> Result<RequestData, DecisionsRouteError>;
}

#[async_trait]
pub trait DecisionDispatch: Send + Sync {
    async fn dispatch(&self, input: DispatchInput<'_>) -> Result<Json, DecisionsRouteError>;
}

// B8395's failure hook followed by B003's ProxyException serialization, shared by every failure path
#[async_trait]
pub trait SharedExceptionHandler: Send + Sync {
    async fn answer(&self, input: ExceptionInput<'_>) -> Response;
}

#[derive(Clone)]
pub struct DecisionsRouteState {
    pub preparation: Arc<dyn DecisionPreparation>,
    pub dispatch: Arc<dyn DecisionDispatch>,
    pub exception_handler: Arc<dyn SharedExceptionHandler>,
}
