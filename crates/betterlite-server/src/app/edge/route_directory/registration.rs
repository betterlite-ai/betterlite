mod admin;
mod admin_public;
mod agents_public;
mod chat;
mod edge_public;
mod embeddings;
mod health_public;
mod inference;
mod inference_public;
mod login;
mod management;
mod management_public;
mod mcp_public;
mod model_routes;
mod outside_gate;
mod scim_router;
mod spend;
mod spend_public;
mod stub_router_run_1;
mod stub_router_run_2;
mod stub_router_run_3;
mod stub_router_run_4;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::future::ready;

use axum::Router;
use axum::body::Body;
use axum::extract::{MatchedPath, Request};
use axum::http::StatusCode;
use betterlite_openapi::docs_settings::DocsUrls;
use betterlite_server_inference::route_inspection::Route;
use betterlite_server_spend::daily_activity_entities::entity_resolver;
use betterlite_server_spend::daily_activity_scopes::resolvers::{Entity, EntityScopeResolver};
use futures_util::FutureExt as _;
use tower::{ServiceExt as _, layer::layer_fn, service_fn};

use super::PATH;

// The merge order and Python names come from the registrations. Only Axum decides which ones are live.
type Registration = (&'static str, &'static str, &'static str);

pub(super) const MODEL_ROUTES: &[Registration] = model_routes::ROUTES;
pub(super) const CHAT: &[Registration] = chat::ROUTES;
pub(super) const EMBEDDINGS: &[Registration] = embeddings::ROUTES;
pub(super) const STUB_ROUTER_RUN_1: &[Registration] = stub_router_run_1::ROUTES;
pub(super) const STUB_ROUTER_RUN_2: &[Registration] = stub_router_run_2::ROUTES;
pub(super) const STUB_ROUTER_RUN_3: &[Registration] = stub_router_run_3::ROUTES;
pub(super) const STUB_ROUTER_RUN_4: &[Registration] = stub_router_run_4::ROUTES;
pub(super) const SCIM_ROUTER: &[Registration] = scim_router::ROUTES;
pub(super) const INFERENCE: &[Registration] = inference::ROUTES;
pub(super) const SPEND: &[Registration] = spend::ROUTES;
pub(super) const MANAGEMENT: &[Registration] = management::ROUTES;
pub(super) const ADMIN: &[Registration] = admin::ROUTES;
pub(super) const OUTSIDE_GATE: &[Registration] = outside_gate::ROUTES;
pub(super) const MCP_PUBLIC: &[Registration] = mcp_public::ROUTES;
pub(super) const INFERENCE_PUBLIC: &[Registration] = inference_public::ROUTES;
pub(super) const AGENTS_PUBLIC: &[Registration] = agents_public::ROUTES;
pub(super) const SPEND_PUBLIC: &[Registration] = spend_public::ROUTES;
pub(super) const MANAGEMENT_PUBLIC: &[Registration] = management_public::ROUTES;
pub(super) const ADMIN_PUBLIC: &[Registration] = admin_public::ROUTES;
pub(super) const HEALTH_PUBLIC: &[Registration] = health_public::ROUTES;
pub(super) const EDGE_PUBLIC: &[Registration] = edge_public::ROUTES;
pub(super) const LOGIN: &[Registration] = login::ROUTES;

pub(super) fn mounted(application: &Router, urls: &DocsUrls) -> Vec<Route> {
    let mut catalog = Mounted::over(application);
    catalog.include(MODEL_ROUTES);
    catalog.include(CHAT);
    catalog.include(EMBEDDINGS);
    catalog.include(STUB_ROUTER_RUN_1);
    catalog.include(STUB_ROUTER_RUN_2);
    catalog.include(STUB_ROUTER_RUN_3);
    catalog.include(STUB_ROUTER_RUN_4);
    catalog.include(SCIM_ROUTER);
    catalog.include(INFERENCE);
    catalog.activity();
    catalog.include(SPEND);
    catalog.include(MANAGEMENT);
    catalog.include(ADMIN);
    catalog.add("GET", PATH, "get_routes", "get_routes");
    catalog.include(OUTSIDE_GATE);
    catalog.include(MCP_PUBLIC);
    catalog.include(INFERENCE_PUBLIC);
    catalog.include(AGENTS_PUBLIC);
    catalog.include(SPEND_PUBLIC);
    catalog.include(MANAGEMENT_PUBLIC);
    catalog.include(ADMIN_PUBLIC);
    catalog.include(HEALTH_PUBLIC);
    catalog.include(EDGE_PUBLIC);
    catalog.docs(urls);
    catalog.include(LOGIN);
    catalog.routes
}

struct Mounted {
    matcher: Router,
    routes: Vec<Route>,
}

impl Mounted {
    fn over(application: &Router) -> Self {
        // Replace every service on a private copy, including fallbacks. No probe can run auth or a handler.
        let matcher = application
            .clone()
            .layer(layer_fn(|_inner| {
                service_fn(|request: Request| {
                    let exact = request
                        .extensions()
                        .get::<MatchedPath>()
                        .is_some_and(|path| path.as_str() == request.uri().path());
                    let status = if exact {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    };
                    ready(Ok::<_, Infallible>(status))
                })
            }))
            .method_not_allowed_fallback(|| async { StatusCode::METHOD_NOT_ALLOWED });
        Self {
            matcher,
            routes: Vec::new(),
        }
    }

    fn include(&mut self, registrations: &[Registration]) {
        for &(method, path, endpoint) in registrations {
            self.add(method, path, endpoint, endpoint);
        }
    }

    fn add(&mut self, method: &str, path: &str, name: &str, endpoint: &str) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty());
        let probe = match request {
            Ok(valid) => valid,
            Err(error) => {
                tracing::error!(%error, %path, "cannot match registered path");
                return;
            }
        };
        // The replacement service is ready synchronously, including on a current-thread runtime.
        let Some(Ok(response)) = self.matcher.clone().oneshot(probe).now_or_never() else {
            tracing::error!(%path, "route matching did not complete");
            return;
        };
        if response.status() == StatusCode::OK {
            self.routes.push(Route {
                path: Some(path.to_owned()),
                methods: Some(Some(vec![method.to_owned()])),
                name: Some(name.to_owned()),
                endpoint: Some(endpoint.to_owned()),
                app: None,
            });
        }
    }

    fn activity(&mut self) {
        for entity in [
            Entity::User,
            Entity::Team,
            Entity::Tag,
            Entity::Organization,
            Entity::Customer,
            Entity::Agent,
        ] {
            self.reports(entity_resolver(entity));
        }
    }

    fn reports(&mut self, resolver: &EntityScopeResolver) {
        let names = &resolver.operation_names;
        for prefix in resolver.route_prefixes {
            let report = format!("{prefix}/daily/activity/aggregated");
            self.add("GET", &report, names.aggregated, "aggregated");
            self.add("GET", &format!("{report}/search"), names.search, "search");
        }
        for prefix in resolver.route_prefixes {
            let report = format!("{prefix}/daily/activity/aggregated");
            self.add("GET", &format!("{report}/keys"), names.key_page, "key_page");
            self.add(
                "GET",
                &format!("{report}/model_top_keys"),
                names.model_top_keys,
                "model_top_keys",
            );
            if let Some(name) = names.cache_leakage_keys {
                self.add(
                    "GET",
                    &format!("{report}/cache_leakage_keys"),
                    name,
                    "cache_leakage_keys",
                );
            }
        }
        for prefix in resolver.route_prefixes {
            self.add(
                "GET",
                &format!("{prefix}/daily/activity/export"),
                names.export,
                "export",
            );
        }
    }

    fn docs(&mut self, urls: &DocsUrls) {
        // The docs builder reserves the OpenAPI path first, even though its router merges last.
        let mut paths = BTreeSet::new();
        if let Some(document) = &urls.openapi_url {
            paths.insert(document.as_str());
            self.docs_pages(urls, &mut paths);
        }
        if urls.docs_url.as_deref() != Some("/")
            && urls.root_redirect_url.is_some()
            && paths.insert("/")
        {
            self.add("GET", "/", "root_redirect", "root_redirect");
        }
        if let Some(document) = &urls.openapi_url {
            self.add("GET", document, "openapi", "openapi");
        }
    }

    fn docs_pages<'urls>(&mut self, urls: &'urls DocsUrls, paths: &mut BTreeSet<&'urls str>) {
        let pages = [
            (urls.docs_url.as_deref(), "swagger_ui_html"),
            (
                urls.docs_url.as_ref().map(|_url| "/docs/oauth2-redirect"),
                "swagger_ui_redirect",
            ),
            (urls.redoc_url.as_deref(), "redoc_html"),
        ];
        for (page, endpoint) in pages {
            if let Some(path) = page
                && paths.insert(path)
            {
                self.add("GET", path, endpoint, endpoint);
            }
        }
    }
}
