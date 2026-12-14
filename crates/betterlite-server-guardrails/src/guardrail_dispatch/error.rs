use betterlite_guardrails::presidio_runtime::error::PresidioRuntimeError;
use betterlite_guardrails::semantic_guard_hook::error::SemanticGuardSetupError;
use betterlite_guardrails::third_party_hooks_a::error::ThirdPartyHookError;
use betterlite_guardrails::third_party_init_b::error::ThirdPartyInitBError;
use betterlite_guardrails::tool_permission::error::ToolPermissionError;
use betterlite_guardrails::typesafe_runtime::error::TypeSafeRuntimeError;
use betterlite_guardrails::vigil_runtime::error::VigilRuntimeError;
use betterlite_guardrails::xecguard_runtime::error::XecGuardRuntimeError;
use tokio::sync::TryLockError;
use tokio::task::JoinError;

use super::semantic::SemanticError;

#[derive(Debug, thiserror::Error)]
pub enum DispatchError {
    #[error("guardrail {name} failed to start: {source}")]
    Startup {
        name: String,
        #[source]
        source: Box<Self>,
    },
    #[error("guardrail {kind} has no runtime")]
    NotBuilt { kind: &'static str },
    #[error(transparent)]
    Busy(#[from] TryLockError),
    #[error("class initialization interrupted")]
    Join(#[from] JoinError),
    #[error("invalid tool permission rules")]
    Permission(#[from] ToolPermissionError),
    #[error("invalid Presidio configuration")]
    Presidio(#[from] PresidioRuntimeError),
    #[error("invalid semantic guard configuration")]
    Semantic(#[from] SemanticGuardSetupError<SemanticError>),
    #[error(transparent)]
    Router(#[from] SemanticError),
    #[error(transparent)]
    Conduct(#[from] ThirdPartyHookError),
    #[error("invalid TypeSafe parameters")]
    TypeSafeParams(#[from] ThirdPartyInitBError),
    #[error("invalid TypeSafe configuration")]
    TypeSafe(#[from] TypeSafeRuntimeError),
    #[error("invalid XecGuard configuration")]
    Xec(#[from] XecGuardRuntimeError),
    #[error("invalid Vigil configuration")]
    Vigil(#[from] VigilRuntimeError),
}
