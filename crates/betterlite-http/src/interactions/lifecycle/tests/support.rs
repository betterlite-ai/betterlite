use std::net::SocketAddr;
use std::str::{Utf8Error, from_utf8};
use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::tls::Verification;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::identity::provider_id::ProviderId;
use reqwest::blocking::Client as BlockingClient;
use secrecy::{ExposeSecret as _, SecretString};

use crate::interactions::base::access::{AccessFuture, InteractionAccess, ProviderAccess};
use crate::interactions::base::clients::HttpClients;
use crate::interactions::base::tests::support as base;
use crate::interactions::base::{
    ErrorClasses, Logging, Params, PreparedRequest, RequestHeaders, ResponseHeaders,
    UpstreamResponse,
};
use crate::interactions::get::{EnvironmentRequest, InteractionIdRequest};
use crate::interactions::lifecycle::{
    InteractionLifecycleConfig, InteractionsHttpHandler, LifecycleRequest,
};

#[derive(Debug, thiserror::Error)]
pub(super) enum FixtureError {
    #[error("refused with status {0}")]
    Refused(u16),
    #[error("the body is not text")]
    Body(#[source] Utf8Error),
    #[error("access refused")]
    Access,
}

#[derive(Clone, Debug)]
pub(super) struct SeenKey {
    pub(super) api_key: Option<String>,
    pub(super) litellm_params: Params,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct SeenAccess {
    pub(super) target: &'static str,
    pub(super) token: Option<String>,
    pub(super) project: Option<String>,
}

#[derive(Default)]
pub(super) struct Fixture {
    pub(super) calls: Mutex<Vec<String>>,
    pub(super) headers: RequestHeaders,
    pub(super) delete_data: Params,
    pub(super) cancel_data: Params,
    pub(super) fail_transform_status: Option<u16>,
    pub(super) seen_environments: Mutex<Vec<SeenKey>>,
    pub(super) seen_requests: Mutex<Vec<SeenKey>>,
    pub(super) access_answer: Option<ProviderAccess>,
    pub(super) fail_access: bool,
    pub(super) seen_accesses: Mutex<Vec<SeenAccess>>,
}

impl Fixture {
    // the base a test names one field on, since a struct update over Default::default() is banned
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn note_access(&self, target: &'static str, access: Option<&ProviderAccess>) {
        if let Ok(mut seen) = self.seen_accesses.lock() {
            seen.push(SeenAccess {
                target,
                token: access.map(|found| found.token.expose_secret().to_owned()),
                project: access.map(|found| found.project.clone()),
            });
        }
    }

    pub(super) fn seen_accesses(&self) -> Vec<SeenAccess> {
        match self.seen_accesses.lock() {
            Ok(seen) => seen.clone(),
            Err(_poisoned) => Vec::new(),
        }
    }

    fn answer_access(&self) -> Result<Option<ProviderAccess>, FixtureError> {
        if self.fail_access {
            return Err(FixtureError::Access);
        }
        Ok(self.access_answer.clone())
    }

    fn record(&self, call: String) {
        if let Ok(mut calls) = self.calls.lock() {
            calls.push(call);
        }
    }

    pub(super) fn calls(&self) -> Vec<String> {
        match self.calls.lock() {
            Ok(calls) => calls.clone(),
            Err(_poisoned) => Vec::new(),
        }
    }

    fn observe(
        target: &Mutex<Vec<SeenKey>>,
        api_key: Option<&SecretString>,
        params: Option<&Params>,
    ) {
        if let Ok(mut seen) = target.lock() {
            seen.push(SeenKey {
                api_key: api_key.map(|key| key.expose_secret().to_owned()),
                litellm_params: params.cloned().unwrap_or_default(),
            });
        }
    }

    pub(super) fn environments(&self) -> Vec<SeenKey> {
        match self.seen_environments.lock() {
            Ok(seen) => seen.clone(),
            Err(_poisoned) => Vec::new(),
        }
    }

    pub(super) fn requests(&self) -> Vec<SeenKey> {
        match self.seen_requests.lock() {
            Ok(seen) => seen.clone(),
            Err(_poisoned) => Vec::new(),
        }
    }

