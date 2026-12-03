use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_db::budget_permission_rows::JsonData;
use rstest::rstest;

use crate::virtual_key_auth::ports::{CustomAuth, CustomRequest};
use crate::virtual_key_auth::tests::support::{
    RecordingScopes, RecordingSeal, authorized, request, state_yaml,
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
#[case::failure(true, vec!["enter", "builder", "close"])]
#[tokio::test]
async fn scopes_cover_builder_and_close_on_failure(
    #[case] reject: bool,
    #[case] expected: Vec<&str>,
) {
    let order = Arc::new(Mutex::new(Vec::new()));
    let mut state = state_yaml("");
    {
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
        }))
    };
    let result = authorized(&state, None, request("GET", "/v1/models", &[], "")).await;
    assert_eq!(result.is_err(), reject);
    assert_eq!(*order.lock().unwrap(), expected);
}
