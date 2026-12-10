use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, header};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::auth::query_json;
use crate::auth::request_body_safety::request_object;
use crate::auth::route_match::decoded_route_path;

// the request facts the stages read, decoded once by their shared input builder
pub struct StageRequest {
    pub route: String,
    pub method: Option<String>,
    pub headers: HeaderMap,
    pub query: JsonObject,
    pub body: JsonObject,
}

impl StageRequest {
    pub(crate) fn read(request: &Request<Body>, body: Option<&Bytes>) -> Self {
        let path = request.uri().path();
        let content_type = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        Self {
            route: decoded_route_path(path).unwrap_or_else(|| path.to_owned()),
            method: Some(request.method().as_str().to_uppercase()),
            headers: request.headers().clone(),
            query: query_json(request.uri().query()),
            body: auth_body(request.uri().query(), body, content_type),
        }
    }
}

// populate_request_with_path_params fills the body's absent keys from the query, so a body value wins and
// the first of a repeated query name stands; a body that failed to parse takes no query params at all
fn auth_body(query: Option<&str>, body: Option<&Bytes>, content_type: &str) -> JsonObject {
    let parsed = match body {
        Some(bytes) if !bytes.is_empty() => request_object(bytes, content_type),
        Some(_) | None => Some(JsonObject::new()),
    };
    let Some(mut object) = parsed else {
        return JsonObject::new();
    };
    for (name, value) in form_urlencoded::parse(query.unwrap_or_default().as_bytes()) {
        object
            .entry(name.into_owned())
            .or_insert(Json::Text(value.into_owned()));
    }
    object
}

mod tests;

#[cfg(test)]
mod inline_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use axum::body::{Body, Bytes};
    use axum::http::{Request, header};
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_db::budget_permission_rows::JsonData;
    use betterlite_db::user_repository::projection::user_record_to_model;
    use betterlite_models::decisions::Json;
    use betterlite_server_base::auth_context::testing::master_caller;

    use super::StageRequest;
    use crate::auth::auth_identity::{StageFailure, StageInput};
    use crate::auth::auth_route_policy::{
        AuthRoutePolicyRule, RoutePolicyStageInput, run_stage, stage_input,
    };

    #[test]
    fn query_fills_an_empty_body() {
        let request = Request::get("/organization/info?organization_id=org-1")
            .body(Body::empty())
            .unwrap();
        let bytes = Bytes::new();
        let facts = StageRequest::read(&request, Some(&bytes));
        assert_eq!(
            facts.body.get("organization_id"),
            Some(&Json::Text("org-1".to_owned()))
        );
        let unbuffered = StageRequest::read(&request, None);
        assert_eq!(
            unbuffered.body.get("organization_id"),
            Some(&Json::Text("org-1".to_owned()))
        );
    }

    #[test]
    fn body_values_win_over_query_parameters() {
        let request =
            Request::post("/organization/member_update?organization_id=query&user_id=query-user")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::empty())
                .unwrap();
        let bytes = Bytes::from_static(br#"{"organization_id":"body"}"#);
        let facts = StageRequest::read(&request, Some(&bytes));
        assert_eq!(
            facts.body.get("organization_id"),
            Some(&Json::Text("body".to_owned()))
        );
        assert_eq!(
            facts.body.get("user_id"),
            Some(&Json::Text("query-user".to_owned()))
        );
    }

    #[test]
    fn unparsable_body_takes_no_query_parameters() {
        let request = Request::post("/organization/member_update?organization_id=query")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::empty())
            .unwrap();
        let bytes = Bytes::from_static(b"not json");
        let facts = StageRequest::read(&request, Some(&bytes));
        assert!(facts.body.is_empty());
    }

    #[test]
    fn repeated_query_name_keeps_its_first_value() {
        let request =
            Request::get("/organization/info?organization_id=first&organization_id=second")
                .body(Body::empty())
                .unwrap();
        let facts = StageRequest::read(&request, None);
        assert_eq!(
            facts.body.get("organization_id"),
            Some(&Json::Text("first".to_owned()))
        );
    }

    fn route_policy_stage(route: &str) -> RoutePolicyStageInput {
        let record: BTreeMap<String, JsonData> =
            serde_json::from_str(r#"{"user_id":"user-1"}"#).unwrap();
        let row: JsonData =
            serde_json::from_str(r#"{"user_id":"user-1","user_role":"internal_user"}"#).unwrap();
        let rule = AuthRoutePolicyRule {
            token: Some(UserAPIKeyAuth::construct(AuthInput::Dict(record)).unwrap()),
            user: user_record_to_model(Some(&row)).unwrap().unwrap(),
        };
        let mut request = Request::get(route).body(Body::empty()).unwrap();
        request.extensions_mut().insert(Arc::new(rule));
        let Ok(StageInput::AuthRoutePolicy(stage)) =
            stage_input(&request, Some(&master_caller()), None)
        else {
            panic!("the route policy builds its own stage input");
        };
        *stage
    }

    #[test]
    fn organization_routes_wait_for_the_admission_organization_check() {
        run_stage(&route_policy_stage("/organization/info")).unwrap();
    }

    #[test]
    fn other_routes_still_run_the_early_policy() {
        assert!(matches!(
            run_stage(&route_policy_stage("/user/new")),
            Err(StageFailure::AuthRoutePolicy(_))
        ));
    }
}
