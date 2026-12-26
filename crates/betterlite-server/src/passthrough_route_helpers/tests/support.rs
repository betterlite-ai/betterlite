use std::collections::BTreeMap;
use std::mem::take;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_stream::stream;
use async_trait::async_trait;
use axum::body::Body;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::JsonObject as RequestBody;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::error::HttpError;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Headers;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use bytes::Bytes;
use futures_util::StreamExt as _;
use futures_util::stream::iter as stream_iter;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::super::provider_info::{ProviderInfo, ProviderInfoLookup, UnknownProvider};
use super::super::relay::UpstreamResponse;
use super::super::router_relay::{
    RouterPassthrough, RouterPassthroughCall, RouterPassthroughError, RouterPassthroughReply,
};
use super::super::routes::PassThroughRoutes;
use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_lifecycle::handler::ports::{SseByteStream, SseKeepalive};
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};

pub(super) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(super) fn json_object(text: &str) -> RequestBody {
    serde_json::from_str(text).unwrap()
}

pub(super) fn model_params(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(super) fn auth(source: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(source).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(super) fn request(method: &str, uri: &str, headers: &[(&str, &str)], body: Body) -> Request {
    let mut built = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).unwrap())
        .uri(uri);
    for (name, value) in headers {
        built = built.header(*name, *value);
    }
    built.body(body).unwrap()
}

pub(super) fn body(json: &str) -> Body {
    Body::from(json.to_owned())
}

pub(super) async fn read_body(request: &mut Request) -> String {
    let bytes = to_bytes(take(request.body_mut()), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

pub(super) async fn response_bytes(response: Response) -> Vec<u8> {
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    body.to_vec()
}

pub(super) fn upstream(status: u16, headers: &[(&str, &str)], body: &str) -> UpstreamResponse {
    UpstreamResponse {
        status,
        headers: headers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect(),
        body: Bytes::from(body.to_owned()),
    }
}

pub(super) fn chunks(items: Vec<Result<Vec<u8>, HttpError>>) -> SseByteStream {
    stream_iter(items).boxed()
}

pub(super) fn bytes(text: &str) -> Vec<u8> {
    text.as_bytes().to_vec()
}

pub(super) fn credentials(pairs: &[(&str, &str)]) -> SharedEndpointRouter {
    let environment: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    SharedEndpointRouter::from(PassthroughEndpointRouter {
        deployments: Vec::new(),
        resolve_provider: Arc::new(|_model, _provider| None),
        credentials: CredentialSnapshot::new(Vec::new()),
        secrets: LiveSecrets {
            lookup: Arc::new(SecretLookup::environment_only()),
            environment: Arc::new(AsyncMutex::new(environment)),
        },
        vertex_by_deployment_key: BTreeMap::new(),
        default_vertex_config: None,
    })
}

pub(super) struct FakeInfo {
    pub(super) api_base: Option<String>,
    pub(super) headers: Headers,
    pub(super) seen_key: Mutex<Option<String>>,
}

impl FakeInfo {
    pub(super) fn new(api_base: Option<&str>, headers: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            api_base: api_base.map(str::to_owned),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            seen_key: Mutex::new(None),
        })
    }

    pub(super) fn seen_key(&self) -> Option<String> {
        self.seen_key.lock().unwrap().clone()
    }
}

impl ProviderInfo for Arc<FakeInfo> {
    fn get_api_base(&self) -> Option<String> {
        self.api_base.clone()
    }

    fn validate_environment(&self, api_key: Option<&SecretString>) -> Headers {
        *self.seen_key.lock().unwrap() = api_key.map(|key| key.expose_secret().to_owned());
        self.headers.clone()
    }
}

pub(super) struct FakeProviders {
    pub(super) info: Option<Arc<FakeInfo>>,
    pub(super) unknown: bool,
}

impl FakeProviders {
    pub(super) fn known(info: Option<Arc<FakeInfo>>) -> Self {
        Self {
            info,
            unknown: false,
        }
    }