    fn record_request(&self, tag: &'static str, request: &InteractionIdRequest<'_>) {
        self.record(format!(
            "{tag}_request|{}|{}|{}",
            request.interaction_id,
            request.headers.len(),
            request.litellm_params.len()
        ));
        Self::observe(
            &self.seen_requests,
            request.api_key,
            Some(request.litellm_params),
        );
        self.note_access(tag, request.access);
    }

    fn prepared(
        request: &InteractionIdRequest<'_>,
        params: &Params,
        suffix: &str,
    ) -> PreparedRequest {
        let url = request.access.map_or_else(
            || {
                format!(
                    "{}/v1beta/interactions/{}{suffix}",
                    request.api_base, request.interaction_id
                )
            },
            |found| {
                format!(
                    "{}/projects/{}/interactions/{}{suffix}",
                    request.api_base, found.project, request.interaction_id
                )
            },
        );
        PreparedRequest {
            url,
            params: params.clone(),
        }
    }

    fn respond(
        &self,
        tag: &str,
        response: &UpstreamResponse,
        logging: &Logging,
        interaction_id: Option<&str>,
    ) -> Result<String, FixtureError> {
        let input = logging
            .pre_call
            .as_ref()
            .map_or_else(String::new, |call| call.input.clone());
        let request_id = response
            .headers
            .get("x-request-id")
            .map_or("-", String::as_str);
        let named = interaction_id.map_or_else(String::new, |id| format!("|{id}"));
        self.record(format!(
            "{tag}_response|{}|{input}{named}|{request_id}",
            response.status_code
        ));
        if self.fail_transform_status == Some(response.status_code) {
            return Err(FixtureError::Refused(response.status_code));
        }
        from_utf8(&response.body)
            .map(str::to_owned)
            .map_err(FixtureError::Body)
    }
}

impl ErrorClasses for Fixture {
    type Error = FixtureError;

    fn get_error_class(
        &self,
        message: &str,
        status_code: u16,
        headers: &ResponseHeaders,
    ) -> FixtureError {
        let retry_after = headers.get("retry-after").map_or("-", String::as_str);
        self.record(format!("error|{status_code}|{message}|{retry_after}"));
        FixtureError::Refused(status_code)
    }
}

impl InteractionAccess for Fixture {
    fn access<'call>(
        &'call self,
        litellm_params: &'call Params,
    ) -> AccessFuture<'call, FixtureError> {
        self.record(format!("access|{}", litellm_params.len()));
        Box::pin(async move { self.answer_access() })
    }

    fn access_blocking(
        &self,
        litellm_params: &Params,
    ) -> Result<Option<ProviderAccess>, FixtureError> {
        self.record(format!("access_blocking|{}", litellm_params.len()));
        self.answer_access()
    }
}

impl InteractionLifecycleConfig for Fixture {
    type DeleteOutput = String;

    type CancelOutput = String;

    fn validate_environment(
        &self,
        request: &EnvironmentRequest<'_>,
    ) -> Result<RequestHeaders, FixtureError> {
        self.record(format!(
            "environment|{}|{}|{}",
            request.model,
            request.headers.len(),
            request.litellm_params.map_or(0, Params::len)
        ));
        Self::observe(
            &self.seen_environments,
            request.api_key,
            request.litellm_params,
        );
        self.note_access("environment", request.access);
        let mut headers = self.headers.clone();
        if let Some(api_key) = request.api_key {
            headers.insert("x-goog-api-key".to_owned(), api_key.clone());
        }
        if let Some(access) = request.access {
            headers.insert(
                "authorization".to_owned(),
                SecretString::from(format!("Bearer {}", access.token.expose_secret())),
            );
        }
        Ok(headers)
    }

    fn transform_delete_request(
        &self,
        request: &InteractionIdRequest<'_>,
    ) -> Result<PreparedRequest, FixtureError> {
        self.record_request("delete", request);
        Ok(Self::prepared(request, &self.delete_data, ""))
    }

