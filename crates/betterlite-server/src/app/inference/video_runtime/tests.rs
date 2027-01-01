#![cfg(test)]

use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use crate::api::video_content_remix_routes::tests::captured;
use crate::proxy_router::router::ProxyRouter;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use axum::http::{Request, request::Builder};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::{
    encode_character_id, encode_video_id_with_provider,
};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::time::Duration;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::VideoRuntime;
use crate::app::inference::router_calls::router_calls;
use crate::routes::tests::{ServingDatabase, executor_and_shared};
use crate::server::application;
use crate::state::ServerState;

#[derive(Default)]
pub(crate) struct FlagReads(pub(crate) Mutex<Vec<String>>);

impl CustomSecretManager for FlagReads {
    fn secret_manager_name(&self) -> &'static str {
        "flag-reads"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
        optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        let result = self.sync_read_secret(secret_name, optional_params);
        Box::pin(async move { result })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(secret_name.to_owned());
        Ok(match secret_name {
            PTU_COST_ATTRIBUTION_ENV_VAR => Some(SecretString::from("true")),
            _ => None,
        })
    }
}

pub(crate) fn record_secret_reads(state: &ServerState) -> Arc<FlagReads> {
    let recorder = Arc::new(FlagReads::default());
    let manager = Arc::clone(&recorder);
    *state.shared.secrets.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(manager),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
    recorder
}

#[derive(Clone, Copy)]
enum Deployment<'name> {
    OpenAi(&'name str),
    Studio,
}

