pub mod error;
mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::routing::get;
use betterlite_server_management::model_public_settings::request::UsefulLinkValue;
use betterlite_server_spend::roi_github::transport::Transport;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::value::RawValue;

use self::error::HubSurfaceError;
use crate::public_endpoints::blog_feed::error::BlogFeedError;
use crate::public_endpoints::blog_feed::local::LocalPosts;
use crate::public_endpoints::blog_feed::warnings::{FeedWarning, WarningSink};
use crate::public_endpoints::blog_feed::{BlogFeed, BlogPostsResponse};
use crate::public_endpoints::blog_feed_parser::BlogPost;

pub const MODEL_HUB_INFO_PATH: &str = "/public/model_hub/info";
pub const MODEL_COST_MAP_PATH: &str = "/public/litellm_model_cost_map";
pub const BLOG_POSTS_PATH: &str = "/public/litellm_blog_posts";
pub const MAX_BLOG_POSTS: usize = 5;

// litellm.public_model_groups_links as the last successful useful-links save left it
pub trait UsefulLinks: Send + Sync {
    fn current(&self) -> IndexMap<String, UsefulLinkValue>;
}

// litellm.model_cost after finalization, read per request so a reload or a runtime registration shows at once
pub trait PublicCostMap: Send + Sync {
    fn current(&self) -> Result<Box<RawValue>, HubSurfaceError>;
}

// get_blog_posts, so the surface holds the app's one feed whatever transport it uses
#[async_trait]
pub trait BlogPosts: Send + Sync {
    async fn posts(&self) -> Result<Vec<BlogPost>, BlogFeedError>;
}

#[async_trait]
impl<Client> BlogPosts for BlogFeed<Client>
where
    Client: Transport,
{
    async fn posts(&self) -> Result<Vec<BlogPost>, BlogFeedError> {
        self.get_blog_posts().await
    }
}

#[derive(Debug, Serialize)]
pub struct PublicModelHubInfo {
    pub docs_title: String,
    pub custom_docs_description: Option<String>,
    pub litellm_version: &'static str,
    pub useful_links: IndexMap<String, UsefulLinkValue>,
}

pub struct HubSurface {
    pub docs_title: String,
    pub useful_links: Arc<dyn UsefulLinks>,
    pub cost_map: Arc<dyn PublicCostMap>,
    pub blog: Arc<dyn BlogPosts>,
    // GetBlogPosts.load_local_blog_posts, which the endpoint calls again when the feed service raises
    pub local_posts: Arc<dyn LocalPosts>,
    pub warnings: Arc<dyn WarningSink>,
}

pub fn hub_surface_routes(surface: Arc<HubSurface>) -> Router {
    Router::new()
        .route(MODEL_HUB_INFO_PATH, get(public_model_hub_info))
        .route(
            MODEL_COST_MAP_PATH,
            get(|State(hub): State<Arc<HubSurface>>| async move { hub.cost_map.current().map(Json) }),
        )
        .route(BLOG_POSTS_PATH, get(get_litellm_blog_posts))
        .with_state(surface)
}

async fn public_model_hub_info(State(surface): State<Arc<HubSurface>>) -> Json<PublicModelHubInfo> {
    Json(PublicModelHubInfo {
        docs_title: surface.docs_title.clone(),
        // the enterprise description import is absent, so LiteLLM's except branch always answers null
        custom_docs_description: None,
        litellm_version: env!("CARGO_PKG_VERSION"),
        useful_links: surface.useful_links.current(),
    })
}

async fn get_litellm_blog_posts(
    State(surface): State<Arc<HubSurface>>,
) -> Result<Json<BlogPostsResponse>, HubSurfaceError> {
    let posts = match surface.blog.posts().await {
        Ok(served) => served,
        Err(failure) => {
            surface.warnings.warn(&FeedWarning {
                subject: None,
                message: format!(
                    "LiteLLM: get_litellm_blog_posts endpoint fallback triggered: {failure}"
                ),
            });
            surface
                .local_posts
                .load()
                .map_err(HubSurfaceError::BlogBackup)?
        }
    };
    Ok(Json(BlogPostsResponse {
        posts: posts.into_iter().take(MAX_BLOG_POSTS).collect(),
    }))
}
