use axum::extract::Request;
use axum::response::Response;
use betterlite_auth::saml_assertion::attributes::identity_from_assertion;
use betterlite_auth::saml_assertion::binding::{
    BindingInput, SamlReplayCache, enforce_response_binding,
};
use betterlite_auth::saml_assertion::decode::decode_saml_response;
use betterlite_auth::saml_provider::provider::ProviderUrls;
use betterlite_auth::saml_provider::verify::VerifyRequest;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_auth::sso_types::identity::OpenIdIdentity;
use betterlite_config::saml_assertion::SamlAssertionPolicy;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;

use super::AcsState;
use super::error::AcsError;
use super::form::read_acs_post_data;
use crate::oauth_callback::{Dashboard, Services, cookie};
use crate::saml_entrypoints::routes::{AUTHN_COOKIE, provider_urls};
use crate::saml_entrypoints::state::SamlEntrypointsState;
use crate::scim_records::email::Email;
use crate::sso_browser_session::Callback;
use crate::sso_browser_session::policy::ProviderResult;
use crate::sso_return_targets::cookie::is_secure_request;
use crate::sso_return_targets::login_code::{LoginCodeCache, LoginCodeCaches};
use crate::sso_return_targets::origin::validate_return_to;

// what the callback takes from the request before the body is read, since a request body is not Sync
pub(super) struct Browser {
    urls: ProviderUrls,
    request_id: Option<String>,
    base_url: String,
    root_path: String,
    secure: bool,
}

impl Browser {
    pub(super) fn read(request: &Request, entry: &SamlEntrypointsState) -> Self {
        let root_path = get_request_root_path(request.extensions(), "");
        let (urls, _base) = provider_urls(&entry.custom_urls, request);
        Self {
            urls,
            request_id: cookie(request, AUTHN_COOKIE),
            base_url: RequestHost::read(request.uri(), request.headers()).base_url(&root_path),
            root_path,
            secure: is_secure_request(request, &entry.trusted_network),
        }
    }
}

// LiteLLM's free-tier user count check sits between handle_acs and the redirect; betterlite has no user cap
pub(super) async fn accept<Rows, Redis, User, Sessions>(
    state: &AcsState<Rows, Redis, User, Sessions>,
    browser: &Browser,
    request: Request,
) -> Result<Response, AcsError>
where
    Rows: SsoSettingsRows,
    Redis: LoginCodeCache,
    User: LoginCodeCache + SamlReplayCache,
    Sessions: Dashboard,
{
    let services = state.services.as_ref().ok_or(AcsError::Database)?;
    if services.config.general_settings.master_key.is_none() {
        return Err(AcsError::MasterKey);
    }
    let post_data = read_acs_post_data(request).await?;
    let saml_response = post_data
        .get("SAMLResponse")
        .ok_or(AcsError::MissingResponse)?;
    let identity = handle_acs(
        &state.entry,
        &state.policy,
        &services.providers.user,
        browser,
        saml_response,
    )
    .await?;
    let control_plane_url = services
        .providers
        .login
        .settings
        .login_return
        .control_plane_url
        .as_deref();
    // only an absolute control-plane RelayState is honored; a relative one never takes the same-origin return path
    let return_to = match post_data.get("RelayState") {
        Some(target) if validate_return_to(target, control_plane_url)? => Some(target.as_str()),
        Some(_) | None => None,
    };
    issue(services, browser, &identity, return_to).await
}

// SAMLAuthHandler.handle_acs: the toolkit's settings and signature checks, the browser binding, then the identity
async fn handle_acs<User>(
    entry: &SamlEntrypointsState,
    policy: &SamlAssertionPolicy,
    cache: &User,
    browser: &Browser,
    saml_response: &str,
) -> Result<OpenIdIdentity, AcsError>
where
    User: SamlReplayCache,
{
    let provider = &entry.provider;
    let settings = provider.prepared_settings(&browser.urls, false).await?;
    let xml = decode_saml_response(saml_response)?;
    let verify = VerifyRequest {
        response_xml: &xml,
        expected_request_id: browser.request_id.as_deref(),
    };
    let verified = provider.verify_response(&verify, &settings).await?;
    let binding = BindingInput {
        browser_request_id: browser.request_id.as_deref(),
        allow_unsolicited: policy.allow_unsolicited,
        now: (provider.clock)(),
    };
    let assertion = enforce_response_binding(&verified, cache, &binding).await?;
    let mut identity =
        identity_from_assertion(assertion, &policy.attributes, policy.email_required)?;
    // CustomOpenID's EmailStr refuses what pydantic refuses and keeps the normalized address
    identity.email = identity
        .email
        .map(|email| Email::try_from(email).map(|valid| valid.0))
        .transpose()?;
    Ok(identity)
}

// SSOAuthenticationHandler.get_redirect_response_from_openid for the SAML CustomOpenID
async fn issue<Rows, Redis, User, Sessions>(
    services: &Services<Rows, Redis, User, Sessions>,
    browser: &Browser,
    identity: &OpenIdIdentity,
    return_to: Option<&str>,
) -> Result<Response, AcsError>
where
    Rows: SsoSettingsRows,
    Redis: LoginCodeCache,
    User: LoginCodeCache,
    Sessions: Dashboard,
{
    let settings = &services.providers.login.settings;
    let (session, run) = services
        .dashboard
        .prepare(&services.config, &settings.providers);
    let input = Callback {
        result: ProviderResult::Custom(identity),
        generic_client_id: None,
        access_claims: None,
        received: None,
        subject: None,
        assertion: None,
        base_url: &browser.base_url,
        root_path: &browser.root_path,
        secure: browser.secure,
        return_to,
        control_plane_url: settings.login_return.control_plane_url.as_deref(),
        now: run.settings.clocks.reset_now,
    };
    let caches = LoginCodeCaches {
        redis: services.providers.redis.as_ref(),
        user: &services.providers.user,
    };
    Box::pin(session.issue(&run, &input, caches))
        .await
        .map_err(AcsError::Session)
}
