mod tests;

use super::error::CallbackError;
use crate::cli_login_flow::{Flow, Login};
use crate::cli_login_pages::render_verification_page;
use crate::cli_team_grants::lookup::fetch_cli_sso_team_details;
use crate::cli_team_grants::records::CliSsoTeamDetail;
use crate::sso_browser_session::custom::HookError;
use crate::sso_browser_session::policy::{ProviderResult, extract, verify_group};
use crate::sso_browser_session::{BrowserSession, Callback, SessionError};
use crate::sso_identity_bridge::enrollment::{InteractiveEnroller, enroll_microsoft_subject};
// ast-grep-ignore: no-long-names - B1617 exposes this diagnostic under its LiteLLM name.
use crate::sso_identity_bridge::warnings::warn_if_id_jag_assertion_uncaptured as warn_uncaptured;
use crate::sso_pkce::VerifierEntropy as _;
use crate::sso_user_sync::identity::SsoUserIdentity;
use crate::sso_user_sync::values::SsoUserDefinedValues;
use crate::user_management::{CreateEffects, CreateRun};
use axum::response::{Html, IntoResponse as _, Response};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use betterlite_auth::cli_attribution::build::{BuildError, build_attribution_metadata};
use betterlite_auth::cli_attribution::claim_map::decode_cli_claim_map;
use betterlite_auth::cli_attribution::persist::persist_attribution_metadata;
use betterlite_auth::sso_types::identity::ParsedOpenIdResult;
use betterlite_config::sso_user_sync::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_models::key_digest::hashing::hash_token;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use std::collections::BTreeMap;

