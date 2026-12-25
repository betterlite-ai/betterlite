use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_params::records::LakeraCategoryThresholds;
use betterlite_secret_managers::secret_lookup::SecretValue;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};

use self::error::LakeraBaseError;
use self::flagged::violation_of;
use self::rejection::{LakeraRejection, LakeraViolation};
use self::response::LakeraModerationResponse;

pub mod error;
mod flagged;
pub mod rejection;
pub mod response;

pub const DEFAULT_API_BASE: &str = "https://api.lakera.ai";
const LAKERA_API_BASE: &str = "LAKERA_API_BASE";
pub const DEFAULT_MODERATION_CHECK: ModerationCheck = ModerationCheck::InParallel;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModerationCheck {
    PreCall,
    InParallel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LakeraEventHook {
    PreCall,
    DuringCall,
}

pub const SUPPORTED_EVENT_HOOKS: [LakeraEventHook; 2] =
    [LakeraEventHook::PreCall, LakeraEventHook::DuringCall];

#[derive(Debug, Default)]
pub struct LegacyLakeraModerationParams {
    pub moderation_check: Option<ModerationCheck>,
    pub category_thresholds: Option<LakeraCategoryThresholds>,
    pub api_base: Option<String>,
    pub api_key: Option<SecretString>,
}

#[derive(Debug)]
pub struct LegacyLakeraModeration {
    pub moderation_check: ModerationCheck,
    pub category_thresholds: Option<LakeraCategoryThresholds>,
    pub api_base: String,
    pub api_key: SecretString,
    pub async_handler: reqwest::Client,
}

impl LegacyLakeraModeration {
    #[must_use]
    pub fn new<GetEnv, BuildClient>(
        params: LegacyLakeraModerationParams,
        get_env: GetEnv,
        build_client: BuildClient,
    ) -> Self
    where
        GetEnv: Fn(&str) -> String,
        BuildClient: FnOnce() -> reqwest::Client,
    {
        let api_key = params
            .api_key
            .unwrap_or_else(|| SecretString::from(get_env("LAKERA_API_KEY")));
        let api_base = params.api_base.unwrap_or_else(|| {
            let from_env = get_env("LAKERA_API_BASE");
            if from_env.is_empty() {
                DEFAULT_API_BASE.to_owned()
            } else {
                from_env
            }
        });
        Self {
            moderation_check: params.moderation_check.unwrap_or(DEFAULT_MODERATION_CHECK),
            category_thresholds: params.category_thresholds,
            api_base,
            api_key,
            async_handler: build_client(),
        }
    }

    // lakera_ai.py L70: api_base or get_secret("LAKERA_API_BASE") or the default, read once while the guardrail builds
    pub async fn with_secrets(
        mut params: LegacyLakeraModerationParams,
        secrets: &LiveSecrets,
        env: &dyn EnvironmentLookup,
        client: reqwest::Client,
    ) -> Result<Self, LakeraBaseError> {
        if params.api_base.is_none() {
            let answer = secrets
                .secret(LAKERA_API_BASE)
                .await
                .map_err(|source| LakeraBaseError::Secret { source })?;
            params.api_base = Some(match answer {
                Some(SecretValue::Text(text)) if !text.expose_secret().is_empty() => {
                    text.expose_secret().to_owned()
                }
                Some(SecretValue::Text(_)) | None => DEFAULT_API_BASE.to_owned(),
                Some(SecretValue::Bool(_)) => return Err(LakeraBaseError::NotText),
            });
        }
        Ok(Self::new(
            params,
            |name| env.lookup(name).unwrap_or_default(),
            || client,
        ))
    }

    // LiteLLM's _check_response_flagged: only results[0] decides, and a score blocks only when its own threshold is set
    #[must_use]
    pub fn check_response_flagged(
        &self,
        response: &LakeraModerationResponse,
    ) -> Option<LakeraRejection> {
        let result = response.results.as_ref()?.as_ref()?.first()?;
        let Some(thresholds) = self.category_thresholds else {
            return matches!(result.flagged, Some(Some(true)))
                .then(|| LakeraRejection::new(LakeraViolation::ContentSafetyPolicy, response));
        };
        // with thresholds configured, a response that carries no scores passes even when it is flagged
        let scores = result.category_scores.as_ref()?.as_ref()?;
        violation_of(scores, thresholds).map(|violation| LakeraRejection::new(violation, response))
    }
}

#[path = "lakera/tests.rs"]
pub(crate) mod tests;
