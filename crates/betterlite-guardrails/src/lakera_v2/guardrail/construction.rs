use std::time::{Duration, SystemTime};

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_translation::LakeraOnFlagged;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};

use crate::guardrail_base::GuardrailBase;
use crate::guardrail_initializers::lakera_v2::LakeraV2Args;
use crate::guardrail_message_scope::scoped_indices::GuardrailSkipFlags;

use super::super::advisory;
use super::super::error::LakeraV2Error;
use super::{DEFAULT_API_BASE, DEFAULT_TIMEOUT, LakeraV2Flags, LakeraV2Guardrail};

pub async fn new(
    args: LakeraV2Args,
    base: GuardrailBase,
    client: reqwest::Client,
    secrets: &LiveSecrets,
    env: &dyn EnvironmentLookup,
) -> Result<LakeraV2Guardrail, LakeraV2Error> {
    let api_key = resolve_api_key(&args, env);
    let api_base = resolve_api_base(&args, secrets).await?;
    let timeout = resolve_timeout(args.timeout)?;
    let flags = LakeraV2Flags {
        payload: args.payload.unwrap_or(true),
        breakdown: args.breakdown.unwrap_or(true),
        dev_info: args.dev_info.unwrap_or(true),
    };
    let on_flagged = args.on_flagged.unwrap_or(LakeraOnFlagged::Block);
    advisory::validate_advisory_config(
        on_flagged,
        args.advisory_system_message.as_deref(),
        Some(flags.payload),
        Some(flags.breakdown),
    )?;
    let skip_flags = GuardrailSkipFlags {
        skip_system_message: args.skip_system_message,
        skip_tool_message: args.skip_tool_message_in_guardrail,
        scan_only_tool_results: None,
    };
    Ok(LakeraV2Guardrail {
        base: named_base(base, &args.name),
        client,
        api_key,
        api_base,
        project_id: args.project_id,
        metadata: args.metadata,
        flags,
        on_flagged,
        advisory_system_message: args.advisory_system_message,
        skip_flags,
        timeout,
        clock: SystemTime::now,
    })
}

// LiteLLM keeps the CustomGuardrail name, which the initializer already put on the base
fn named_base(mut base: GuardrailBase, name: &str) -> GuardrailBase {
    if base.settings.guardrail_name.is_none() && !name.is_empty() {
        base.settings.guardrail_name = Some(name.to_owned());
    }
    base
}

fn resolve_api_key(args: &LakeraV2Args, env: &dyn EnvironmentLookup) -> SecretString {
    args.api_key
        .clone()
        .unwrap_or_else(|| SecretString::from(env.lookup("LAKERA_API_KEY").unwrap_or_default()))
}

// lakera_ai_v2.py L287: get_secret_str drops an empty or boolean answer, so either one takes the default
async fn resolve_api_base(
    args: &LakeraV2Args,
    secrets: &LiveSecrets,
) -> Result<String, LakeraV2Error> {
    if let Some(api_base) = &args.api_base {
        return Ok(api_base.clone());
    }
    let read = secrets
        .secret_str("LAKERA_API_BASE")
        .await
        .map_err(|source| LakeraV2Error::Secret { source })?;
    Ok(read.map_or_else(
        || DEFAULT_API_BASE.to_owned(),
        |api_base| api_base.expose_secret().to_owned(),
    ))
}

pub(super) fn resolve_timeout(timeout: Option<f64>) -> Result<Duration, LakeraV2Error> {
    let Some(seconds) = timeout else {
        return Ok(DEFAULT_TIMEOUT);
    };
    Duration::try_from_secs_f64(seconds)
        .map_err(|source| LakeraV2Error::Timeout { seconds, source })
}
