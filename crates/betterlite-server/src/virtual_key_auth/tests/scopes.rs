use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::ConnectInfo;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use crate::auth::auth_identity::StageFailure;
use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};
use crate::virtual_key_auth::tests::support::{
    Gate, RecordingScopes, RecordingSeal, admission_rule, authorized, no_db_exception, request,
    state_yaml,
};

struct ScopedAuth {
    order: Arc<Mutex<Vec<&'static str>>>,
    reject: bool,
}

#[async_trait]
impl CustomAuth for ScopedAuth {
    async fn authenticate(&self, _request: CustomRequest<'_>) -> Result<JsonData, AuthFailure> {
        self.order.lock().unwrap().push("builder");
        if self.reject {
            return Err(AuthFailure::Other {
                message: "the custom credential was rejected".to_owned(),
                param: None,
            });
        }
        Ok(JsonData::Object(BTreeMap::new()))
    }
}

#[rstest]
#[case::success(false, vec!["enter", "builder", "close", "seal"])]
#[case::failure(true, vec!["enter", "builder", "fail raised", "close"])]
#[tokio::test]
async fn scopes_cover_builder_and_close_on_failure(
    #[case] reject: bool,
    #[case] expected: Vec<&str>,
) {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut state = state_yaml("");
    let slot = &mut Arc::get_mut(&mut state).unwrap().virtual_key_auth;
    slot.scopes = Arc::new(RecordingScopes {
        order: Arc::clone(&order),
    });
    slot.identity_seal = Arc::new(RecordingSeal {
        order: Arc::clone(&order),
    });
    slot.custom = Some(Arc::new(ScopedAuth {
        order: Arc::clone(&order),
        reject,
    }));
    let result = authorized(&state, None, request("GET", "/v1/models", &[], "")).await;
    assert_eq!(result.is_err(), reject);
    assert_eq!(*order.lock().unwrap(), expected);
}

const OAUTH2_PROXY: &str = "general_settings:\n  master_key: sk-master\n  enable_oauth2_proxy_auth: true\n  trusted_proxy_ranges: [10.0.0.0/8]\n  oauth2_config_mappings:\n    user_id: X-User-Id\n";

// an OAuth2 proxy caller skips the stage loop, yet its admission denial stamps the phase and its identity is sealed after it
#[rstest]
#[case::stage_loop_denial("", "/health/liveliness", true, vec!["enter", "fail raised", "close"])]
#[case::dispatched_denial(OAUTH2_PROXY, "/v1/models", true, vec!["enter", "fail raised", "close"])]
#[case::dispatched(OAUTH2_PROXY, "/v1/models", false, vec!["enter", "close", "seal"])]
#[tokio::test]
async fn admission_runs_inside_the_auth_phase(
    #[case] source: &str,
    #[case] route: &str,
    #[case] rejected: bool,
    #[case] expected: Vec<&str>,
) {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut state = state_yaml(source);
    let slot = &mut Arc::get_mut(&mut state).unwrap().virtual_key_auth;
    slot.scopes = Arc::new(RecordingScopes {
        order: Arc::clone(&order),
    });
    slot.identity_seal = Arc::new(RecordingSeal {
        order: Arc::clone(&order),
    });
    let mut caller = request("GET", route, &[("x-user-id", "oauth-user")], "");
    let extensions = caller.extensions_mut();
    let peer = SocketAddr::from((Ipv4Addr::new(10, 0, 0, 5), 4000));
    extensions.insert(ConnectInfo(peer));
    if rejected {
        let gate = Arc::new(Gate::failing(no_db_exception()));
        extensions.insert(admission_rule(Arc::clone(&state), gate));
    }
    let master = state.config.general_settings.master_key.clone();
    let outcome = authorized(&state, master, caller).await;
    let failure = outcome.err().and_then(|denied| denied.failure);
    assert_eq!(
        matches!(failure.as_deref(), Some(StageFailure::AuthAdmission(_))),
        rejected
    );
    assert_eq!(*order.lock().unwrap(), expected);
}
