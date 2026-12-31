pub mod error;
mod tests;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_error::envelope::DetailBody;
use betterlite_server_management::model_public_settings::request::UsefulLinkValue;
use betterlite_server_spend::roi_github::transport::Transport;
use indexmap::IndexMap;
use serde::Serialize;
use serde_json::value::RawValue;

use self::error::HubSurfaceError;
use crate::public_endpoints::blog_feed::local::LocalPosts;
use crate::public_endpoints::blog_feed::warnings::{FeedWarning, WarningSink};
use crate::public_endpoints::blog_feed::{BlogFeed, BlogPostsResponse};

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

#[derive(Debug, Serialize)]
pub struct PublicModelHubInfo {
    pub docs_title: String,
    pub custom_docs_description: Option<String>,
    pub litellm_version: &'static str,
    pub useful_links: IndexMap<String, UsefulLinkValue>,
}

pub struct HubSurface<Client> {
    pub docs_title: String,
    pub useful_links: Arc<dyn UsefulLinks>,
    pub cost_map: Arc<dyn PublicCostMap>,
    pub blog: Arc<BlogFeed<Client>>,
    // GetBlogPosts.load_local_blog_posts, which the endpoint calls again when the feed service raises
    pub local_posts: Arc<dyn LocalPosts>,
    pub warnings: Arc<dyn WarningSink>,
}

impl<Client> HubSurface<Client>
where
    Client: Transport,
{
    pub async fn blog_posts(&self) -> Result<BlogPostsResponse, HubSurfaceError> {
        let posts = match self.blog.get_blog_posts().await {
            Ok(served) => served,
            Err(failure) => {
                self.warnings.warn(&FeedWarning {
                    subject: None,
                    message: format!(
                        "LiteLLM: get_litellm_blog_posts endpoint fallback triggered: {failure}"
                    ),
                });
                self.local_posts
                    .load()
                    .map_err(HubSurfaceError::BlogBackup)?
            }
        };
        Ok(BlogPostsResponse {
            posts: posts.into_iter().take(MAX_BLOG_POSTS).collect(),
        })
    }
}

pub fn hub_surface_routes<Client>(surface: Arc<HubSurface<Client>>) -> Router
where
    Client: Transport + 'static,
{
    Router::new()
        .route(MODEL_HUB_INFO_PATH, get(public_model_hub_info::<Client>))
        .route(
            MODEL_COST_MAP_PATH,
            get(get_litellm_model_cost_map::<Client>),
        )
        .route(BLOG_POSTS_PATH, get(get_litellm_blog_posts::<Client>))
        .with_state(surface)
}

async fn public_model_hub_info<Client>(
    State(surface): State<Arc<HubSurface<Client>>>,
) -> Json<PublicModelHubInfo>
where
    Client: Transport + 'static,
{
    Json(PublicModelHubInfo {
        docs_title: surface.docs_title.clone(),
        // the enterprise description import is absent, so LiteLLM's except branch always answers null
        custom_docs_description: None,
        litellm_version: env!("CARGO_PKG_VERSION"),
        useful_links: surface.useful_links.current(),
    })
}

async fn get_litellm_model_cost_map<Client>(
    State(surface): State<Arc<HubSurface<Client>>>,
) -> Response
where
    Client: Transport + 'static,
{
    match surface.cost_map.current() {
        Ok(map) => Json(map).into_response(),
        Err(error) => {
            tracing::error!(%error, "the public model cost map could not be read");
            let body = DetailBody {
                detail: format!("Internal Server Error ({error})"),
            };
            (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response()
        }
    }
}

async fn get_litellm_blog_posts<Client>(State(surface): State<Arc<HubSurface<Client>>>) -> Response
where
    Client: Transport + 'static,
{
    match surface.blog_posts().await {
        Ok(response) => Json(response).into_response(),
        // LiteLLM's final load sits outside the endpoint's except, so Starlette answers its bare 500
        Err(error) => {
            tracing::error!(%error, "the public blog posts could not be loaded");
            (StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error").into_response()
        }
    }
}
