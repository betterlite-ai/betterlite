#![cfg(test)]
use super::{ActingPorts, ToolsetRef, resolve_acting_auth};
use crate::rest_access::error::{RestAccessError, RestDetail};
use crate::rest_access::tests::auth;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use rstest::rstest;
use std::sync::Mutex;

struct Fake {
    calls: Mutex<Vec<String>>,
    lookup: Result<Option<ToolsetRef>, RestAccessError>,
    refusal: Option<RestAccessError>,
}
impl ActingPorts for Fake {
    async fn acting_user_auth(
        &self,
        caller: &UserAPIKeyAuth,
    ) -> Result<UserAPIKeyAuth, RestAccessError> {
        assert_eq!(
            serde_json::to_string(caller).unwrap(),
            serde_json::to_string(&auth("test-caller")).unwrap()
        );
        self.calls.lock().unwrap().push("acting".to_owned());
        self.refusal
            .clone()
            .map_or_else(|| Ok(auth("test-acting")), Err)
    }
    async fn toolset_by_name(&self, name: &str) -> Result<Option<ToolsetRef>, RestAccessError> {
        self.calls.lock().unwrap().push(format!("lookup:{name}"));
        self.lookup.clone()
    }
    async fn apply_toolset_scope(
        &self,
        caller: &UserAPIKeyAuth,
        id: &str,
    ) -> Result<UserAPIKeyAuth, RestAccessError> {
        assert_eq!(
            serde_json::to_string(caller).unwrap(),
            serde_json::to_string(&auth("test-caller")).unwrap()
        );
        self.calls.lock().unwrap().push(format!("scope:{id}"));
        self.refusal
            .clone()
            .map_or_else(|| Ok(auth("test-scoped")), Err)
    }
}

#[rstest]
#[case::absent(None, "test-acting", vec!["acting"])]
#[case::empty(Some(""), "test-acting", vec!["acting"])]
#[case::named(Some("test-tools"), "test-scoped", vec!["lookup:test-tools", "scope:test-toolset"])]
#[tokio::test]
async fn selects_identity(
    #[case] name: Option<&str>,
    #[case] user: &str,
    #[case] calls: Vec<&str>,
) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        lookup: Ok(Some(ToolsetRef {
            toolset_id: "test-toolset".to_owned(),
        })),
        refusal: None,
    };
    let result = resolve_acting_auth(name, &auth("test-caller"), &port)
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_string(&result).unwrap(),
        serde_json::to_string(&auth(user)).unwrap()
    );
    assert_eq!(*port.calls.lock().unwrap(), calls);
}

#[rstest]
#[case::unknown(Ok(None), RestAccessError::Http { status: 404, detail: RestDetail::Text("Toolset 'test-tools' not found".to_owned()) })]
#[case::database(Err(RestAccessError::Http { status: 500, detail: RestDetail::Error { error: "Database not available. Connect a database to your proxy".to_owned() } }), RestAccessError::Http { status: 500, detail: RestDetail::Error { error: "Database not available. Connect a database to your proxy".to_owned() } })]
#[case::port(Err(RestAccessError::Port("test-lookup".to_owned())), RestAccessError::Port("test-lookup".to_owned()))]
#[tokio::test]
async fn lookup_refusals(
    #[case] lookup: Result<Option<ToolsetRef>, RestAccessError>,
    #[case] expected: RestAccessError,
) {
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        lookup,
        refusal: None,
    };
    assert_eq!(
        resolve_acting_auth(Some("test-tools"), &auth("test-caller"), &port)
            .await
            .unwrap_err(),
        expected
    );
    assert_eq!(*port.calls.lock().unwrap(), ["lookup:test-tools"]);
}

#[rstest]
#[case::acting(None)]
#[case::scope(Some("test-tools"))]
#[tokio::test]
async fn preserves_refusals(#[case] name: Option<&str>) {
    let error = RestAccessError::Http {
        status: 403,
        detail: RestDetail::Text("test-denied".to_owned()),
    };
    let port = Fake {
        calls: Mutex::new(Vec::new()),
        lookup: Ok(Some(ToolsetRef {
            toolset_id: "test-toolset".to_owned(),
        })),
        refusal: Some(error.clone()),
    };
    assert_eq!(
        resolve_acting_auth(name, &auth("test-caller"), &port)
            .await
            .unwrap_err(),
        error
    );
}
