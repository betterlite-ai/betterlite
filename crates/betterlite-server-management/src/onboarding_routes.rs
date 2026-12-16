pub mod assets;
pub mod error;
mod file;
pub mod input;
pub mod store;
mod tests;
mod tokens;

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::Sections;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::key_fields::values::ExposedSecret;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};
use serde::Serialize;
use serde_with::{As, FromIntoRef};

use self::assets::Assets;
use self::error::{OnboardingError, mint_failure};
use self::input::{Claim, Invite};
use self::store::Accounts;
use self::tokens::Tokens;
use crate::password_login::error::LoginError;
use crate::password_login::ports::SessionRequest;
use crate::password_policy::hashing::{OsSalts, PasswordHasher};
use crate::password_policy::strength::validate;
use crate::ui_sessions::ports::BreachScreening;
use crate::ui_sessions::revoke::{Revocation, revoke_ui_session_keys};
use crate::user_bulk_create::key::KeyOperation;
use crate::user_invitation::InvitationRecord;

// The server owns InvitationStore and generate_key_helper_fn, above this crate in the dependency graph.
pub trait Backend: Send + Sync + 'static {
    fn invitation(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<Option<InvitationRecord>, OnboardingError>> + Send;
    fn writer(&self) -> &impl Accounts;
    fn revocation(&self) -> Revocation<'_>;
    fn mint(
        &self,
        request: &SessionRequest,
    ) -> impl Future<Output = Result<SecretString, LoginError>> + Send;
}

pub struct Onboarding<Database, Screen> {
    pub database: Option<Arc<Database>>,
    pub master_key: Option<SecretString>,
    pub sections: Arc<Sections>,
    pub premium_user: bool,
    pub urls: CustomUrls,
    pub clock: fn() -> DateTime<Utc>,
    pub breach: Arc<Screen>,
    pub hashing: PasswordHasher<OsSalts>,
}

pub fn routes<Database, Screen>(state: Onboarding<Database, Screen>, assets: Assets) -> Router
where
    Database: Backend,
    Screen: BreachScreening + 'static,
{
    Router::new()
        .route(
            "/onboarding/get_token",
            get(Onboarding::<Database, Screen>::get_token),
        )
        .route(
            "/onboarding/claim_token",
            post(Onboarding::<Database, Screen>::claim_token),
        )
        .with_state(Arc::new(state))
        .merge(assets.router())
}

#[derive(Serialize)]
struct Login {
    #[serde(rename = "login_url")]
    url: String,
    #[serde(serialize_with = "As::<FromIntoRef<ExposedSecret>>::serialize")]
    token: SecretString,
    user_email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<LiteLLMUserTable>,
}