    pub(super) fn unknown() -> Self {
        Self {
            info: None,
            unknown: true,
        }
    }
}

impl ProviderInfoLookup for FakeProviders {
    fn provider_info(
        &self,
        provider: &str,
    ) -> Result<Option<Box<dyn ProviderInfo + '_>>, UnknownProvider> {
        if self.unknown {
            return Err(UnknownProvider {
                provider: provider.to_owned(),
            });
        }
        let Some(info) = self.info.as_ref() else {
            return Ok(None);
        };
        let boxed: Box<dyn ProviderInfo + '_> = Box::new(Arc::clone(info));
        Ok(Some(boxed))
    }
}

pub(super) struct RouteCall {
    pub(super) params: PassThroughRouteParams,
    pub(super) method: String,
    pub(super) auth_user: Option<String>,
    pub(super) body: String,
}

pub(super) struct RecordingRoutes {
    pub(super) calls: Mutex<Vec<RouteCall>>,
    pub(super) status: StatusCode,
    pub(super) body: &'static str,
}

impl RecordingRoutes {
    pub(super) fn answering(status: StatusCode, body: &'static str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            status,
            body,
        }
    }

    pub(super) fn take(&self) -> Vec<RouteCall> {
        take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl PassThroughRoutes for RecordingRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let method = call.request.method().as_str().to_owned();
        let auth_user = serde_json::to_value(call.auth)
            .unwrap()
            .get("user_id")
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let body = read_body(call.request).await;
        self.calls.lock().unwrap().push(RouteCall {
            params,
            method,
            auth_user,
            body,
        });
        let mut response = Response::new(Body::from(self.body));
        *response.status_mut() = self.status;
        Ok(response)
    }
}

pub(super) struct RecordingRouter {
    pub(super) reply: Mutex<Option<Result<RouterPassthroughReply, RouterPassthroughError>>>,
    pub(super) calls: Mutex<Vec<RouterPassthroughCall>>,
}

impl RecordingRouter {
    pub(super) fn replying(reply: Result<RouterPassthroughReply, RouterPassthroughError>) -> Self {
        Self {
            reply: Mutex::new(Some(reply)),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn take_calls(&self) -> Vec<RouterPassthroughCall> {
        take(&mut *self.calls.lock().unwrap())
    }
}

#[async_trait]
impl RouterPassthrough for RecordingRouter {
    async fn passthrough_route(
        &self,
        call: RouterPassthroughCall,
    ) -> Result<RouterPassthroughReply, RouterPassthroughError> {
        self.calls.lock().unwrap().push(call);
        self.reply
            .lock()
            .unwrap()
            .take()
            .expect("one scripted reply")
    }
}

pub(super) struct RecordingKeepalive {
    pub(super) seen: Mutex<Vec<(Option<f64>, HeaderMap)>>,
}

impl RecordingKeepalive {
    pub(super) fn new() -> Self {
        Self {
            seen: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn take(&self) -> Vec<(Option<f64>, HeaderMap)> {
        take(&mut *self.seen.lock().unwrap())
    }
}

impl SseKeepalive for RecordingKeepalive {
    fn wrap(
        &self,
        stream: SseByteStream,
        ping_interval_seconds: Option<f64>,
        upstream_headers: &HeaderMap,
    ) -> SseByteStream {
        self.seen
            .lock()
            .unwrap()
            .push((ping_interval_seconds, upstream_headers.clone()));
        stream
    }
}

pub(super) struct DropFlag(pub(super) Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

pub(super) fn flagged_chunks(
    flag: Arc<AtomicBool>,
    items: Vec<Result<Vec<u8>, HttpError>>,
) -> SseByteStream {
    Box::pin(stream! {
        let _guard = DropFlag(Arc::clone(&flag));
        let mut source = stream_iter(items);
        while let Some(item) = source.next().await {
            yield item;
        }
    })
}
