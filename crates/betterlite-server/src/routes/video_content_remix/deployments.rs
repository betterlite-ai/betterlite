use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_core::operation::video_content::Direct;
use betterlite_openai::videos::VideoOptions;
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::deployment_credentials::selection::{
    credential_deployment, deployment_usable_by_team, is_deployment_blocked,
};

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
        self.router
            .catalog_queries(&snapshot)
            .is_recognized_model(model)
    }
    fn map_team_model(&self, model: &str, team: &str) -> Option<String> {
        let snapshot = self.router.catalog_snapshot();
        self.router
            .catalog_queries(&snapshot)
            .map_team_model(Some(model), team)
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

impl DeploymentCalls {
    fn fields(
        &self,
        kind: VideoCallKind,
        model: &str,
        args: VideoCallArgs,
    ) -> Result<VideoOptions, VideoRouterError> {
        let snapshot = self.router.catalog_snapshot();
        let team = self.team.as_deref();
        let selected = if args.specific_deployment {
            snapshot
                .models
                .iter()
                .find(|row| litellm_model(row) == model && !is_deployment_blocked(row))
                .cloned()
        } else {
            credential_deployment(&snapshot, model, team)
                .map_err(|error| rejected(error.to_string()))?
                .map(|found| found.deployment)
        };
        // A deployment id can name a row outside the caller's team.
        let row = selected
            .as_ref()
            .filter(|row| deployment_usable_by_team(row, team))
            .ok_or_else(|| VideoRouterError::not_found(kind, model))?;
        let params: VideoOptions =
            transcode(&row.litellm_params).map_err(|error| rejected(error.to_string()))?;
        let mut fields = args.fields;
        fields.remove("client");
        let provider = litellm_model(row)
            .split_once('/')
            .map_or("openai", |(name, _)| name);
        fields.insert("custom_llm_provider".to_owned(), JsonValue::from(provider));
        fields.extend(params);
        Ok(fields)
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
    async fn avideo_generation(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(
            VideoCallKind::Generation,
            model,
        ))
    }
    async fn avideo_list(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(VideoCallKind::List, model))
    }
    async fn avideo_status(&self, model: &str, _args: VideoCallArgs) -> Answer {
        Err(VideoRouterError::not_found(VideoCallKind::Status, model))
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
