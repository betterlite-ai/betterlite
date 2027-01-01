mod generation;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::TlsPolicy;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoCallArgs;
use betterlite_core::api::video_selection::{VideoConfigTag, get_provider_video_config};
use betterlite_core::api::videos_http_transport::client::ClientError;
use betterlite_core::operation::video_content::Direct;
use betterlite_core::operation::video_generation::Job;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_http::url_policy::origin::assert_same_origin;
use betterlite_logging::logging_pre_post::env::PrePostEnv;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::openai_video_identifiers::ids::decode_video_id_with_provider;
use betterlite_openai::videos::VideoOptions;
use betterlite_vertex::studio_veo_operation::download::{
    ContentLookup, content_request, download_content,
};
use betterlite_vertex::studio_veo_operation::error::StudioVeoOperationError;
use betterlite_vertex::studio_veo_operation::unsupported::UnsupportedOperation;
use secrecy::SecretString;
use serde::Deserialize;

use self::generation::Creation;
use super::log::AttemptLog;
use crate::state::ServerState;

pub(crate) trait Session: Direct {
    fn prepare_generation(&self, fields: VideoOptions) -> Result<Prepared<'_>, VideoRouterError>;
}

pub(crate) struct Prepared<'call> {
    pub(crate) input: Creation,
    pub(crate) logging: AttemptLog<'call>,
    pub(crate) env: PrePostEnv<'call>,
}

pub(crate) struct Providers {
    pub(crate) state: Arc<ServerState>,
    pub(crate) other: Arc<dyn Session>,
    pub(crate) pool: Arc<ClientPool>,
}

#[derive(Deserialize)]
struct Lookup {
    api_key: Option<SecretString>,
    api_base: Option<String>,
    video_id: String,
    ssl_verify: Option<bool>,
    extra_headers: Option<BTreeMap<String, String>>,
}

fn studio(fields: &VideoOptions) -> bool {
    let model = fields.get("model").and_then(JsonValue::as_str);
    let provider = fields
        .get("custom_llm_provider")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let video = fields.get("video_id")?.as_str()?;
            decode_video_id_with_provider(video).custom_llm_provider
        })
        .or_else(|| model?.split_once('/').map(|(prefix, _)| prefix.to_owned()));
    let Some(id) = provider.and_then(|name| name.parse::<ProviderId>().ok()) else {
        return false;
    };
    matches!(
        get_provider_video_config(model, id),
        Ok(Some(VideoConfigTag::Gemini))
    )
}

pub(super) fn client(
    state: &ServerState,
    pool: &ClientPool,
    verify: Option<bool>,
) -> Result<ProxiedClient, ClientError> {
    let base = &state.shared.http;
    let Some(verification) = verify else {
        return Ok(base.clone());
    };
    // Startup pools by TLS policy. For duplicate deployment IDs only the last policy survives.
    let mut seen = BTreeSet::new();
    let configured = state
        .executor
        .deployments
        .iter()
        .zip(&state.config.model_list)
        .rev();
    for (row, entry) in configured {
        if !seen.insert(&row.model_id) {
            continue;
        }
        if entry.litellm_params.ssl_verify == verify
            && let Some(pooled) = base.deployments.get(&row.model_id)
        {
            let mut selected = base.clone();
            selected.client.clone_from(&pooled.client);
            return Ok(selected);
        }
    }
    // A reloaded catalog can request a policy that was absent at startup.
    let tls = TlsPolicy::resolve(&state.config, &state.shared.environment, Some(verification))?;
    let mut selected = pool.client(&tls, &base.policy)?;
    selected.tracker.clone_from(&base.tracker);
    selected.network_mock = base.network_mock;
    Ok(selected)
}

#[async_trait]
impl Direct for Providers {
    async fn content(&self, fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        if !studio(&fields) {
            return self.other.content(fields).await;
        }
        let (id, base, headers, selected) = self.lookup(fields)?;
        let lookup = ContentLookup {
            video_id: &id,
            api_base: &base,
            headers: &headers,
            deadline: self.state.shared.http.limits.read_timeout,
        };
        let mut request = content_request(&lookup, &self.state.shared.http)
            .await
            .map_err(|error| self.operation_error(&error))?;
        // The operation may point to a signed CDN URL outside the Studio credential scope.
        if assert_same_origin(request.url.as_str(), &base).is_err() {
            request.headers.clear();
        }
        download_content(request, &selected)
            .await
            .map_err(|error| self.operation_error(&error))
    }

    async fn remix(&self, fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        if studio(&fields) {
            return Err(self.operation_error(&StudioVeoOperationError::from(
                UnsupportedOperation::RemixRequest,
            )));
        }
        self.other.remix(fields).await
    }

    async fn call(&self, job: Job, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        let mock = matches!(job, Job::Generation)
            && args
                .fields
                .get("mock_response")
                .is_some_and(|value| !value.is_null());
        if mock || !studio(&args.fields) {
            return self.other.call(job, args).await;
        }
        match job {
            Job::Generation => self.create(args).await,
            Job::List => Err(self.operation_error(&StudioVeoOperationError::from(
                UnsupportedOperation::ListRequest,
            ))),
            Job::Status => self.poll(args.fields).await,
        }
    }
}