impl<Database: Backend, Screen: BreachScreening> Onboarding<Database, Screen> {
    fn tokens(&self) -> Result<Tokens<'_>, OnboardingError> {
        let master = self
            .master_key
            .as_ref()
            .filter(|key| !key.expose_secret().is_empty())
            .ok_or(OnboardingError::NoMaster)?;
        Ok(Tokens {
            master,
            sections: &self.sections,
            premium: self.premium_user,
        })
    }

    fn dashboard(&self, parts: &Parts) -> String {
        let root = get_request_root_path(
            &parts.extensions,
            &self.sections.request_root_paths.server_root_path,
        );
        let host = RequestHost::read(&parts.uri, &parts.headers);
        self.urls.custom_url(&host.base_url(&root), &root)
    }

    async fn lookup(&self, id: &str) -> Result<(&Database, InvitationRecord), OnboardingError> {
        let database = self
            .database
            .as_deref()
            .ok_or(OnboardingError::NoDatabase)?;
        let link = database
            .invitation(id)
            .await?
            .ok_or(OnboardingError::NotFound)?;
        if link.expires_at.date_naive() < (self.clock)().date_naive() {
            return Err(OnboardingError::Expired);
        }
        if link.is_accepted || link.accepted_at.is_some() {
            return Err(OnboardingError::Used);
        }
        Ok((database, link))
    }

    async fn get_token(
        State(state): State<Arc<Self>>,
        Query(query): Query<Invite>,
        parts: Parts,
    ) -> Result<Json<Login>, OnboardingError> {
        let id = query.invite_link.ok_or(OnboardingError::MissingQuery)?;
        let tokens = state.tokens()?;
        let (database, link) = state.lookup(&id).await?;
        let user = database.writer().user(&link.user_id).await?;
        let key = tokens.invite(link, (state.clock)())?;
        let token = tokens.wrap(&user, key)?;
        let url = format!(
            "{}/ui/onboarding?token={}&user_email={}",
            state.dashboard(&parts).trim_end_matches('/'),
            token.expose_secret(),
            user.user_email.as_deref().unwrap_or("None")
        );
        Ok(Json(Login {
            url,
            token,
            user_email: user.user_email,
            user: None,
        }))
    }

    async fn claim_token(
        State(state): State<Arc<Self>>,
        parts: Parts,
        claim: Claim,
    ) -> Result<Response, OnboardingError> {
        let (database, link) = state.lookup(&claim.invitation_link).await?;
        if claim.user_id != link.user_id {
            return Err(OnboardingError::WrongUser {
                given: claim.user_id,
                stored: link.user_id,
            });
        }
        let tokens = state.tokens()?;
        tokens.verify(&parts.headers, &link, (state.clock)())?;
        validate(&claim.password, &state.sections.password_policy)?;
        state
            .breach
            .validate_password_not_breached(&claim.password)
            .await?;
        let hash = state.hashing.hash(&claim.password).await?;
        let user = database.writer().accept(&link, &hash, state.clock).await?;
        revoke(database, &link.user_id).await?;
        let token = match state.issue(database, &link, &user, &tokens).await {
            Ok(token) => token,
            Err(error) => return Ok(mint_failure(&error)),
        };
        let url = format!(
            "{}/ui?login=success",
            state.dashboard(&parts).trim_end_matches('/')
        );
        Ok(Json(Login {
            url,
            token,
            user_email: user.user_email.clone(),
            user: Some(user),
        })
        .into_response())
    }

    async fn issue(
        &self,
        database: &Database,
        link: &InvitationRecord,
        user: &LiteLLMUserTable,
        tokens: &Tokens<'_>,
    ) -> Result<SecretString, OnboardingError> {
        let request = SessionRequest {
            request_type: KeyOperation::Key,
            llm_router: None,
            models: Vec::new(),
            aliases: BTreeMap::new(),
            config: BTreeMap::new(),
            user_id: user.user_id.clone(),
            user_role: user.user_role.clone(),
            duration: self.sections.ui_session_token.duration.clone(),
            key_max_budget: self.sections.password_login.budget,
            team_id: UI_TEAM_ID,
            spend: Decimal::ZERO,
            metadata: None,
            allowed_routes: None,
        };
        let issued = database
            .mint(&request)
            .await
            .map_err(|error| OnboardingError::Mint(Box::new(error)))
            .and_then(|key| tokens.wrap(user, key));
        match issued {
            Ok(token) => Ok(token),
            Err(error) => {
                if let Err(failure) = database.writer().release(link, (self.clock)()).await {
                    tracing::error!(
                        "Failed to roll back onboarding invitation after session key mint failed. {failure}"
                    );
                }
                Err(error)
            }
        }
    }
}

async fn revoke<Database>(database: &Database, id: &str) -> Result<(), OnboardingError>
where
    Database: Backend,
{
    let identity = BTreeMap::from([("user_id".to_owned(), JsonData::String(id.to_owned()))]);
    let caller = UserAPIKeyAuth::construct(AuthInput::Dict(identity))?;
    revoke_ui_session_keys(&database.revocation(), &caller, id, None, None).await;
    Ok(())
}
