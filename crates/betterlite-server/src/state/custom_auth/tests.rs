#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::BundledCatalog;
use betterlite_server_ops::custom_auth::flags::CommonChecks;

use super::{CustomAuthError, Ports, Slot};
use crate::server::shared_state::shared;
use crate::state::shared::Shared;
use crate::state::virtual_key_auth::Slot as AuthSlot;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest, PostCustomAuth};

const CONFIGURED: &str = "general_settings:\n  custom_auth: my_hooks.authenticate\n";

struct EchoHook;

#[async_trait]
impl CustomAuth for EchoHook {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        Ok(JsonData::Null)
    }
}

struct EchoPost;

#[async_trait]
impl PostCustomAuth for EchoPost {
    async fn check(
        &self,
        auth: UserAPIKeyAuth,
        _request: CustomRequest<'_>,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        Ok(auth)
    }
}

fn slots(source: &str) -> (Slot, AuthSlot) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the test config loads");
    let resources = runtime_shared();
    (
        Slot::new(&config, &resources),
        AuthSlot::new(&config, &resources),
    )
}

fn runtime_shared() -> Shared {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    shared(BundledCatalog::default().get(), client, BTreeMap::new()).unwrap()
}

#[test]
fn configured_callable_without_port_fails_startup() {
    let (slot, mut auth) = slots(CONFIGURED);
    let error = slot.install(Ports::default(), &mut auth).unwrap_err();
    assert!(matches!(error, CustomAuthError::ConfiguredHookMissing));
    assert!(auth.custom.is_none());
    assert!(auth.post.is_none());
}

#[test]
fn installed_ports_move_into_the_auth_slot() {
    let (slot, mut auth) = slots(CONFIGURED);
    let ports = Ports {
        custom: Some(Arc::new(EchoHook)),
        post: Some(Arc::new(EchoPost)),
    };
    slot.install(ports, &mut auth)
        .expect("the configured callable is installed");
    assert!(auth.custom.is_some());
    assert!(auth.post.is_some());
}

#[test]
fn unconfigured_callable_installs_without_a_hook() {
    let (slot, mut auth) = slots("");
    let ports = Ports {
        custom: None,
        post: Some(Arc::new(EchoPost)),
    };
    slot.install(ports, &mut auth)
        .expect("no callable is configured, so a missing port is fine");
    assert!(auth.custom.is_none());
    assert!(auth.post.is_some());
}

#[test]
fn settings_and_once_flags_come_from_the_config() {
    let source = "general_settings:\n  custom_auth: my_hooks.authenticate\n  custom_auth_run_common_checks: false\n\
                  litellm_settings:\n  enable_post_custom_auth_checks: true\n";
    let (slot, _auth) = slots(source);
    let settings = slot.settings();
    assert_eq!(settings.callable.as_deref(), Some("my_hooks.authenticate"));
    assert!(!settings.run_common_checks);
    assert!(settings.post_checks);
    // Slot::new emitted the warning, so the shared once-flag refuses a second emission
    let common = CommonChecks {
        custom_auth_configured: true,
        run_common_checks: false,
    };
    assert!(
        slot.flags()
            .warn_once_if_custom_auth_skips_common_checks(common)
            .is_none()
    );
    let (quiet, _auth) = slots("");
    assert!(
        quiet
            .flags()
            .warn_once_if_custom_auth_skips_common_checks(common)
            .is_some()
    );
}
