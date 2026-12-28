use super::intake::{Headers, Received};
use super::ports::CustomRequest;
use super::{Denied, PopulatedRequest, deny, receive_request, request_route};
use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::{auth_backend_dispatch, jwt_keys, jwt_verification, prefetch_stage};
use crate::auth::{failures::stage_failure_response, stage_request::oauth_fields};
use crate::state::ServerState;
use axum::http::request::Parts;
use axum::{body::Body, http::Request};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_headers::credential::{
    CheckedCredential, CredentialInput, HeaderContainer, check_pass_through, custom_key_header,
    get_api_key,
};
use betterlite_auth::auth_headers::public_route::{
    normalize_public_auth_route, requires_auth_despite_public,
};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_key_validation::{ValidationFailure, constructed_identity};
use betterlite_auth::auth_route_patterns::public_routes::is_public_route;
use betterlite_auth::auxiliary_routes::public_routes;
use betterlite_auth::bearer_credentials::get_bearer_token;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::route_match::classifier::is_llm_api_route;
use betterlite_auth::route_match::templates::RouteValue;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use std::fmt::Display;
use std::sync::Arc;

mod master;
#[derive(Clone)]
struct BrowserKey(Option<SecretString>);
impl PopulatedRequest {
    // The browser dependency ends after credential resolution, before HTTP admission.
    pub(crate) async fn browser_token(
        self,
        state: &Arc<ServerState>,
        mut request: Request<Body>,
        key: &str,
    ) -> Result<UserAPIKeyAuth, Denied> {
        request.extensions_mut().insert(self);
        let selected = (!key.is_empty()).then(|| get_bearer_token(key).unwrap_or_default());
        request.extensions_mut().insert(BrowserKey(selected));
        let (parts, bytes, received, mut parsed) = receive_request(state, request).await?;
        let _scope = state.virtual_key_auth.scopes.enter();
        let builder = Builder {
            state,
            route: &request_route(&parts),
            parts: &parts,
            bytes: &bytes,
            body: &mut parsed.body,
            received: &received,
            master: state.config.general_settings.master_key.as_ref(),
        };
        match builder.run().await {
            Ok(resolved) => Ok(resolved.token),
            Err(failure) => Err(deny(parts, &bytes, parsed, failure, stage_failure_response).await),
        }
    }
}
#[derive(Debug)]
pub(super) struct Resolved {
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: Option<AuthContext>,
    pub(super) project_principal: bool,
}
pub(super) struct Builder<'request> {
    pub(super) state: &'request Arc<ServerState>,
    pub(super) route: &'request str,
    pub(super) parts: &'request Parts,
    pub(super) bytes: &'request [u8],
    pub(super) body: &'request mut JsonObject,
    pub(super) received: &'request Received,
    pub(super) master: Option<&'request SecretString>,
}
impl Builder<'_> {
    fn failure<M>(&self, message: M) -> StageFailure
    where
        M: Display,
    {
        self.failed(AuthFailure::Other {
            message: message.to_string(),
            param: None,
        })
    }

    fn failed(&self, source: AuthFailure) -> StageFailure {
        StageFailure::ResolvedKey(Box::new(ValidationFailure {
            source: Box::new(source),
            identity: None,
            request_data: self.body.clone(),
        }))
    }

    pub(super) async fn run(mut self) -> Result<Resolved, StageFailure> {
        if let Some(fields) = oauth_fields(self.route, self.parts.uri.query(), self.body) {
            *self.body = fields;
        }
        super::preflight(super::Preflight {
            state: self.state.as_ref(),
            route: self.route,
            headers: &self.parts.headers,
            body: &*self.body,
            bytes: self.bytes,
        })?;
        let values = lowercased_headers(&self.parts.headers);
        let query = self.parts.uri.query().map(str::to_owned);
        let input = self.credential_input(&values, query.as_deref());
        let browser = self.parts.extensions.get::<BrowserKey>();
        let mut selected = input.custom_key_header_name.map_or_else(
            || browser.map_or_else(|| get_api_key(&input).api_key, |key| key.0.clone()),
            |name| Some(custom_key_header(input.headers, name)),
        );
        if let Some(resolved) = self.custom(selected.as_ref()).await? {
            return Ok(resolved);
        }
        if let Some(resolved) = self.public_route()? {
            return Ok(resolved);
        }
        // the full backend dispatch future is large, and boxing it keeps this builder's future small enough for the middleware
        let dispatched = Box::pin(auth_backend_dispatch::run(
            self.state,
            self.parts,
            &*self.body,
            selected.as_ref(),
        ))
        .await?;
        if let Some(context) = dispatched {
            return self.dispatched(context);
        }
        self.early_jwt().await?;
        if let Some(resolved) = self.pass_through(&values, query.as_deref(), &mut selected)? {
            return Ok(resolved);
        }
        master::credential_gate(&mut self, selected).await
    }

    // get_public_key and auth_jwt run before the master key comparison, as they do in prepare, so an unavailable IdP answers first
    async fn early_jwt(&self) -> Result<(), StageFailure> {
        if self.master.is_none() || !is_llm_api_route(&RouteValue::Text(self.parts.uri.path())) {
            return Ok(());
        }
        prefetch_stage(jwt_keys::stage_input_for(
            &self.parts.headers,
            &self.parts.extensions,
        ))
        .await?;
        prefetch_stage(jwt_verification::stage_input_for(
            &self.parts.headers,
            &self.parts.extensions,
        ))
        .await?;
        Ok(())
    }
    async fn custom(
        &self,
        selected: Option<&SecretString>,
    ) -> Result<Option<Resolved>, StageFailure> {
        let Some(port) = self.state.virtual_key_auth.custom.as_ref() else {
            return Ok(None);
        };
        let answer = port
            .authenticate(self.custom_request(selected))
            .await
            .map_err(|failure| self.failed(failure))?;
        let JsonData::Object(fields) = answer else {
            let message = "the custom auth hook must return a UserAPIKeyAuth object".to_owned();
            return Err(self.failure(message));
        };
        let mut token = UserAPIKeyAuth::construct(AuthInput::Dict(fields))
            .map_err(|error| self.failure(error))?;
        if self.state.config.sections.virtual_key_auth.post_checks {
            let Some(post_check) = self.state.virtual_key_auth.post.as_ref() else {
                let message =
                    "enable_post_custom_auth_checks is set but no post-check hook is installed";
                return Err(self.failure(message.to_owned()));
            };
            token = post_check
                .check(token, self.custom_request(selected))
                .await
                .map_err(|failure| self.failed(failure))?;
        }
        *request_identity(&mut token).custom = true;
        Ok(Some(Resolved {
            token,
            context: None,
            project_principal: true,
        }))
    }
    fn public_route(&self) -> Result<Option<Resolved>, StageFailure> {
        let metrics_required = self.state.auth_headers.settings.metrics_required;
        if requires_auth_despite_public(self.route, metrics_required) {
            return Ok(None);
        }
        let configured = &self.state.config.sections.auth_route_patterns.public_routes;
        let metrics_override = normalize_public_auth_route(self.route) == "/metrics";
        if !metrics_override
            && !public_routes().contains(self.route)
            && !is_public_route(self.route, configured)
        {
            return Ok(None);
        }
        let token = constructed_identity(None, Some(UserRole::InternalUserViewer), None)
            .map_err(|error| self.failure(error))?;
        Ok(Some(Resolved {
            token,
            context: None,
            project_principal: true,
        }))
    }
    fn dispatched(&self, context: AuthContext) -> Result<Resolved, StageFailure> {
        let token = match context.principal.source_key.0.clone() {
            Some(token) => token,
            None => constructed_identity(None, None, None).map_err(|error| self.failure(error))?,
        };
        Ok(Resolved {
            token,
            context: Some(context),
            project_principal: true,
        })
    }
    fn pass_through(
        &self,
        values: &Headers,
        query: Option<&str>,
        selected: &mut Option<SecretString>,
    ) -> Result<Option<Resolved>, StageFailure> {
        let input = self.credential_input(values, query);
        let checked =
            check_pass_through(&input, selected.clone(), &HeaderContainer::Headers(values))
                .map_err(|error| self.failure(error))?;
        match checked {
            CheckedCredential::Disabled => {
                let token =
                    constructed_identity(None, None, None).map_err(|error| self.failure(error))?;
                Ok(Some(Resolved {
                    token,
                    context: None,
                    project_principal: true,
                }))
            }
            CheckedCredential::Key(key) => {
                *selected = key;
                Ok(None)
            }
        }
    }
    fn credential_input<'request>(
        &'request self,
        values: &'request Headers,
        query_key: Option<&'request str>,
    ) -> CredentialInput<'request> {
        let slot = &self.state.auth_headers;
        CredentialInput {
            route: self.route,
            headers: values,
            query_key,
            custom_key_header_name: slot.settings.custom_key_header_name.as_deref(),
            pass_through_endpoints: slot.settings.pass_through_endpoints.as_deref(),
            server_root_path: &slot.server_root_path,
        }
    }
    const fn custom_request<'request>(
        &'request self,
        key: Option<&'request SecretString>,
    ) -> CustomRequest<'request> {
        CustomRequest {
            headers: &self.parts.headers,
            route: self.route,
            body: &*self.body,
            api_key: key,
        }
    }
}
