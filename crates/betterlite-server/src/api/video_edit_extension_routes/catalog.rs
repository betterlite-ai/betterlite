use super::sdk::Session;
use crate::proxy_router::router::ProxyRouter;
use crate::routing::simple_shuffle::pick_deployment;
use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::route::VideoRouteView;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_core::operation::video_edit::{Job, invalid};
use betterlite_openai::chat::deployment::{ChatDeployment, Provider};
use std::sync::Arc;

pub(super) struct Catalog(pub(super) Arc<ProxyRouter>);

impl VideoRouteView for Catalog {
    fn is_recognized_model(&self, model: &str) -> bool {
        self.0
            .catalog_queries(&self.0.catalog_snapshot(), &self.0.indexes_snapshot())
            .is_recognized_model(model)
    }
    fn map_team_model(&self, model: &str, team_id: &str) -> Option<String> {
        self.0
            .catalog_queries(&self.0.catalog_snapshot(), &self.0.indexes_snapshot())
            .map_team_model(Some(model), team_id)
            .ok()
            .flatten()
    }
    fn team_public_model_names_has(&self, model: &str) -> bool {
        self.0
            .catalog_snapshot()
            .team_public_model_names()
            .contains(model)
    }
    fn model_names_has(&self, model: &str) -> bool {
        self.0.catalog_snapshot().model_names.contains(model)
    }
    fn pass_through_all_models(&self) -> bool {
        false
    }
    fn has_default_or_pattern(&self) -> bool {
        self.0
            .catalog_snapshot()
            .model_names
            .iter()
            .any(|name| name.contains('*'))
    }
    fn deployment_names_has(&self, model: &str) -> bool {
        self.0
            .catalog_snapshot()
            .deployment_names
            .iter()
            .any(|name| name == model)
    }
}

fn deployment_for<'session>(
    session: &'session Session,
    model: &str,
    specific: bool,
) -> Result<&'session ChatDeployment, VideoRouterError> {
    let executor = &session.server.executor;
    let indexes = session
        .server
        .shared
        .router
        .get()
        .map(|router| router.indexes_snapshot());
    let target = indexes
        .as_ref()
        .and_then(|view| view.aliases.get(model))
        .and_then(|alias| alias.resolved())
        .unwrap_or(model);
    let deployment = if specific {
        executor
            .deployments
            .iter()
            .find(|row| row.litellm_model == model)
    } else {
        pick_deployment(executor, target).ok().or_else(|| {
            executor
                .deployments
                .iter()
                .find(|row| row.model_id == target)
        })
    }
    .ok_or_else(|| invalid(format!("no deployment for {model}")))?;
    if let Provider::Unsupported { .. } = &deployment.provider {
        return Err(invalid(format!("unsupported video deployment for {model}")));
    }
    Ok(deployment)
}

// The configured picker serves these two methods until the shared RouterVideo is injected.
async fn selected(
    session: &Session,
    job: Job,
    model: &str,
    mut args: VideoCallArgs,
) -> Result<VideoReply, VideoRouterError> {
    let deployment = deployment_for(session, model, args.specific_deployment)?;
    args.fields
        .insert("custom_llm_provider".to_owned(), JsonValue::from("openai"));
    args.fields.insert(
        "model".to_owned(),
        JsonValue::from(deployment.litellm_model.clone()),
    );
    let bound = Session {
        server: Arc::clone(&session.server),
        logging: Arc::clone(&session.logging),
        filename: session.filename.clone(),
        deployment: Some(deployment.clone()),
    };
    job.direct(&bound, args).await
}

macro_rules! edit_router {
    ($($other:ident),+) => {
        #[async_trait]
        impl VideoRouterCalls for Session {
            async fn avideo_edit(
                &self, model: &str, args: VideoCallArgs,
            ) -> Result<VideoReply, VideoRouterError> {
                selected(self, Job::Edit, model, args).await
            }

            async fn avideo_extension(
                &self, model: &str, args: VideoCallArgs,
            ) -> Result<VideoReply, VideoRouterError> {
                selected(self, Job::Extension, model, args).await
            }

            $(async fn $other(
                &self, _model: &str, _args: VideoCallArgs,
            ) -> Result<VideoReply, VideoRouterError> {
                Err(invalid(format!("{} is outside the video edit routes", stringify!($other))))
            })+
        }
    };
}

edit_router!(
    avideo_generation,
    avideo_list,
    avideo_status,
    avideo_content,
    avideo_remix,
    avideo_create_character,
    avideo_get_character
);
