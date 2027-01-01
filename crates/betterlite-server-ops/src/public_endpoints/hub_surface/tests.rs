#![cfg(test)]

use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use betterlite_config::sections::public_discovery::Settings;
use betterlite_server_management::model_public_settings::request::UsefulLinkValue;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::value::RawValue;
use tower::ServiceExt as _;

use super::error::HubSurfaceError;
use super::{
    BLOG_POSTS_PATH, HubSurface, MODEL_COST_MAP_PATH, MODEL_HUB_INFO_PATH, PublicCostMap,
    UsefulLinks, hub_surface_routes,
};
use crate::public_endpoints::blog_feed::error::LocalPostsError;
use crate::public_endpoints::blog_feed::local::LocalPosts;
use crate::public_endpoints::blog_feed::testing::{Answer, FixedClock, Script, reply};
use crate::public_endpoints::blog_feed::warnings::{FeedWarning, WarningSink};
use crate::public_endpoints::blog_feed::{BlogFeed, BlogPostsResponse};
use crate::public_endpoints::blog_feed_parser::BlogPost;

const FEED_URL: &str = "https://feed.test/rss.xml";
const RSS: &str =
    "<rss><channel><item><title>Remote</title><link>https://remote</link></item></channel></rss>";

#[derive(Default)]
struct LinksCell(Mutex<IndexMap<String, UsefulLinkValue>>);

impl UsefulLinks for LinksCell {
    fn current(&self) -> IndexMap<String, UsefulLinkValue> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

struct CostCell(Mutex<String>);

impl PublicCostMap for CostCell {
    fn current(&self) -> Result<Box<RawValue>, HubSurfaceError> {
        let text = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        RawValue::from_string(text).map_err(HubSurfaceError::CostMap)
    }
}

// one log for warnings and local loads, so a test sees the order the endpoint used them in
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<String>>>);

impl Events {
    fn entries(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn push(&self, entry: String) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}

impl WarningSink for Events {
    fn warn(&self, warning: &FeedWarning) {
        self.push(format!("warn: {}", warning.message));
    }
}

struct Source {
    name: &'static str,
    posts: Option<Vec<BlogPost>>,
    events: Events,
}

impl LocalPosts for Source {
    fn load(&self) -> Result<Vec<BlogPost>, LocalPostsError> {
        self.events.push(format!("load: {}", self.name));
        self.posts.clone().ok_or(LocalPostsError::Missing)
    }
}

fn post(index: usize) -> BlogPost {
    BlogPost {
        title: format!("Post {index}"),
        description: String::new(),
        date: String::new(),
        url: format!("https://post/{index}"),
    }
}

fn posts(count: usize) -> Vec<BlogPost> {
    (1..=count).map(post).collect()
}

fn settings(local_only: bool) -> Settings {
    Settings {
        blog_posts_url: FEED_URL.to_owned(),
        local_blog_posts: local_only,
        public_mcp_servers: None,
        public_mcp_hub_strict: true,
        public_model_groups_links: IndexMap::new(),
        docs_title: String::from("LiteLLM API"),
    }
}

struct Fixture {
    links: Arc<LinksCell>,
    cost: Arc<CostCell>,
    events: Events,
    application: Router,
}

// feed_posts is what the feed service's own local source answers, outer_posts the endpoint's second load
fn fixture(
    answers: Vec<Answer>,
    local_only: bool,
    feed_posts: Option<Vec<BlogPost>>,
    outer_posts: Option<Vec<BlogPost>>,
) -> Fixture {
    let links = Arc::new(LinksCell::default());
    let cost = Arc::new(CostCell(Mutex::new(String::from("{}"))));
    let events = Events::default();
    let feed_source = Source {
        name: "feed",
        posts: feed_posts,
        events: events.clone(),
    };
    let blog = BlogFeed::new(
        Script::new(answers),
        &settings(local_only),
        Arc::new(FixedClock { now: 10.0_f64 }),
        Arc::new(feed_source),
        Arc::new(events.clone()),
    );
    // a clone with its concrete type first, so the field coerces it to the port
    let useful_links = Arc::clone(&links);
    let cost_map = Arc::clone(&cost);
    let surface = HubSurface {
        docs_title: String::from("Team Hub"),
        useful_links,
        cost_map,
        blog: Arc::new(blog),
        local_posts: Arc::new(Source {
            name: "endpoint",
            posts: outer_posts,
            events: events.clone(),
        }),
        warnings: Arc::new(events.clone()),
    };
    Fixture {
        links,
        cost,
        events,
        application: hub_surface_routes(Arc::new(surface)),
    }
}

async fn answer(application: &Router, path: &str) -> (StatusCode, String, String) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = application.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    (
        status,
        content_type,
        String::from_utf8(bytes.to_vec()).unwrap(),
    )
}

fn titles(body: &str) -> Vec<String> {
    let response: BlogPostsResponse = serde_json::from_str(body).unwrap();
    response.posts.into_iter().map(|post| post.title).collect()
}