fn config(base: &str, deployment: Deployment<'_>, defaults: &str) -> Config {
    let (name, model, key, id) = match deployment {
        Deployment::OpenAi(name) => (name, "openai/sora-2", "cinema-key", "fixed"),
        Deployment::Studio => (
            "studio",
            "gemini/veo-3.1-generate-preview",
            "studio-key",
            "studio-1",
        ),
    };
    let source = format!(
        "general_settings: {{master_key: oracle-master{defaults}}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: {name}
    litellm_params: {{model: {model}, api_key: {key}, api_base: '{base}'}}
    model_info: {{id: {id}}}"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

pub(crate) fn video_router(config: &Config) -> ProxyRouter {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    // Like lifespan::router_boot, install full model entries including their provider declarations.
    let providers = &config.sections.provider_resolution.deployments;
    for (row, provider) in parts.entries.iter_mut().zip(providers) {
        if let Some(name) = provider {
            row.litellm_params
                .insert("custom_llm_provider".to_owned(), Json::Text(name.clone()));
        }
    }
    let defaults = &config.sections.deployment_request_params.deployments;
    for (row, params) in parts.entries.iter_mut().zip(defaults) {
        if let Some(body) = &params.extra_body {
            row.litellm_params
                .insert("extra_body".to_owned(), body.clone());
        }
    }
    let azure = &config.sections.azure_credentials;
    for index in &azure.explicit_token_rows {
        let row = &mut parts.entries[*index];
        let credentials = &azure.deployments[*index];
        for (name, value) in [
            ("client_id", &credentials.client_id),
            ("tenant_id", &credentials.tenant_id),
        ] {
            if let Some(text) = value {
                row.litellm_params
                    .insert(name.to_owned(), Json::Text(text.clone()));
            }
        }
        if let Some(token) = &credentials.azure_ad_token {
            row.litellm_params.insert(
                "azure_ad_token".to_owned(),
                Json::Text(token.expose_secret().to_owned()),
            );
        }
    }
    ProxyRouter::build(parts).unwrap()
}

async fn boot(config: &Config) -> (Router, Arc<ServerState>) {
    let (chat, shared) = match ServingDatabase::configured(config, None) {
        Some(database) => executor_and_shared(config, BTreeMap::new(), database),
        None => executor_and_shared(config, BTreeMap::new(), None),
    };
    assert!(shared.router.install(video_router(config)));
    application(config, chat, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap()
}

#[rstest]
#[case::edit(VideoCallKind::Edit, "old", JOB)]
#[case::rotation(VideoCallKind::Extension, "fixed", JOB)]
#[case::character_create(VideoCallKind::CreateCharacter, "old", CHARACTER)]
#[case::character_get(VideoCallKind::GetCharacter, "fixed", CHARACTER)]
#[tokio::test]
async fn shared_view_reload(#[case] kind: VideoCallKind, #[case] id: &str, #[case] body: &str) {
    let answer = reply("200 OK", &[("content-type", "application/json")], body);
    let stale = serve(answer.clone(), Duration::ZERO).unwrap();
    let next = serve(answer, Duration::ZERO).unwrap();
    let original = format!("http://{}", stale.address);
    let mut source = config(&original, Deployment::OpenAi("first"), "");
    let row = source.model_list.first_mut().unwrap();
    row.model_info.id = Some(id.to_owned());
    row.litellm_params.api_key = Some(SecretString::from("old-key"));
    if kind == VideoCallKind::GetCharacter {
        source.sections.provider_resolution.deployments = vec![Some("azure".to_owned())];
    }
    let (app, state) = boot(&source).await;
    let runtime = VideoRuntime::build(&state).unwrap().unwrap();
    assert!(runtime.view.is_recognized_model("first"));
    let base = format!("http://{}", next.address);
    let (_other, replacement) = boot(&config(&base, Deployment::OpenAi("cinema"), "")).await;
    let current = state.shared.router.get().unwrap();
    *current.catalog.write().unwrap() = replacement.shared.router.get().unwrap().catalog_snapshot();
    assert!(!runtime.view.model_names_has("first"));
    assert!(runtime.view.model_names_has("cinema"));
    assert_eq!(
        runtime.resolve_model_name("fixed").unwrap().as_deref(),
        Some("cinema")
    );
    let response = app.oneshot(request(kind)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = captured(next).await.unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer cinema-key")
    );
    assert!(matches!(
        captured(stale).await,
        Err(FixtureError::NoRequest)
    ));
}

const JOB: &str =
    r#"{"id":"video_out","object":"video","status":"queued","model":"sora-2","seconds":"4"}"#;
const CHARACTER: &str = r#"{"id":"char_a","object":"character","created_at":12,"name":"Sky"}"#;

fn upload(path: &str, fields: [(&str, &str); 2], file: (&str, &str, &str)) -> (Builder, Body) {
    let [first, second] = fields.map(|(name, value)| MultipartPart {
        name: name.to_owned(),
        file_name: None,
        content_type: None,
        data: value.as_bytes().to_vec(),
    });
    let (field, filename, mime) = file;
    let media = MultipartPart {
        name: field.to_owned(),
        file_name: Some(filename.to_owned()),
        content_type: Some(mime.to_owned()),
        data: b"cloudy".to_vec(),
    };
    let body = encode("part", &[first, second, media]).unwrap();
    let builder = Request::post(path).header("content-type", "multipart/form-data; boundary=part");
    (builder, Body::from(body))
}

fn request(kind: VideoCallKind) -> Request<Body> {
    let video = encode_video_id_with_provider("video_a", "openai", Some("fixed"));
    let character = encode_character_id("char_a", "openai", Some("fixed"));
    let prompt = [("model", "cinema"), ("prompt", "lighten")];
    let actor = [("name", "Sky"), ("target_model_names", "cinema")];
    let image = ("input_reference", "sky.png", "image/png");
    let clip = ("video", "sky.mp4", "video/mp4");
    let get = |path: &str| (Request::get(path), Body::empty());
    let json = |path: &str, body: String| {
        let post = Request::post(path).header("content-type", "application/json");
        (post, Body::from(body))
    };
    let (builder, body) = match kind {
        VideoCallKind::Generation => upload("/v1/videos", prompt, image),
        VideoCallKind::List => get("/v1/videos?limit=3"),
        VideoCallKind::Status => get(&format!("/v1/videos/{video}")),
        VideoCallKind::Content => get(&format!("/v1/videos/{video}/content")),
        VideoCallKind::Remix => json(
            &format!("/v1/videos/{video}/remix"),
            r#"{"prompt":"rain"}"#.to_owned(),
        ),
        VideoCallKind::CreateCharacter => upload("/v1/videos/characters", actor, clip),
        VideoCallKind::GetCharacter => get(&format!("/v1/videos/characters/{character}")),
        VideoCallKind::Edit => upload("/v1/videos/edits", prompt, clip),
        VideoCallKind::Extension => json(
            "/v1/videos/extensions",
            format!(r#"{{"prompt":"rain","video":{{"id":"{video}"}},"seconds":"5"}}"#),
        ),
    };
    builder
        .header("authorization", "Bearer oracle-master")
        .body(body)
        .unwrap()
}

fn check_counts(state: &Arc<ServerState>, successes: u64) {
    let calls = router_calls(state).unwrap();
    let counters = calls.completion.counters.lock().unwrap();
    let count = counters.get("openai/sora-2").unwrap();
    assert_eq!((count.total, count.success), (1, successes));
}

#[path = "tests/runtime_assembly/tests.rs"]
mod runtime_assembly;

#[path = "tests/router_failure/tests.rs"]
mod router_failure;

#[path = "tests/studio_tls/tests.rs"]
mod studio_tls;

#[path = "tests/studio_artifact/tests.rs"]
mod studio_artifact;

#[path = "tests/all_video_entries/tests.rs"]
mod all_video_entries;
