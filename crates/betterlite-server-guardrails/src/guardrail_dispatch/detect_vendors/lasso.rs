use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_config::sections::guardrail_params::records::GuardrailEventHooks;
use betterlite_config::sections::lasso_classification::Configured;
use betterlite_guardrails::guardrail_base::GuardrailBase;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_deployment::hook_target::PreCallOutcome;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::guardrail_registry::classes::ClassBuildError;
use betterlite_guardrails::guardrail_registry::classes::detect_vendor_error::DetectVendorError;
use betterlite_guardrails::lasso::{ConversationCache, DEFAULT_TIMEOUT, LassoGuardrail};
use betterlite_guardrails::lasso_masking::wire::ModelResponseShape;
use betterlite_guardrails::third_party_hooks_a::error::ThirdPartyHookError;
use betterlite_guardrails::third_party_hooks_a::lasso::{
    LassoRequestHook, PostCallResponse, hook as lasso_hook,
    post_call_success as lasso_post_call_success,
};
use betterlite_guardrails::third_party_init_a::lasso::LassoFolderArgs;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use ulid::Ulid;

use super::super::scan_vendors::convert;
use super::super::vendor_hook::{HookFuture, VendorHook};
use super::super::{live::LiveGuardrail, ports::ClassPorts};
use super::{
    MOD, POST, PRE, hook_identity, hook_moderation, hook_post_success, hook_pre_call,
    response_object, runs,
};

const DEFAULT_API_BASE: &str = "https://server.lasso.security/gateway/v3";

struct LassoHook {
    guard: LassoGuardrail,
    base: GuardrailBase,
    cache: MemoryCache,
}

impl VendorHook for LassoHook {
    hook_identity!("LassoGuardrail", PRE | MOD | POST);
    hook_pre_call!(this, _key, data, _call_type, {
        let should_run = runs(&this.base, data, GuardrailEventHooks::PreCall)?;
        let result = lasso_hook(
            &this.guard,
            data,
            &this.cache,
            LassoRequestHook::PreCall,
            should_run,
        )
        .await;
        result.map_err(lasso_failure)?;
        Ok(())
    });
    hook_moderation!(this, _key, data, _call_type, {
        let should_run = runs(&this.base, data, GuardrailEventHooks::DuringCall)?;
        lasso_hook(
            &this.guard,
            data,
            &this.cache,
            LassoRequestHook::Moderation,
            should_run,
        )
        .await
        .map_err(lasso_failure)?;
        Ok(())
    });
    hook_post_success!(this, _key, data, response, {
        let should_run = runs(&this.base, data, GuardrailEventHooks::PostCall)?;
        if !should_run {
            return Ok(Some(response.clone()));
        }
        if response_object(response) == Some("chat.completion") {
            let mut shape: ModelResponseShape = convert(response)?;
            let result = lasso_post_call_success(
                &this.guard,
                &*data,
                PostCallResponse::ChatCompletion(&mut shape),
                &this.cache,
                true,
            )
            .await;
            result.map_err(lasso_failure)?;
            *response = convert(&shape)?;
        } else {
            lasso_post_call_success(
                &this.guard,
                &*data,
                PostCallResponse::Unexpected,
                &this.cache,
                true,
            )
            .await
            .map_err(lasso_failure)?;
        }
        Ok(Some(response.clone()))
    });
}

pub(crate) fn build(
    ports: &ClassPorts,
    args: &LassoFolderArgs,
    base: &GuardrailBase,
) -> Result<LiveGuardrail, ClassBuildError> {
    let environment = ports.environment.as_ref();
    let api_key = resolve_api_key(environment, args.api_key.as_ref())?;
    let api_base = resolve_text(environment, "LASSO_API_BASE", args.api_base.as_deref())
        .unwrap_or_else(|| DEFAULT_API_BASE.to_owned());
    let user_id = resolve_text(environment, "LASSO_USER_ID", args.user_id.as_deref());
    let conversation_id = resolve_text(
        environment,
        "LASSO_CONVERSATION_ID",
        args.conversation_id.as_deref(),
    );
    let timeout = resolve_timeout(args.timeout)?;
    let guard = LassoGuardrail {
        settings: Configured {
            guardrail_name: args.name.clone(),
            api_key,
            api_base,
            user_id,
            conversation_id,
            mask: false,
        },
        client: ports.client.client.clone(),
        timeout,
        new_id: Ulid::generate,
    };
    Ok(LiveGuardrail::Vendor(Box::new(LassoHook {
        guard,
        base: base.clone(),
        cache: MemoryCache::default(),
    })))
}