    fn transform_delete_response(
        &self,
        response: &UpstreamResponse,
        logging: &mut Logging,
        interaction_id: &str,
    ) -> Result<String, FixtureError> {
        self.respond("delete", response, logging, Some(interaction_id))
    }

    fn transform_cancel_request(
        &self,
        request: &InteractionIdRequest<'_>,
    ) -> Result<PreparedRequest, FixtureError> {
        self.record_request("cancel", request);
        Ok(Self::prepared(request, &self.cancel_data, ":cancel"))
    }

    fn transform_cancel_response(
        &self,
        response: &UpstreamResponse,
        logging: &mut Logging,
    ) -> Result<String, FixtureError> {
        self.respond("cancel", response, logging, None)
    }
}

pub(super) struct Call {
    pub(super) params: Params,
    pub(super) provider: ProviderId,
    pub(super) extra_headers: RequestHeaders,
    pub(super) timeout: Option<Duration>,
    pub(super) request_timeout: Duration,
    pub(super) api_key: Option<SecretString>,
}

impl Call {
    pub(super) fn new(address: SocketAddr) -> Self {
        let mut params = Params::new();
        params.insert(
            "api_base".to_owned(),
            JsonValue::Text(format!("http://{address}")),
        );
        Self {
            params,
            provider: ProviderId::Gemini,
            extra_headers: RequestHeaders::new(),
            timeout: None,
            request_timeout: Duration::from_secs(600),
            api_key: None,
        }
    }

    pub(super) fn request(&self) -> LifecycleRequest<'_> {
        LifecycleRequest {
            interaction_id: "int_1",
            litellm_params: &self.params,
            api_key: self.api_key.as_ref(),
            provider: self.provider,
            extra_headers: self.extra_headers.clone(),
            timeout: self.timeout,
            request_timeout: self.request_timeout,
        }
    }
}

pub(super) fn clients() -> HttpClients {
    HttpClients::new(
        base::policy(Verification::Enabled, None),
        base::proxy_policy(&[]),
    )
}

pub(super) fn build_handler<ClientType>(
    fixture: &Fixture,
    supplied: Option<ClientType>,
) -> InteractionsHttpHandler<'_, Fixture, ClientType> {
    InteractionsHttpHandler {
        config: fixture,
        clients: clients(),
        logging: Logging::default(),
        supplied,
    }
}

pub(super) fn sync_handler(
    fixture: &Fixture,
) -> InteractionsHttpHandler<'_, Fixture, BlockingClient> {
    build_handler(fixture, None)
}

pub(super) fn async_handler(
    fixture: &Fixture,
) -> InteractionsHttpHandler<'_, Fixture, reqwest::Client> {
    build_handler(fixture, None)
}

pub(super) fn caller_headers(entries: &[(&str, &str)]) -> RequestHeaders {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), SecretString::from(*value)))
        .collect()
}

pub(super) fn api_key_header() -> RequestHeaders {
    caller_headers(&[("x-goog-api-key", "key-1")])
}

pub(super) fn assert_typed_key_isolated(fixture: &Fixture, logging: &Logging) {
    let environments = fixture.environments();
    let [environment] = environments.as_slice() else {
        panic!("expected one environment observation, got {environments:?}");
    };
    assert_eq!(environment.api_key.as_deref(), Some("typed-secret"));
    let requests = fixture.requests();
    let [request] = requests.as_slice() else {
        panic!("expected one request observation, got {requests:?}");
    };
    assert_eq!(request.api_key.as_deref(), Some("typed-secret"));
    for seen in [environment, request] {
        assert_eq!(seen.litellm_params.len(), 1_usize);
        assert!(!seen.litellm_params.contains_key("api_key"));
        assert!(
            !serde_json::to_string(&seen.litellm_params)
                .unwrap()
                .contains("typed-secret")
        );
    }
    assert!(
        !serde_json::to_string(&logging.model_call_details)
            .unwrap()
            .contains("typed-secret")
    );
    let recorded = logging.pre_call.as_ref().unwrap();
    assert_eq!(recorded.api_key.expose_secret(), "");
    assert_eq!(
        recorded.headers["x-goog-api-key"].expose_secret(),
        "typed-secret"
    );
}
