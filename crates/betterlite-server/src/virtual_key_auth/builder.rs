use super::intake::{Headers, Received};
use super::ports::CustomRequest;
use crate::auth::auth_headers::lowercased_headers;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::master_database_auth;
use crate::auth::{
    auth_backend_dispatch, auth_cached_sessions, auth_key_lookup, jwt_keys, jwt_verification,
    prefetch_stage,
};
use crate::state::ServerState;
use axum::http::request::Parts;
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_headers::credential::{
    CheckedCredential, CredentialInput, HeaderContainer, check_pass_through, custom_key_header,
    get_api_key,
};
use betterlite_auth::auth_headers::public_route::{
    normalize_public_auth_route, requires_auth_despite_public,
};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_key_validation::{ValidationFailure, constructed_identity};
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_route_patterns::public_routes::is_public_route;
use betterlite_auth::auxiliary_routes::public_routes;
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::route_match::classifier::is_llm_api_route;
use betterlite_auth::route_match::templates::RouteValue;
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use secrecy::{ExposeSecret as _, SecretString};
use std::fmt::Display;
use std::sync::Arc;
#[derive(Debug)]
pub(super) struct Resolved {
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: Option<AuthContext>,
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
        let mut selected = input.custom_key_header_name.map_or_else(
            || get_api_key(&input).api_key,
            |name| Some(custom_key_header(input.headers, name)),
        );
        if let Some(resolved) = self.custom(selected.as_ref()).await? {
            return Ok(resolved);
        }
        if let Some(resolved) = self.public_route()? {
            return Ok(resolved);
        }
        let dispatched = auth_backend_dispatch::run(
            self.state,
            &self.parts.headers,
            self.parts.uri.path(),
            &self.parts.extensions,
        )
        .await?;
        if let Some(context) = dispatched {
            return self.dispatched(context);
        }
        self.early_jwt().await?;
        if let Some(resolved) = self.pass_through(&values, query.as_deref(), &mut selected)? {
            return Ok(resolved);
        }
        self.credential_gate(selected).await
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
                }))
            }
            CheckedCredential::Key(key) => {
                *selected = key;
                Ok(None)
            }
        }
    }
    async fn credential_gate(
        &mut self,
        selected: Option<SecretString>,
    ) -> Result<Resolved, StageFailure> {
        let Some(master) = self.master else {
            let token = constructed_identity(
                selected.as_ref(),
                Some(UserRole::InternalUser),
                self.received.span.clone(),
            )
            .map_err(|error| self.failure(error))?;
            return Ok(Resolved {
                token,
                context: None,
            });
        };
        self.master_gate(selected, master).await
    }
    async fn master_gate(
        &mut self,
        selected: Option<SecretString>,
        master: &SecretString,
    ) -> Result<Resolved, StageFailure> {
        let Some(presented) = selected.clone() else {
            return Err(self.failure("No api key passed in.".to_owned()));
        };
        if presented.expose_secret().is_empty() {
            let message =
                "Malformed API Key passed in. Ensure Key has `Bearer ` prefix.".to_owned();
            return Err(self.failure(message));
        }
        if self.route == "/user/auth" {
            return self.user_auth();
        }
        let is_master = auth_cached_sessions::session(Some(&presented), Some(master));
        if !is_master && let Some(resolved) = self.authenticator_credential(&presented).await? {
            return Ok(resolved);
        }
        let request = MasterDatabaseRequest {
            presented: PresentedCredential::Text(presented.clone()),
            is_master_key_valid: is_master,
            resolved_token: None,
            request_data: self.body.clone(),
            route: self.route.to_owned(),
            start_time: self
                .received
                .at
                .unwrap_or_else(|| self.state.virtual_key_auth.clock.now())
                .fixed_offset(),
            parent_otel_span: self.received.span.clone(),
            end_user_params: EndUserParams::default(),
            end_user_object: None,
        };
        let resolver = master_database_auth::resolver_for(self.state);
        let outcome = master_database_auth::resolve(self.state, resolver, request, master).await?;
        *self.body = outcome.request_data;
        Ok(Resolved {
            token: outcome.token,
            context: None,
        })
    }

    // The older key lookup answers when no master_and_database resolver is installed.
    async fn authenticator_credential(
        &self,
        presented: &SecretString,
    ) -> Result<Option<Resolved>, StageFailure> {
        if master_database_auth::resolver_for(self.state).is_some() {
            return Ok(None);
        }
        let Some(authenticator) = auth_key_lookup::authenticator_for(&self.parts.extensions) else {
            return Ok(None);
        };
        let outcome = authenticator
            .authenticate(presented.expose_secret())
            .await
            .map_err(|error| {
                StageFailure::KeyLookup(Box::new(
                    as_proxy_exception(&error.failure()).exception().clone(),
                ))
            })?;
        Ok(Some(Resolved {
            token: outcome.auth,
            context: None,
        }))
    }

    fn user_auth(&self) -> Result<Resolved, StageFailure> {
        if self.state.config.sections.virtual_key_auth.allow_user_auth {
            let token =
                constructed_identity(None, None, None).map_err(|error| self.failure(error))?;
            return Ok(Resolved {
                token,
                context: None,
            });
        }
        Err(self.failed(AuthFailure::Http {
            detail: "'allow_user_auth' not set or set to False".to_owned(),
            param: None,
            status_code: 403,
            invalid_virtual_key: false,
        }))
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