fn env_text(environment: &dyn EnvironmentLookup, name: &str) -> Option<String> {
    environment.lookup(name).filter(|value| !value.is_empty())
}

fn resolve_api_key(
    environment: &dyn EnvironmentLookup,
    raw: Option<&SecretString>,
) -> Result<SecretString, DetectVendorError> {
    raw.filter(|key| !key.expose_secret().is_empty())
        .cloned()
        .or_else(|| env_text(environment, "LASSO_API_KEY").map(SecretString::from))
        .ok_or(DetectVendorError::LassoMissingKey)
}

fn resolve_text(
    environment: &dyn EnvironmentLookup,
    name: &str,
    raw: Option<&str>,
) -> Option<String> {
    raw.filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| env_text(environment, name))
}

fn resolve_timeout(timeout: Option<f64>) -> Result<Duration, DetectVendorError> {
    match timeout {
        Some(seconds) => Duration::try_from_secs_f64(seconds)
            .map_err(|source| DetectVendorError::Timeout("timeout", source)),
        None => Ok(DEFAULT_TIMEOUT),
    }
}

#[derive(Default)]
struct MemoryCache(Mutex<BTreeMap<String, String>>);

#[derive(Debug, Error)]
#[error("the Lasso conversation cache is locked")]
struct CacheError;

impl ConversationCache for MemoryCache {
    type Error = CacheError;

    fn get_cache(&self, key: &str) -> Result<Option<String>, Self::Error> {
        let cache = self.0.lock().map_err(|_poisoned| CacheError)?;
        Ok(cache.get(key).cloned())
    }

    fn set_cache(&self, key: &str, value: &str, _ttl: Duration) -> Result<(), Self::Error> {
        let mut cache = self.0.lock().map_err(|_poisoned| CacheError)?;
        cache.insert(key.to_owned(), value.to_owned());
        Ok(())
    }
}

fn rejection_failure(status: u16, detail: GuardrailValue) -> GuardrailFailure {
    match detail {
        GuardrailValue::Object(fields) => {
            let detail = fields.into_iter().collect::<IndexMap<_, _>>();
            GuardrailFailure::HttpObject { status, detail }
        }
        GuardrailValue::Text(text) => GuardrailFailure::Http {
            status,
            detail: text,
        },
        other @ (GuardrailValue::Null
        | GuardrailValue::Boolean(_)
        | GuardrailValue::SignedInteger(_)
        | GuardrailValue::UnsignedInteger(_)
        | GuardrailValue::Decimal(_)
        | GuardrailValue::Array(_)) => {
            let detail = serde_json::to_string(&other).unwrap_or_default();
            GuardrailFailure::Http { status, detail }
        }
    }
}

fn lasso_failure(error: ThirdPartyHookError) -> GuardrailFailure {
    match error {
        ThirdPartyHookError::Rejection { status, detail, .. } => {
            rejection_failure(status.as_u16(), detail)
        }
        error @ (ThirdPartyHookError::Failure { .. }
        | ThirdPartyHookError::ConductMissingPackage(_)
        | ThirdPartyHookError::Aim(_)
        | ThirdPartyHookError::Akto(_)
        | ThirdPartyHookError::Lakera(_)
        | ThirdPartyHookError::Lasso(_)) => GuardrailFailure::Http {
            status: error.status_code().as_u16(),
            detail: error.to_string(),
        },
    }
}
