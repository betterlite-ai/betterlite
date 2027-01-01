mod input;
mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::Request;
use axum::http::header::CONTENT_TYPE;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_router::model_group_info::group::ModelGroupInfo;
use betterlite_server_management::list_api::problem::PROBLEM_CONTENT_TYPE;
use betterlite_server_ops::public_endpoints::model_hub::health::HealthCheck;
use betterlite_server_ops::public_endpoints::model_hub::ports::{
    CatalogError, HealthSnapshots, ModelGroupCatalog, PublicModelGroups, RouterSource,
};
use betterlite_server_ops::public_endpoints::model_hub::{
    MODEL_HUB_LEGACY_PATH, MODEL_HUB_PATH, ModelHubState, legacy_model_hub_routes,
    v1_model_hub_routes,
};
use serde_json::Value;
use tokio::runtime::Builder;
use tower::ServiceExt as _;

use self::input::{Answer, Function, GroupInput, HealthInput, HealthMode, Input, ProblemAnswer};

pub(crate) struct Op;

struct FixedCatalog(Option<Arc<dyn ModelGroupCatalog>>);

impl RouterSource for FixedCatalog {
    fn current(&self) -> Option<Arc<dyn ModelGroupCatalog>> {
        self.0.clone()
    }
}

struct Catalog {
    groups: BTreeMap<String, ModelGroupInfo>,
}

impl ModelGroupCatalog for Catalog {
    fn model_group_info(&self, name: &str) -> Result<Option<ModelGroupInfo>, CatalogError> {
        Ok(self.groups.get(name).cloned())
    }
}

struct Groups {
    groups: Option<Vec<String>>,
}

impl PublicModelGroups for Groups {
    fn groups(&self) -> Option<Vec<String>> {
        self.groups.clone()
    }
}

// The store when it answers, and no rows when its read fails, which is what fetch_latest_* return.
struct Health {
    checks: Vec<HealthCheck>,
    mode: HealthMode,
}

#[async_trait]
impl HealthSnapshots for Health {
    async fn latest(&self) -> Vec<HealthCheck> {
        match self.mode {
            HealthMode::Ok => self.checks.clone(),
            HealthMode::Failure => Vec::new(),
        }
    }

    async fn latest_for_models(&self, model_names: &[String]) -> Vec<HealthCheck> {
        match self.mode {
            HealthMode::Ok => self
                .checks
                .iter()
                .filter(|check| model_names.contains(&check.model_name))
                .cloned()
                .collect(),
            HealthMode::Failure => Vec::new(),
        }
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let state = hub_state(input);
        let (router, path) = match input.function {
            Function::LegacyModelHub => (
                legacy_model_hub_routes(state),
                MODEL_HUB_LEGACY_PATH.to_owned(),
            ),
            Function::ModelHubList => (v1_model_hub_routes(state), MODEL_HUB_PATH.to_owned()),
            Function::ModelHubFacet => (
                v1_model_hub_routes(state),
                format!("{MODEL_HUB_PATH}/{}", input.facet),
            ),
        };
        serve(router, &path, &input.query)
    }
}

fn hub_state(input: &Input) -> ModelHubState {
    ModelHubState {
        catalog: Arc::new(FixedCatalog(input.groups.as_ref().map(catalog_port))),
        public_model_groups: Arc::new(Groups {
            groups: input.public_model_groups.clone(),
        }),
        health: input.database.then(|| -> Arc<dyn HealthSnapshots> {
            Arc::new(Health {
                checks: input.health.iter().map(check).collect(),
                mode: input.health_mode,
            })
        }),
    }
}

fn catalog_port(groups: &BTreeMap<String, GroupInput>) -> Arc<dyn ModelGroupCatalog> {
    let records = groups
        .iter()
        .map(|(name, record)| (name.clone(), record.info(name)))
        .collect();
    Arc::new(Catalog { groups: records })
}

fn check(row: &HealthInput) -> HealthCheck {
    HealthCheck {
        model_name: row.model_name.clone(),
        model_id: row.model_id.clone(),
        status: row.status.clone(),
        response_time_ms: row.response_time_ms,
        checked_at: Some(row.checked_at),
    }
}

fn serve(router: Router, path: &str, query: &str) -> HelperResult {
    let request = build_request(path, query)?;
    let runtime = Builder::new_current_thread().build()?;
    let (status, content_type, text) = runtime.block_on(async move {
        let (status, content_type, bytes) = respond(router, request).await?;
        let text = String::from_utf8(bytes).or_value_error()?;
        Ok::<_, Box<HelperError>>((status, content_type, text))
    })?;
    answer_for(status, content_type, &text)
}

fn build_request(path: &str, query: &str) -> Result<Request<Body>, Box<HelperError>> {
    let uri = if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    };
    Request::builder()
        .method("GET")
        .uri(uri)
        .body(Body::empty())
        .or_value_error()
}

async fn respond(
    router: Router,
    request: Request<Body>,
) -> Result<(u16, String, Vec<u8>), Box<HelperError>> {
    let response = router.oneshot(request).await.or_value_error()?;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .ok_or("the response carries no content type")
        .or_value_error()?
        .to_str()
        .or_value_error()?
        .to_owned();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .or_value_error()?;
    Ok((status, content_type, bytes.to_vec()))
}

fn answer_for(status: u16, content_type: String, text: &str) -> HelperResult {
    let reply = if content_type == PROBLEM_CONTENT_TYPE {
        let problem: ProblemAnswer = serde_json::from_str(text).or_value_error()?;
        Answer {
            status,
            content_type,
            problem: Some(problem),
            body: None,
        }
    } else {
        let body: Value = serde_json::from_str(text).or_value_error()?;
        Answer {
            status,
            content_type,
            problem: None,
            body: Some(body),
        }
    };
    Ok(serde_json::to_value(reply)?)
}
