use super::{Builder, Resolved};
use crate::auth::auth_identity::StageFailure;
use crate::auth::{auth_cached_sessions, auth_key_lookup, master_database_auth};
use betterlite_auth::auth_errors::conversion::{AuthFailure, as_proxy_exception};
use betterlite_auth::auth_key_validation::constructed_identity;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::user_roles::UserRole;
use secrecy::{ExposeSecret as _, SecretString};

impl Builder<'_> {
    pub(super) async fn credential_gate(
        &mut self,
        selected: Option<SecretString>,
    ) -> Result<Resolved, StageFailure> {
        match self.master {
            Some(master) => self.master_gate(selected, master).await,
            None => self.internal_user_identity(selected),
        }
    }

    // With no master key configured, the request answers as the internal user carrying the presented key.
    fn internal_user_identity(
        &self,
        selected: Option<SecretString>,
    ) -> Result<Resolved, StageFailure> {
        let token = constructed_identity(
            selected.as_ref(),
            Some(UserRole::InternalUser),
            self.received.span.clone(),
        )
        .map_err(|error| self.failure(error))?;
        Ok(Resolved {
            token,
            context: None,
        })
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
}
