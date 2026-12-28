use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::pillar_runtime::Settings;

use super::error::PillarRuntimeError;
use crate::pillar::bool_config::{BoolSetting, resolve_bool_config};
use crate::pillar::settings::{FallbackAction, OnFlaggedAction, PillarSettings};
use crate::third_party_init_b::pillar::PillarArgs;

fn flagged_action(value: Option<&str>) -> OnFlaggedAction {
    let text = value.unwrap_or_default();
    let action = OnFlaggedAction::parse(text).unwrap_or_else(|| {
        if !text.is_empty() {
            tracing::warn!("Invalid action '{text}', using default");
        }
        OnFlaggedAction::Monitor
    });
    let label = match action {
        OnFlaggedAction::Block => "block",
        OnFlaggedAction::Mask => "mask",
        OnFlaggedAction::Monitor => "monitor",
    };
    tracing::debug!("Pillar Guardrail: Initialized with on_flagged_action: {label}");
    action
}

fn fallback_action(value: Option<&str>) -> FallbackAction {
    if let Some(text) = value.filter(|text| !text.is_empty()) {
        if let Some(action) = FallbackAction::parse(text) {
            tracing::debug!("Pillar Guardrail: Initialized with fallback_on_error: {text}");
            return action;
        }
        tracing::warn!("Invalid fallback action '{text}', using default 'allow'");
    }
    tracing::debug!("Pillar Guardrail: Initialized with fallback_on_error: allow");
    FallbackAction::Allow
}

fn timeout_seconds(value: Option<&str>) -> f64 {
    if let Some(text) = value {
        if let Ok(Some(seconds)) = betterlite_env::number("PILLAR_TIMEOUT", text) {
            return seconds;
        }
        tracing::warn!(
            "Pillar Guardrail: Invalid PILLAR_TIMEOUT value '{text}', falling back to default 5.0s"
        );
    }
    5.0_f64
}

struct Flags<'env>(&'env Settings);

impl EnvironmentLookup for Flags<'_> {
    fn lookup(&self, name: &str) -> Option<String> {
        match name {
            "PILLAR_ASYNC" => self.0.async_mode.clone(),
            "PILLAR_PERSIST" => self.0.persist_session.clone(),
            "PILLAR_INCLUDE_SCANNERS" => self.0.include_scanners.clone(),
            "PILLAR_INCLUDE_EVIDENCE" => self.0.include_evidence.clone(),
            _ => None,
        }
    }
}

struct Switches {
    async_mode: Option<bool>,
    persist_session: Option<bool>,
    include_scanners: bool,
    include_evidence: bool,
}

fn flags(args: &PillarArgs, env: &Settings) -> Switches {
    let read = |provided: Option<bool>, variable, default, name| {
        resolve_bool_config(
            provided.map(BoolSetting::Boolean).as_ref(),
            Some(variable),
            default,
            &Flags(env),
            name,
        )
    };
    Switches {
        async_mode: read(args.async_mode, "PILLAR_ASYNC", None, "async_mode"),
        persist_session: read(
            args.persist_session,
            "PILLAR_PERSIST",
            None,
            "persist_session",
        ),
        include_scanners: read(
            args.include_scanners,
            "PILLAR_INCLUDE_SCANNERS",
            Some(true),
            "include_scanners",
        )
        .unwrap_or(true),
        include_evidence: read(
            args.include_evidence,
            "PILLAR_INCLUDE_EVIDENCE",
            Some(true),
            "include_evidence",
        )
        .unwrap_or(true),
    }
}

pub(super) fn resolve(
    args: &PillarArgs,
    env: &Settings,
) -> Result<PillarSettings, PillarRuntimeError> {
    let api_key = args
        .api_key
        .as_ref()
        .or(env.api_key.as_ref())
        .ok_or(PillarRuntimeError::MissingApiKey)?;
    let api_base = args
        .api_base
        .as_deref()
        .or(env.api_base.as_deref())
        .unwrap_or("https://api.pillar.security");
    let on_flagged_action = flagged_action(
        args.on_flagged_action
            .as_deref()
            .or(env.on_flagged_action.as_deref()),
    );

    let switches = flags(args, env);
    let fallback_on_error = fallback_action(
        args.fallback_on_error
            .as_deref()
            .or(env.fallback_on_error.as_deref()),
    );

    let seconds = args
        .timeout
        .unwrap_or_else(|| timeout_seconds(env.timeout.as_deref()));
    Ok(PillarSettings {
        api_key: Some(api_key.clone()),
        api_base: api_base.to_owned(),
        on_flagged_action,
        async_mode: switches.async_mode,
        persist_session: switches.persist_session,
        include_scanners: switches.include_scanners,
        include_evidence: switches.include_evidence,
        fallback_on_error,
        timeout: Duration::try_from_secs_f64(seconds)?,
    })
}
