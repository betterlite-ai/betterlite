use betterlite_config::sections::guardrail_params::records::Guardrail;
use thiserror::Error;

use super::callback::GuardrailCallback;
use crate::presidio_runtime::error::PresidioRuntimeError;
use crate::semantic_guard::semantic_guard_route_loading::error::RouteLoadError;
use crate::third_party_hooks_a::error::ThirdPartyHookError;
use crate::tool_permission::error::ToolPermissionError;
use crate::typesafe_runtime::error::TypeSafeRuntimeError;
use crate::vigil_runtime::error::VigilRuntimeError;
use crate::xecguard_runtime::error::XecGuardRuntimeError;

pub trait ClassBuilder: Send + Sync {
    fn build(
        &self,
        guardrail: &Guardrail,
        callbacks: &[GuardrailCallback],
    ) -> Result<(), ClassBuildError>;
}

#[derive(Debug, Error)]
pub enum ClassBuildError {
    #[error("guardrail {kind} has no runtime")]
    NotBuilt { kind: &'static str },
    #[error("missing guardrail id")]
    MissingId,
    #[error("invalid tool permission rules")]
    Permission(#[from] ToolPermissionError),
    #[error("invalid Presidio configuration")]
    Presidio(#[from] PresidioRuntimeError),
    #[error("invalid semantic guard configuration")]
    Routes(#[from] RouteLoadError),
    #[error("SemanticGuardrail: no routes configured. Provide route_templates or custom_routes.")]
    NoRoutes,
    #[error("invalid semantic route index")]
    InvalidIndex,
    #[error(transparent)]
    Conduct(#[from] ThirdPartyHookError),
    #[error("invalid TypeSafe configuration")]
    TypeSafe(#[from] TypeSafeRuntimeError),
    #[error("invalid XecGuard configuration")]
    Xec(#[from] XecGuardRuntimeError),
    #[error("invalid Vigil configuration")]
    Vigil(#[from] VigilRuntimeError),
}

impl ClassBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::NotBuilt { .. } | Self::Conduct(_) | Self::MissingId => false,
            Self::Permission(_)
            | Self::Presidio(_)
            | Self::Routes(_)
            | Self::NoRoutes
            | Self::InvalidIndex
            | Self::TypeSafe(_)
            | Self::Xec(_)
            | Self::Vigil(_) => true,
        }
    }
}
