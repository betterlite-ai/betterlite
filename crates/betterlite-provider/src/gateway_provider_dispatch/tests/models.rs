use std::error::Error as _;
use std::sync::{Mutex, PoisonError};
use tokio::runtime::Builder;

use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::vercel_ai_gateway::models_error::ModelsError as VercelModelsError;
use rstest::rstest;

use crate::gateway_provider_dispatch::models::{
    ModelsCatalog, ModelsError, ModelsRequest, ModelsResponse, ModelsTransport, get_models, resolve,
};

use super::support::Fixture;

#[derive(Clone, Debug, thiserror::Error)]
#[error("{message}")]
struct TransportFailure {
    message: String,
}

#[derive(Debug)]
struct Transport {
    requests: Mutex<Vec<ModelsRequest>>,
    reply: Result<ModelsResponse, TransportFailure>,
}

impl Transport {
    fn replying(status: u16, body: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            reply: Ok(ModelsResponse {
                status,
                body: body.as_bytes().to_vec(),
                headers: Headers::default(),
            }),
        }
    }

    fn failing(message: &str) -> Self {
        Self {
            requests: Mutex::new(Vec::new()),
            reply: Err(TransportFailure {
                message: String::from(message),
            }),
        }
    }

    fn requests(&self) -> Vec<ModelsRequest> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn only_url(&self) -> String {
        let mut requests = self.requests();
        assert_eq!(requests.len(), 1, "the listing makes one request");
        requests.remove(0).url
    }
}

impl ModelsTransport for Transport {
    type Error = TransportFailure;

    fn get(&self, request: &ModelsRequest) -> Result<ModelsResponse, Self::Error> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        self.reply.clone()
    }
}

fn listing(
    transport: &Transport,
    catalog: ModelsCatalog,
    base: Option<&str>,
    fixture: &Fixture,
) -> Result<Vec<String>, ModelsError<TransportFailure>> {
    let runtime = Builder::new_current_thread().build().unwrap();
    let request = runtime.block_on(resolve(catalog, base, &fixture.secrets))?;
    get_models(transport, catalog, &request)
}

#[test]
fn the_listing_reads_the_ids_of_a_successful_reply() {
    let transport = Transport::replying(
        200,
        r#"{"data":[{"id":"openai/gpt-4o"},{"id":"anthropic/claude"}]}"#,
    );
    let fixture = Fixture::new();
    let ids = listing(
        &transport,
        ModelsCatalog::Vercel,
        Some("http://passed"),
        &fixture,
    )
    .expect("the listing answers");
    assert_eq!(
        ids,
        vec![
            String::from("openai/gpt-4o"),
            String::from("anthropic/claude")
        ]
    );
}

