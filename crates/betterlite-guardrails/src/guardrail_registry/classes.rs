use std::io;
use std::path::PathBuf;

use betterlite_config::sections::guardrail_params::records::Guardrail;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use futures_util::future::BoxFuture;
use thiserror::Error;

use self::apply_vendor_error::ApplyVendorError;
use self::builtin_error::BuiltinBuildError;
use self::code_kind_error::CodeKindError;
use self::detect_vendor_error::DetectVendorError;
use self::inspect_vendor_error::InspectVendorError;
use self::model_armor_error::ModelArmorBuildError;
use self::pillar_error::PillarBuildError;
use self::prompt_vendor_error::PromptVendorError;
use self::router_kind_error::RouterKindError;
use self::scan_vendor_error::ScanVendorError;
use super::callback::GuardrailCallback;
use crate::decision_model_guard::init::StartError;
use crate::presidio_actions::error::PresidioActionsError;
use crate::presidio_runtime::error::PresidioRuntimeError;
use crate::prompt_security_conversation::SetupError;
use crate::semantic_guard::semantic_guard_route_loading::error::RouteLoadError;
use crate::semantic_guard_hook::init::SemanticGuardInitError;
use crate::third_party_hooks_a::error::ThirdPartyHookError;
use crate::tool_permission::error::ToolPermissionError;
use crate::typesafe_runtime::error::TypeSafeRuntimeError;
use crate::vigil_runtime::error::VigilRuntimeError;
use crate::xecguard_runtime::error::XecGuardRuntimeError;

pub mod apply_vendor_error;
pub mod builtin_error;
pub mod code_kind_error;
pub mod detect_vendor_error;
pub mod inspect_vendor_error;
pub mod model_armor_error;
pub mod pillar_error;
pub mod prompt_vendor_error;
pub mod router_kind_error;
pub mod scan_vendor_error;

pub trait ClassBuilder: Send + Sync {
    fn build<'build>(
        &'build self,
        guardrail: &'build Guardrail,
        callbacks: &'build [GuardrailCallback],
    ) -> BoxFuture<'build, Result<(), ClassBuildError>>;

    fn remove(&self, guardrail_id: &str);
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
    #[error(transparent)]
    PromptSecurity(#[from] SetupError),
    #[error("invalid semantic guard configuration")]
    Routes(#[from] RouteLoadError),
    #[error("SemanticGuardrail: no routes configured. Provide route_templates or custom_routes.")]
    NoRoutes,
    #[error("invalid semantic route index")]
    InvalidIndex(#[from] SemanticIndexError),
    #[error(transparent)]
    Semantic(#[from] SemanticGuardInitError),
    #[error(transparent)]
    Conduct(#[from] ThirdPartyHookError),
    #[error("invalid TypeSafe configuration")]
    TypeSafe(#[from] TypeSafeRuntimeError),
    #[error("invalid XecGuard configuration")]
    Xec(#[from] XecGuardRuntimeError),
    #[error("invalid Vigil configuration")]
    Vigil(#[from] VigilRuntimeError),
    #[error(transparent)]
    ModelArmor(#[from] ModelArmorBuildError),
    #[error(transparent)]
    Builtin(#[from] BuiltinBuildError),
    #[error(transparent)]
    ApplyVendor(#[from] ApplyVendorError),
    #[error(transparent)]
    Pillar(#[from] PillarBuildError),
    #[error(transparent)]
    RouterKind(#[from] RouterKindError),
    #[error(transparent)]
    DecisionModel(#[from] StartError),
    #[error(transparent)]
    ScanVendor(#[from] ScanVendorError),
    #[error(transparent)]
    InspectVendor(#[from] InspectVendorError),
    #[error(transparent)]
    DetectVendor(#[from] DetectVendorError),
    #[error(transparent)]
    PromptVendor(#[from] PromptVendorError),
    #[error(transparent)]
    CodeKind(#[from] CodeKindError),
    #[error("a guardrail secret could not be read")]
    Secret(#[from] SecretLookupError),
}

impl ClassBuildError {
    #[must_use]
    pub const fn skips_startup(&self) -> bool {
        match self {
            Self::NotBuilt { .. }
            | Self::PromptSecurity(SetupError::Files(_))
            | Self::Conduct(_)
            | Self::MissingId
            | Self::Xec(XecGuardRuntimeError::MissingApiKey)
            | Self::Presidio(
                PresidioRuntimeError::FileNotFound { .. }
                | PresidioRuntimeError::Read { .. }
                | PresidioRuntimeError::Decode { .. }
                | PresidioRuntimeError::Actions(
                    PresidioActionsError::MissingAnalyzerApiBase
                    | PresidioActionsError::MissingAnonymizerApiBase,
                ),
            ) => false,
            Self::Permission(_)
            | Self::Presidio(_)
            | Self::PromptSecurity(SetupError::Timeout(_) | SetupError::ToolResults(_))
            | Self::Routes(_)
            | Self::NoRoutes
            | Self::InvalidIndex(_)
            | Self::Semantic(_)
            | Self::TypeSafe(_)
            | Self::Xec(_)
            | Self::Vigil(_)
            | Self::DecisionModel(_)
            | Self::Builtin(_)
            | Self::Secret(_) => true,
            Self::ModelArmor(error) => error.skips_startup(),
            Self::ApplyVendor(error) => error.skips_startup(),
            Self::Pillar(error) => error.skips_startup(),
            Self::RouterKind(error) => error.skips_startup(),
            Self::ScanVendor(error) => error.skips_startup(),
            Self::InspectVendor(error) => error.skips_startup(),
            Self::DetectVendor(error) => error.skips_startup(),
            Self::PromptVendor(error) => error.skips_startup(),
            Self::CodeKind(error) => error.skips_startup(),
        }
    }
}

// The registry cannot depend on the router, so its port carries each index failure and its underlying cause.
#[derive(Debug, Error)]
pub enum SemanticIndexError {
    #[error("semantic guard threshold must be finite")]
    Threshold,
    #[error("cannot encode semantic guard routes")]
    Encode(#[from] serde_json::Error),
    #[error("semantic index exceeds {limit} bytes")]
    TooLarge { limit: usize },
    #[error("cannot read semantic index")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("unsupported semantic index extension")]
    UnsupportedExtension { path: PathBuf },
    #[error("cannot decode semantic index JSON")]
    Json(#[source] serde_json::Error),
    #[error("cannot decode semantic index YAML")]
    Yaml(#[source] Box<serde_saphyr::Error>),
    #[error("missing semantic index configuration")]
    MissingConfig,
    #[error("semantic route threshold must be finite")]
    NonFiniteThreshold { name: String },
}