pub struct Completion {
    pub login: Login,
    pub claim_map: String,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CompletionError {
    #[error(transparent)]
    Hook(#[from] HookError),
    #[error("Invalid CLI user budget")]
    Budget(#[from] rust_decimal::Error),
    #[error("The identity provider returned no result")]
    Identity,
    #[error("Failed to retrieve user information from SSO")]
    User,
    #[error("Could not resolve team model grants for this login")]
    Grants,
    #[error("Could not build CLI attribution")]
    Attribution(#[from] BuildError),
    #[error("Could not encode the CLI session")]
    Encode(#[from] serde_json::Error),
    #[error("Could not generate the browser verification token")]
    Entropy(#[from] getrandom::Error),
}

#[derive(Serialize)]
struct Snapshot {
    user_id: String,
    user_role: Option<String>,
    models: Vec<JsonData>,
    user_email: Option<String>,
    teams: Vec<String>,
    team_details: Vec<CliSsoTeamDetail>,
    attribution_metadata: BTreeMap<String, JsonData>,
}

impl Completion {
    pub(super) async fn complete<E, F>(
        &self,
        state: &str,
        browser: &BrowserSession<'_, E>,
        run: &CreateRun<'_, F>,
        input: &Callback<'_>,
    ) -> Result<Response, CallbackError>
    where
        E: InteractiveEnroller + Sync,
        F: CreateEffects,
    {
        let (id, code) = state
            .split_once(':')
            .map_or((state, None), |(key, suffix)| (key, Some(suffix)));
        let flow = self.login.stores.load(id).await?;
        let snapshot = self.snapshot(browser, run, input).await?;
        let token = self.save(id, flow, snapshot).await?;
        let url = self.login.urls.custom_route_url(
            input.base_url,
            input.root_path,
            &format!("sso/cli/complete/{id}"),
        );
        Ok(Html(render_verification_page(&url, token.expose_secret(), code)).into_response())
    }

    async fn snapshot<E, F>(
        &self,
        browser: &BrowserSession<'_, E>,
        run: &CreateRun<'_, F>,
        input: &Callback<'_>,
    ) -> Result<Snapshot, CallbackError>
    where
        E: InteractiveEnroller + Sync,
        F: CreateEffects,
    {
        let rows = browser
            .assertions
            .rows
            .as_ref()
            .ok_or(CallbackError::Database)?;
        let identity = input.result.attributes().ok_or(CompletionError::Identity)?;
        let parsed = extract(input.result, browser.policy, input.generic_client_id)
            .map_err(SessionError::Denied)?;
        let user = reconcile(browser, run, input, &parsed).await?;
        browser
            .assertions
            .retain(&user.user_id, input.assertion)
            .await;
        warn_uncaptured(browser.bridge, input.assertion, browser.assertions).await;
        let team_details = fetch_cli_sso_team_details(&rows.store, &user.teams)
            .await
            .ok_or(CompletionError::Grants)?;
        enroll_microsoft_subject(input.subject, Some(&user.user_id), browser.enroller)
            .await
            .map_err(SessionError::Enrollment)?;
        let attribution_metadata =
            build_attribution_metadata(identity, &decode_cli_claim_map(&self.claim_map))
                .map_err(CompletionError::Attribution)?;
        persist_attribution_metadata(&rows.store, &user.user_id, &attribution_metadata).await;
        Ok(Snapshot {
            user_id: user.user_id,
            user_role: user.user_role,
            models: user.models,
            user_email: parsed.user_email,
            teams: team_details
                .iter()
                .filter_map(|detail| detail.team_id.clone())
                .collect(),
            team_details,
            attribution_metadata,
        })
    }

    async fn save(
        &self,
        id: &str,
        mut flow: Flow,
        snapshot: Snapshot,
    ) -> Result<SecretString, CallbackError> {
        let mut bytes = [0_u8; 32];
        self.login
            .entropy
            .fill(&mut bytes)
            .map_err(CompletionError::Entropy)?;
        let token = SecretString::from(URL_SAFE_NO_PAD.encode(bytes));
        flow.browser_complete_token_hash = Some(hash_token(token.expose_secret()));
        flow.sso_complete = true;
        flow.user_code_verified = false;
        flow.session_data = Some(
            serde_json::to_value(snapshot)
                .and_then(serde_json::from_value)
                .map_err(CompletionError::Encode)?,
        );
        self.login.stores.save(id, &flow).await?;
        Ok(token)
    }
}

async fn reconcile<E, F>(
    browser: &BrowserSession<'_, E>,
    run: &CreateRun<'_, F>,
    input: &Callback<'_>,
    parsed: &ParsedOpenIdResult,
) -> Result<LiteLLMUserTable, CallbackError>
where
    E: Sync,
    F: CreateEffects,
{
    let values = match browser.hook {
        Some(hook) => hook
            .call(input.result)
            .await
            .map_err(CompletionError::Hook)?,
        None => defaults(browser.sync.settings, parsed)?,
    };
    verify_group(input.result, &browser.policy.access).map_err(SessionError::Denied)?;
    let identity = match input.result {
        ProviderResult::Plain(profile) => SsoUserIdentity::Plain(profile),
        ProviderResult::Custom(profile) => SsoUserIdentity::Custom(profile),
        ProviderResult::Absent | ProviderResult::Mapping(_) => {
            return Err(CallbackError::Cli(CompletionError::Identity));
        }
    };
    let info = Box::pin(browser.sync.get_user_info(
        run,
        identity,
        parsed.user_id.as_deref(),
        values,
    ))
    .await;
    info.user
        .filter(|row| !row.user_id.is_empty())
        .ok_or(CallbackError::Cli(CompletionError::User))
}

fn defaults(
    settings: &Settings,
    parsed: &ParsedOpenIdResult,
) -> Result<Option<SsoUserDefinedValues>, CompletionError> {
    let Some(user_id) = &parsed.user_id else {
        return Ok(None);
    };
    let max_budget = settings
        .max_internal_user_budget
        .as_ref()
        .map(|value| {
            let text = value.to_string();
            text.parse::<Decimal>()
                .or_else(|_error| Decimal::from_scientific(&text))
        })
        .transpose()?;
    Ok(Some(SsoUserDefinedValues {
        user_id: user_id.clone(),
        user_role: parsed.user_role.clone(),
        models: Vec::new(),
        max_budget,
        user_email: parsed.user_email.clone(),
        budget_duration: settings.internal_user_budget_duration.clone(),
    }))
}
