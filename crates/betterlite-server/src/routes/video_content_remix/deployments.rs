use std::mem;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_core::dispatch::video_content::has_api_key_or_base;
use betterlite_core::operation::video_content::Direct;
use betterlite_core::operation::video_generation::Job;
use betterlite_error::error::{ErrorClass, ErrorContext, details::ApiDetails};
use betterlite_openai::videos::VideoOptions;
use betterlite_router::cooldown_state::filter::all_blocked;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_credentials::selection::{
    deployment_by_id, deployment_usable_by_team, is_deployment_blocked,
};
use betterlite_router::deployment_identity::spec::DeploymentSpec;

use super::sdk::rejected;
use crate::proxy_router::router::ProxyRouter;

pub(super) struct DeploymentCalls {
    pub(super) router: Arc<ProxyRouter>,
    pub(super) direct: Arc<dyn Direct>,
    pub(super) team: Option<String>,
}

impl VideoRouteView for DeploymentCalls {
    fn is_recognized_model(&self, model: &str) -> bool {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        self.router
            .catalog_queries(&snapshot, &indexes)
            .is_recognized_model(model)
    }
    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        let snapshot = self.router.catalog_snapshot();
        let indexes = self.router.indexes_snapshot();
        self.router
            .catalog_queries(&snapshot, &indexes)
            .map_team_model(Some(model), team_id)
            .inspect_err(|error| tracing::warn!(%error,"video team model lookup failed"))
            .ok()
            .flatten()
    }
    fn team_public_model_names_has(&self, model: &str) -> bool {
        self.router
            .catalog_snapshot()
            .team_public_model_names()
            .contains(model)
    }
    fn model_names_has(&self, model: &str) -> bool {
        self.router.catalog_snapshot().model_names.contains(model)
    }
    fn pass_through_all_models(&self) -> bool {
        false
    }
    fn has_default_or_pattern(&self) -> bool {
        self.router
            .catalog_snapshot()
            .model_names
            .iter()
            .any(|name| name.contains('*'))
    }
    fn deployment_names_has(&self, model: &str) -> bool {
        self.router
            .catalog_snapshot()
            .deployment_names
            .iter()
            .any(|name| name == model)
    }
}

fn paused(model: &str, status: u16) -> VideoRouterError {
    let message = format!("No active deployment for {model}");
    let context = ErrorContext {
        message: message.clone(),
        model: Some(model.to_owned()),
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    VideoRouterError::Mapped {
        class: ErrorClass::Api(Box::new(ApiDetails { context, status })),
        message,
    }
}

impl DeploymentCalls {
    // Return the candidate rows and the status for a fully paused selection.
    fn candidates(
        &self,
        model: &str,
        args: &VideoCallArgs,
    ) -> Result<(Vec<DeploymentSpec>, u16), VideoRouterError> {
        let snapshot = self.router.catalog_snapshot();
        let team = self.team.as_deref();
        let listed = snapshot.model_names.contains(model);
        let upstream = || {
            snapshot
                .models
                .iter()
                .filter(|row| litellm_model(row) == model)
                .cloned()
                .collect::<Vec<_>>()
        };
        // A group name takes precedence over a deployment with the same id.
        if args.specific_deployment {
            return Ok((upstream(), 429));
        }
        if !listed
            && let Some(found) =
                deployment_by_id(&snapshot, model).map_err(|error| rejected(error.to_string()))?
        {
            return Ok((vec![found.deployment], 503));
        }
        let indexes = self.router.indexes_snapshot();
        let group = self
            .router
            .catalog_queries(&snapshot, &indexes)
            .lookup
            .get_model_list(Some(model), team)
            .map_err(|error| rejected(error.to_string()))?;
        if group.is_empty() && !listed {
            return Ok((upstream(), 429));
        }
        // The credential shortcut bypasses the proxy's fully blocked group check.
        let status = if has_api_key_or_base(&args.fields) {
            429
        } else {
            403
        };
        Ok((group, status))
    }

    pub(super) fn fields(
        &self,
        kind: VideoCallKind,
        model: &str,
        args: VideoCallArgs,
    ) -> Result<VideoOptions, VideoRouterError> {
        let (mut rows, status) = self.candidates(model, &args)?;
        rows.retain(|row| deployment_usable_by_team(row, self.team.as_deref()));
        if all_blocked(&rows) {
            return Err(paused(model, status));
        }
        let row = rows
            .into_iter()
            .find(|row| !is_deployment_blocked(row))
            .ok_or_else(|| VideoRouterError::not_found(kind, model))?;
        let mut fields: VideoOptions =
            transcode(&row.litellm_params).map_err(|error| rejected(error.to_string()))?;
        // Only the deployment selects the provider and upstream model.
        let mut overrides = args.fields;
        for key in ["client", "model", "custom_llm_provider"] {
            overrides.remove(key);
        }
        fields.extend(overrides);
        if fields
            .get("custom_llm_provider")
            .and_then(JsonValue::as_str)
            .is_none_or(str::is_empty)
        {
            let provider = litellm_model(&row)
                .split_once('/')
                .map_or("openai", |(name, _)| name);
            fields.insert("custom_llm_provider".to_owned(), JsonValue::from(provider));
        }
        Ok(fields)
    }

    // the deployment's fields for a JSON call; the create route's upload rides along unchanged
    async fn json(&self, job: Job, model: &str, mut args: VideoCallArgs) -> Answer {
        let uploads = mem::take(&mut args.uploads);
        let fields = self.fields(job.kind(), model, args)?;
        let call = VideoCallArgs {
            fields,
            uploads,
            specific_deployment: false,
        };
        self.direct.call(job, call).await.map(VideoReply::Json)
    }
}

type Answer = Result<VideoReply, VideoRouterError>;

#[async_trait]
impl VideoRouterCalls for DeploymentCalls {
    async fn avideo_content(&self, model: &str, args: VideoCallArgs) -> Answer {
        let fields = self.fields(VideoCallKind::Content, model, args)?;
        self.direct.content(fields).await.map(VideoReply::Bytes)
    }
    async fn avideo_remix(&self, model: &str, args: VideoCallArgs) -> Answer {
        let fields = self.fields(VideoCallKind::Remix, model, args)?;
        self.direct.remix(fields).await.map(VideoReply::Json)
    }
    async fn avideo_generation(&self, model: &str, args: VideoCallArgs) -> Answer {
        self.json(Job::Generation, model, args).await
    }
    async fn avideo_list(&self, model: &str, args: VideoCallArgs) -> Answer {
        self.json(Job::List, model, args).await
    }
    async fn avideo_status(&self, model: &str, args: VideoCallArgs) -> Answer {
        self.json(Job::Status, model, args).await
    }
    async fn avideo_create_character(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(
            VideoCallKind::CreateCharacter,
            model,
        ))
    }
    async fn avideo_get_character(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(
            VideoCallKind::GetCharacter,
            model,
        ))
    }
    async fn avideo_edit(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(VideoCallKind::Edit, model))
    }
    async fn avideo_extension(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(VideoCallKind::Extension, model))
    }
}
