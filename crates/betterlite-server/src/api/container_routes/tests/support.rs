use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::header::ALLOW;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_prompts::arguments::json::{Json, Object as JsonObject};
use tower::ServiceExt as _;

use crate::api::batch_create_route::tests::answer_of;
use crate::api::container_file_requests::tests::support::{FakeAccess, FakeProcessing};
use crate::api::container_file_requests::{ContainerProcessingBody, ContainerProcessingReply};
use crate::api::container_routes::error::{ContainerRouteError, OwnerError};
use crate::api::container_routes::ports::{ContainerOwners, ContainerPages, OwnedList};
use crate::api::container_routes::{ContainerRoutes, router};
use crate::auth::auth_identity::AuthContext;

pub(super) fn admin() -> AuthContext {
    let document = r#"{"principal_type":"human","subject":"admin","auth_method":"api_key","user":{"id":"admin"},"roles":["platform_admin"]}"#;
    let principal: Principal = serde_json::from_str(document).unwrap();
    AuthContext { principal }
}

pub(super) fn object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn reply(text: &str) -> ContainerProcessingReply {
    let mut headers = HeaderMap::new();
    headers.insert("x-litellm-call-id", HeaderValue::from_static("call-1"));
    ContainerProcessingReply {
        headers,
        body: ContainerProcessingBody::Json(object(text)),
    }
}

// one list_owned call as the fake saw it: the client's cursor and limit and the provider pick
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OwnedCall {
    pub(super) after: Option<String>,
    pub(super) limit: Option<i64>,
    pub(super) provider: String,
}

// list_owned fetches two pages of 100, as list_owned_containers would, and answers them side by side
#[derive(Default)]
pub(super) struct FakeOwners {
    pub(super) record_failure: Mutex<Option<OwnerError>>,
    recorded: Mutex<Vec<(JsonObject, String)>>,
    listed: Mutex<Vec<OwnedCall>>,
}

impl FakeOwners {
    pub(super) fn failing(error: OwnerError) -> Self {
        let owners = Self::default();
        *owners.record_failure.lock().unwrap() = Some(error);
        owners
    }

    pub(super) fn recorded(&self) -> Vec<(JsonObject, String)> {
        self.recorded.lock().unwrap().clone()
    }

    pub(super) fn listed(&self) -> Vec<OwnedCall> {
        self.listed.lock().unwrap().clone()
    }
}

#[async_trait]
impl ContainerOwners for FakeOwners {
    async fn list_owned(
        &self,
        pages: &dyn ContainerPages,
        list: OwnedList<'_>,
    ) -> Result<JsonObject, ContainerRouteError> {
        self.listed.lock().unwrap().push(OwnedCall {
            after: list.after.map(str::to_owned),
            limit: list.limit,
            provider: list.provider.to_owned(),
        });
        let first = pages
            .fetch_page(list.after.map(str::to_owned), Some(100))
            .await?;
        let second = pages
            .fetch_page(Some("cntr_100".to_owned()), Some(100))
            .await?;
        let mut answer = JsonObject::new();
        let both = Json::List(vec![Json::Object(first), Json::Object(second)]);
        answer.insert("pages".to_owned(), both);
        Ok(answer)
    }

    async fn record_owner(
        &self,
        reply: &JsonObject,
        _caller: &AuthContext,
        provider: &str,
    ) -> Result<JsonObject, OwnerError> {
        let seen = (reply.clone(), provider.to_owned());
        self.recorded.lock().unwrap().push(seen);
        let failure = self.record_failure.lock().unwrap().take();
        if let Some(error) = failure {
            return Err(error);
        }
        let mut recorded = reply.clone();
        recorded.insert("recorded".to_owned(), Json::Bool(true));
        Ok(recorded)
    }
}

// the three fakes behind the module's own router
pub(super) struct Fakes {
    pub(super) access: Arc<FakeAccess>,
    pub(super) owners: Arc<FakeOwners>,
    pub(super) processing: Arc<FakeProcessing>,
}

impl Fakes {
    pub(super) fn new(processing: FakeProcessing) -> Self {
        Self {
            access: Arc::new(FakeAccess::granting()),
            owners: Arc::new(FakeOwners::default()),
            processing: Arc::new(processing),
        }
    }

    pub(super) fn app(&self) -> Router {
        router(ContainerRoutes {
            access: Arc::<FakeAccess>::clone(&self.access),
            owners: Arc::<FakeOwners>::clone(&self.owners),
            processing: Arc::<FakeProcessing>::clone(&self.processing),
            limits: ApiLimits::default(),
        })
    }

    // one request through the module's router, as B756 would have authenticated it
    pub(super) async fn send(
        &self,
        call: Call<'_>,
        caller: Option<AuthContext>,
    ) -> (StatusCode, JsonValue) {
        let response = self.app().oneshot(request(call, caller)).await.unwrap();
        answer_of(response).await
    }

    // the status and the Allow header alone, since a HEAD answer carries no body
    pub(super) async fn status(
        &self,
        call: Call<'_>,
        caller: Option<AuthContext>,
    ) -> (StatusCode, Option<String>) {
        let response = self.app().oneshot(request(call, caller)).await.unwrap();
        let allow = response
            .headers()
            .get(ALLOW)
            .map(|value| value.to_str().unwrap().to_owned());
        (response.status(), allow)
    }
}

#[derive(Clone)]
pub(super) struct Call<'call> {
    pub(super) method: Method,
    pub(super) uri: &'call str,
    pub(super) header: Option<&'call str>,
    pub(super) body: &'call str,
}

impl<'call> Call<'call> {
    pub(super) const fn get(uri: &'call str) -> Self {
        Self {
            method: Method::GET,
            uri,
            header: None,
            body: "",
        }
    }

    pub(super) const fn delete(uri: &'call str) -> Self {
        Self {
            method: Method::DELETE,
            uri,
            header: None,
            body: "",
        }
    }

    pub(super) const fn post(uri: &'call str, body: &'call str) -> Self {
        Self {
            method: Method::POST,
            uri,
            header: None,
            body,
        }
    }
}

fn request(call: Call<'_>, caller: Option<AuthContext>) -> Request<Body> {
    let mut builder = Request::builder().method(call.method).uri(call.uri);
    if let Some(provider) = call.header {
        builder = builder.header("custom-llm-provider", provider);
    }
    let mut built = builder
        .header("content-type", "application/json")
        .body(Body::from(call.body.to_owned()))
        .unwrap();
    if let Some(context) = caller {
        built.extensions_mut().insert(context);
    }
    built
}
