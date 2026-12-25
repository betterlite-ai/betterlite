use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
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

#[tokio::test]
async fn a_stage_denial_stamps_its_exception_on_the_phase() {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut state = state_yaml("");
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.scopes = Arc::new(RecordingScopes {
        order: Arc::clone(&order),
    });
    let gate = Arc::new(Gate::failing(no_db_exception()));
    let mut public = request("GET", "/health/liveliness", &[], "");
    public
        .extensions_mut()
        .insert(admission_rule(Arc::clone(&state), gate));
    let denied = authorized(&state, None, public)
        .await
        .expect_err("the admission stage rejects the public request");
    assert!(matches!(
        denied.failure.as_deref(),
        Some(StageFailure::AuthAdmission(_))
    ));
    assert_eq!(
        *order.lock().unwrap(),
        vec!["enter", "fail raised", "close"]
    );
}