#[test]
fn the_url_appends_models_to_the_resolved_base_without_trimming() {
    let fixture = Fixture::new();
    let transport = Transport::replying(200, r#"{"data":[]}"#);
    listing(
        &transport,
        ModelsCatalog::Vercel,
        Some("http://passed"),
        &fixture,
    )
    .expect("the listing answers");
    assert_eq!(transport.only_url(), "http://passed/models");

    let slashed = Transport::replying(200, r#"{"data":[]}"#);
    listing(
        &slashed,
        ModelsCatalog::Vercel,
        Some("http://passed/"),
        &fixture,
    )
    .expect("the listing answers");
    assert_eq!(
        slashed.only_url(),
        "http://passed//models",
        "LiteLLM appends without trimming the passed base"
    );
}

#[test]
fn the_url_falls_from_the_passed_base_to_the_environment_to_the_default() {
    let mut fixture = Fixture::new();
    fixture.set("VERCEL_AI_GATEWAY_API_BASE", "http://env");
    let transport = Transport::replying(200, r#"{"data":[]}"#);
    listing(&transport, ModelsCatalog::Vercel, None, &fixture).expect("the listing answers");
    assert_eq!(transport.only_url(), "http://env/models");

    let empty = Transport::replying(200, r#"{"data":[]}"#);
    listing(&empty, ModelsCatalog::Vercel, Some(""), &fixture).expect("the listing answers");
    assert_eq!(
        empty.only_url(),
        "http://env/models",
        "an empty base falls through"
    );

    fixture.set("VERCEL_AI_GATEWAY_API_BASE", "");
    let default = Transport::replying(200, r#"{"data":[]}"#);
    listing(&default, ModelsCatalog::Vercel, None, &fixture).expect("the listing answers");
    assert_eq!(default.only_url(), "https://ai-gateway.vercel.sh/v1/models");
}

#[test]
fn a_configured_key_changes_nothing_in_the_request() {
    let fixture = Fixture::new();
    let mut keyed = Fixture::new();
    keyed.set("VERCEL_AI_GATEWAY_API_KEY", "sk-vercel");
    keyed.set("VERCEL_OIDC_TOKEN", "oidc");
    let plain_transport = Transport::replying(200, r#"{"data":[]}"#);
    let keyed_transport = Transport::replying(200, r#"{"data":[]}"#);
    listing(&plain_transport, ModelsCatalog::Vercel, None, &fixture).expect("the listing answers");
    listing(&keyed_transport, ModelsCatalog::Vercel, None, &keyed).expect("the listing answers");
    assert_eq!(
        plain_transport.requests(),
        keyed_transport.requests(),
        "the listing sends no Authorization header"
    );
}

#[rstest]
#[case::server(500, "boom")]
#[case::unauthorized(401, "no key")]
fn a_non_success_status_is_the_reply_error(#[case] status: u16, #[case] text: &str) {
    let fixture = Fixture::new();
    let transport = Transport::replying(status, text);
    let error = listing(&transport, ModelsCatalog::Vercel, None, &fixture)
        .expect_err("the listing refuses a non-200 reply");
    let ModelsError::Reply(VercelModelsError::Status {
        code,
        text: reply_text,
    }) = &error
    else {
        panic!("the reply error carries the status");
    };
    assert_eq!(*code, status);
    assert_eq!(reply_text, text);
    assert_eq!(error.to_string(), format!("Failed to get models: {text}"));
}

#[test]
fn a_body_that_is_not_a_model_list_is_the_shape_error() {
    let fixture = Fixture::new();
    let transport = Transport::replying(200, "not json");
    let error = listing(&transport, ModelsCatalog::Vercel, None, &fixture)
        .expect_err("the listing refuses an unreadable reply");
    assert!(matches!(
        error,
        ModelsError::Reply(VercelModelsError::Shape(_))
    ));
}

#[test]
fn a_transport_failure_names_the_underlying_message() {
    let fixture = Fixture::new();
    let transport = Transport::failing("connection refused");
    let error = listing(&transport, ModelsCatalog::Vercel, None, &fixture)
        .expect_err("the listing surfaces the transport error");
    let source = error.source().expect("the transport error is kept");
    assert_eq!(source.to_string(), "connection refused");
    assert_eq!(
        error.to_string(),
        "the models request failed: connection refused"
    );
}

#[test]
fn edenai_models_uses_public_listing_and_prefixes_ids() {
    let mut fixture = Fixture::new();
    fixture.set("EDENAI_API_BASE", "https://eden/v3");
    fixture.set("EDENAI_API_KEY", "unused");
    let transport = Transport::replying(200, r#"{"data":[{"id":"openai/gpt-4o"}]}"#);
    assert_eq!(
        listing(&transport, ModelsCatalog::EdenAi, None, &fixture).unwrap(),
        ["edenai/openai/gpt-4o"]
    );
    assert_eq!(transport.only_url(), "https://eden/v3/models");
    let mut failed = Transport::replying(429, "slow down");
    failed
        .reply
        .as_mut()
        .unwrap()
        .headers
        .insert("Retry-After".to_owned(), "3".to_owned());
    let Err(ModelsError::Eden(error)) = listing(
        &failed,
        ModelsCatalog::EdenAi,
        Some("https://other"),
        &fixture,
    ) else {
        panic!("expected Eden status");
    };
    assert_eq!(failed.only_url(), "https://other/models");
    assert_eq!(error.status_code, 429);
    assert_eq!(error.message, "slow down");
    assert_eq!(error.headers["Retry-After"], "3");
}
