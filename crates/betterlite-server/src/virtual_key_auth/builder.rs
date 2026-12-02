use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_headers::credential::{
    CheckedCredential, CredentialInput, HeaderContainer, check_pass_through, custom_key_header,
    get_api_key,
};
use betterlite_auth::auth_headers::public_route::requires_auth_despite_public;
use betterlite_auth::auth_key_validation::{ValidationFailure, constructed_identity};
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_route_patterns::public_routes::is_public_route;
use betterlite_auth::auxiliary_routes::public_routes;
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use secrecy::{ExposeSecret as _, SecretString};

use super::intake::{Headers, Received, headers};
use super::ports::CustomRequest;
use crate::auth::auth_backend_dispatch;
use crate::auth::auth_cached_sessions;
use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::master_database_auth;
use crate::state::ServerState;

// The credential the request presented after every selector ran, and the identity the builder answered with.
pub(super) struct Resolved {
    pub(super) token: UserAPIKeyAuth,
    pub(super) context: Option<AuthContext>,
    pub(super) presented: Option<SecretString>,
}

// _user_api_key_auth_builder's preflight, credential selection and credential gate over one parsed request.
pub(super) struct Builder<'request> {
    pub(super) state: &'request ServerState,
    pub(super) route: &'request str,
    pub(super) parts: &'request axum::http::request::Parts,
    pub(super) bytes: &'request [u8],
    pub(super) body: &'request mut JsonObject,
    pub(super) received: &'request Received,
    pub(super) master: Option<&'request SecretString>,
}

impl Builder<'_> {
    pub(super) async fn run(mut self) -> Result<Resolved, StageFailure> {
        super::preflight(super::Preflight {
            state: self.state,
            route: self.route,
            headers: &self.parts.headers,
            body: &*self.body,
            bytes: self.bytes,
        })?;
        let values = headers(self.parts);
        let query = self.parts.uri.query().map(str::to_owned);
        let mut selected = self.select(&values, query.as_deref())?;
        if let Some(resolved) = self.custom(selected.as_ref()).await? {
            return Ok(resolved);
        }
        if let Some(resolved) = self.public_route(selected.as_ref())? {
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
            return self.dispatched(context, selected);
        }
        if let Some(resolved) = self.pass_through(&values, query.as_deref(), &mut selected)? {
            return Ok(resolved);
        }
        self.credential_gate(selected).await
    }

    fn select(
        &self,
        values: &Headers,
        query: Option<&str>,
    ) -> Result<Option<SecretString>, StageFailure> {
        let input = self.credential_input(values, query);
        let selected = get_api_key(&input).api_key;
        Ok(match input.custom_key_header_name {
            Some(name) => Some(custom_key_header(input.headers, name)),
            None => selected,
        })
    }

    // The MIT build has no enterprise string path, so the hook's answer must validate as a user auth object.
    async fn custom(&self, selected: Option<&SecretString>) -> Result<Option<Resolved>, StageFailure> {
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
            .map_err(|error| self.failure(error.to_string()))?;
        if self.state.config.sections.virtual_key_auth.post_checks {
            token = self.post_checked(token, selected).await?;
        }
        *request_identity(&mut token).custom = true;
        Ok(Some(Resolved {
            token,
            context: None,
            presented: selected.cloned(),
        }))
    }

    async fn post_checked(
        &self,
        token: UserAPIKeyAuth,
        selected: Option<&SecretString>,
    ) -> Result<UserAPIKeyAuth, StageFailure> {
        let Some(post) = self.state.virtual_key_auth.post.as_ref() else {
            let message =
                "enable_post_custom_auth_checks is set but no post-check hook is installed".to_owned();
            return Err(self.failure(message));
        };
        post.check(token, self.custom_request(selected))
            .await
            .map_err(|failure| self.failed(failure))
    }

    fn public_route(&self, presented: Option<&SecretString>) -> Result<Option<Resolved>, StageFailure> {
        let metrics_required = self.state.auth_headers.settings.metrics_required;
        if requires_auth_despite_public(self.route, metrics_required) {
            return Ok(None);
        }
        let configured = &self.state.config.sections.auth_route_patterns.public_routes;
        if !public_routes().contains(self.route) && !is_public_route(self.route, configured) {
            return Ok(None);
        }
        let token = self.identity(None, Some(UserRole::InternalUserViewer), None)?;
        Ok(Some(Resolved {
            token,
            context: None,
            presented: presented.cloned(),
        }))
    }

    fn dispatched(
        &self,
        context: AuthContext,
        presented: Option<SecretString>,
    ) -> Result<Resolved, StageFailure> {
        let token = match context.principal.source_key.0.clone() {
            Some(token) => token,
            None => self.identity(None, None, None)?,
        };
        Ok(Resolved {
            token,
            context: Some(context),
            presented,
        })
    }

    fn pass_through(
        &self,
        values: &Headers,
        query: Option<&str>,
        selected: &mut Option<SecretString>,
    ) -> Result<Option<Resolved>, StageFailure> {
        let input = self.credential_input(values, query);
        let checked = check_pass_through(
            &input,
            selected.clone(),
            &HeaderContainer::Headers(values),
        )
        .map_err(|error| self.failure(error.to_string()))?;
        match checked {
            CheckedCredential::Disabled => {
                let token = self.identity(None, None, None)?;
                Ok(Some(Resolved {
                    token,
                    context: None,
                    presented: None,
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
            let token = self.identity(
                selected.as_ref(),
                Some(UserRole::InternalUser),
                self.received.span.clone(),
            )?;
            return Ok(Resolved {
                token,
                context: None,
                presented: selected,
            });
        };
        let Some(presented) = selected.clone() else {
            return Err(self.failure("No api key passed in.".to_owned()));
        };
        if presented.expose_secret().is_empty() {
            let message = "Malformed API Key passed in. Ensure Key has `Bearer ` prefix.".to_owned();
            return Err(self.failure(message));
        }
        if self.route == "/user/auth" {
            return self.user_auth(presented);
        }
        let request = MasterDatabaseRequest {
            presented: PresentedCredential::Text(presented.clone()),
            is_master_key_valid: auth_cached_sessions::session(Some(&presented), Some(master)),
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
            presented: Some(presented),
        })
    }

    fn user_auth(&self, presented: SecretString) -> Result<Resolved, StageFailure> {
        if self.state.config.sections.virtual_key_auth.allow_user_auth {
            let token = self.identity(None, None, None)?;
            return Ok(Resolved {
                token,
                context: None,
                presented: Some(presented),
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

    fn custom_request(&self, key: Option<&SecretString>) -> CustomRequest<'_> {
        CustomRequest {
            headers: &self.parts.headers,
            route: self.route,
            body: &*self.body,
            api_key: key,
        }
    }

    fn identity(
        &self,
        key: Option<&SecretString>,
        role: Option<UserRole>,
        span: Option<ParentOtelSpan>,
    ) -> Result<UserAPIKeyAuth, StageFailure> {
        constructed_identity(key, role, span).map_err(|error| self.failure(error.to_string()))
    }

    fn failure(&self, message: String) -> StageFailure {
        self.failed(AuthFailure::Other {
            message,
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
}