#[tokio::test]
async fn info_answers_all_four_fields_with_both_link_forms() {
    let hub = fixture(Vec::new(), true, Some(posts(1)), Some(posts(1)));
    let links = r#"{"Wiki":{"extra":[1],"index":2,"url":"https://wiki"},"Docs":"https://docs"}"#;
    *hub.links.0.lock().unwrap() = serde_json::from_str(links).unwrap();
    let (status, content_type, body) = answer(&hub.application, MODEL_HUB_INFO_PATH).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/json");
    let expected = format!(
        r#"{{"docs_title":"Team Hub","custom_docs_description":null,"litellm_version":"{}","useful_links":{links}}}"#,
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(body, expected);
}

#[tokio::test]
async fn info_defaults_to_empty_links() {
    let hub = fixture(Vec::new(), true, Some(posts(1)), Some(posts(1)));
    let (_, _, body) = answer(&hub.application, MODEL_HUB_INFO_PATH).await;
    assert!(body.ends_with(r#","useful_links":{}}"#), "{body}");
}

#[tokio::test]
async fn info_reads_the_links_again_after_an_update() {
    let hub = fixture(Vec::new(), true, Some(posts(1)), Some(posts(1)));
    let (_, _, before) = answer(&hub.application, MODEL_HUB_INFO_PATH).await;
    *hub.links.0.lock().unwrap() = serde_json::from_str(r#"{"Saved":"https://saved"}"#).unwrap();
    let (_, _, after) = answer(&hub.application, MODEL_HUB_INFO_PATH).await;
    assert!(before.ends_with(r#""useful_links":{}}"#), "{before}");
    assert!(
        after.ends_with(r#""useful_links":{"Saved":"https://saved"}}"#),
        "{after}"
    );
}

#[tokio::test]
async fn cost_map_is_the_top_level_mapping_read_per_request() {
    let hub = fixture(Vec::new(), true, Some(posts(1)), Some(posts(1)));
    let first = r#"{"gpt-x":{"input_cost_per_token":1.5e-7,"max_tokens":null},"sample_spec":{}}"#;
    *hub.cost.0.lock().unwrap() = first.to_owned();
    let (status, content_type, body) = answer(&hub.application, MODEL_COST_MAP_PATH).await;
    assert_eq!(
        (status, content_type.as_str(), body.as_str()),
        (StatusCode::OK, "application/json", first)
    );
    let replaced = r#"{"registered":{"output_cost_per_token":0.000002}}"#;
    *hub.cost.0.lock().unwrap() = replaced.to_owned();
    let (_, _, reloaded) = answer(&hub.application, MODEL_COST_MAP_PATH).await;
    assert_eq!(reloaded, replaced);
}

#[tokio::test]
async fn cost_map_failure_is_a_detail_500() {
    let hub = fixture(Vec::new(), true, Some(posts(1)), Some(posts(1)));
    *hub.cost.0.lock().unwrap() = String::from("{broken");
    let (status, content_type, body) = answer(&hub.application, MODEL_COST_MAP_PATH).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type, "application/json");
    assert!(
        body.starts_with(r#"{"detail":"Internal Server Error (the adopted model cost map"#),
        "{body}"
    );
}

#[tokio::test]
async fn blog_returns_the_remote_feed_without_a_fallback() {
    let hub = fixture(vec![reply(200, RSS)], false, Some(posts(1)), Some(posts(1)));
    let (status, _, body) = answer(&hub.application, BLOG_POSTS_PATH).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(titles(&body), ["Remote"]);
    assert!(hub.events.entries().is_empty());
}

#[tokio::test]
async fn blog_uses_the_feed_service_backup_once() {
    let hub = fixture(vec![reply(503, "")], false, Some(posts(2)), Some(posts(4)));
    let (status, _, body) = answer(&hub.application, BLOG_POSTS_PATH).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(titles(&body), ["Post 1", "Post 2"]);
    let events = hub.events.entries();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events.get(1).map(String::as_str), Some("load: feed"));
}

#[tokio::test]
async fn blog_warns_then_loads_locally_again_when_the_feed_raises() {
    let hub = fixture(Vec::new(), true, None, Some(posts(3)));
    let (status, _, body) = answer(&hub.application, BLOG_POSTS_PATH).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(titles(&body), ["Post 1", "Post 2", "Post 3"]);
    let expected = [
        String::from("load: feed"),
        String::from(
            "warn: LiteLLM: get_litellm_blog_posts endpoint fallback triggered: the bundled blog posts are missing",
        ),
        String::from("load: endpoint"),
    ];
    assert_eq!(hub.events.entries(), expected);
}

#[rstest]
#[case::under_the_limit(4, 4)]
#[case::at_the_limit(5, 5)]
#[case::over_the_limit(6, 5)]
#[tokio::test]
async fn blog_answers_at_most_five_posts(#[case] available: usize, #[case] answered: usize) {
    let hub = fixture(Vec::new(), true, Some(posts(available)), Some(posts(1)));
    let (_, _, body) = answer(&hub.application, BLOG_POSTS_PATH).await;
    let expected: Vec<String> = posts(answered).into_iter().map(|post| post.title).collect();
    assert_eq!(titles(&body), expected);
}

#[tokio::test]
async fn blog_fails_when_the_second_backup_load_fails() {
    let hub = fixture(Vec::new(), true, None, None);
    let (status, content_type, body) = answer(&hub.application, BLOG_POSTS_PATH).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(content_type, "text/plain; charset=utf-8");
    assert_eq!(body, "Internal Server Error");
    let events = hub.events.entries();
    assert_eq!(events.last().map(String::as_str), Some("load: endpoint"));
    assert_eq!(events.len(), 3, "{events:?}");
}
