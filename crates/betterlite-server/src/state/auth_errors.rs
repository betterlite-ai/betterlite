use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::handler::{AuthErrorSettings, LogSwitches};
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_auth::auth_route_patterns::normalize::RouteNormalizer;
use betterlite_config::sections::auth_errors::parse_key_identity;
use betterlite_config::types::Config;
use betterlite_db::database_availability::policy::allows_requests_during_outage;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};

use crate::state::shared::Shared;

// proxy_logging_obj.post_call_failure_hook, which may hand back the exception the client gets instead
#[async_trait]
pub trait AuthFailureHook: Send + Sync {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError>;
}

pub struct Slot {
    pub settings: AuthErrorSettings,
    // both compile fixed patterns, so None only means the build itself is broken and rejections keep their own response
    pub routes: Option<RouteNormalizer>,
    pub redactor: Option<Redactor>,
    // app::callbacks::start installs the proxy failure hook here; until then every rejection is answered as raised
    pub hook: Mutex<Option<Arc<dyn AuthFailureHook>>>,
}

impl Slot {
    #[must_use]
    pub fn hook(&self) -> Option<Arc<dyn AuthFailureHook>> {
        self.hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(Arc::clone)
    }

    #[must_use]
    pub fn new(config: &Config, _shared: &Shared) -> Self {
        let switches = &config.sections.auth_errors;
        let outage = &config.sections.database_availability.allow_requests;
        Self {
            settings: AuthErrorSettings {
                log: LogSwitches {
                    client_error_tracebacks: switches.log_client_error_tracebacks,
                    key_identity: switches.log_auth_failure_key_identity,
                },
                allow_on_outage: matches!(allows_requests_during_outage(outage), Ok(true)),
                use_x_forwarded_for: config.sections.auth_request_policy.use_x_forwarded_for,
            },
            routes: RouteNormalizer::new().ok(),
            redactor: Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).ok(),
            hook: Mutex::new(None),
        }
    }

    // AuthExceptionHandler reads the module attribute per failure, which a stored row sets
    #[must_use]
    pub fn current_settings(&self, shared: &Shared) -> AuthErrorSettings {
        let key_identity = shared.config_sync.runtime_overrides.current(
            "log_auth_failure_key_identity",
            &self.settings.log.key_identity,
            parse_key_identity,
        );
        AuthErrorSettings {
            log: LogSwitches {
                client_error_tracebacks: self.settings.log.client_error_tracebacks,
                key_identity,
            },
            allow_on_outage: self.settings.allow_on_outage,
            use_x_forwarded_for: self.settings.use_x_forwarded_for,
        }
    }
}
