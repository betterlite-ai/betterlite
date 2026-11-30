use std::collections::BTreeSet;

use betterlite_auth::pass_through_registry::{PassThroughMetadata, PassThroughRouteType};

use crate::passthrough::route_registration::{PassThroughRoutes, PassthroughParams};
use crate::passthrough_route_registry::route_table::RouteId;

const SUBPATH_SUFFIX: &str = "/{subpath:path}";

// the registry's first entry for the path and method, with the params B3616 stored under its key
pub struct RegisteredEntry {
    pub metadata: PassThroughMetadata,
    pub params: PassthroughParams,
}

pub enum RouteMatch {
    Missing,
    WrongMethod {
        allow: Vec<String>,
    },
    Unregistered {
        endpoint: String,
    },
    UnregisteredMethod {
        method: String,
        path: String,
    },
    Found {
        entry: Box<RegisteredEntry>,
        subpath: Option<String>,
    },
}

// Starlette's Route: configured methods are uppercased and GET serves HEAD too
fn starlette_methods(methods: &BTreeSet<String>) -> BTreeSet<String> {
    let mut normalized: BTreeSet<String> = BTreeSet::new();
    for method in methods {
        normalized.insert(method.to_uppercase());
    }
    if normalized.contains("GET") {
        normalized.insert("HEAD".to_owned());
    }
    normalized
}

// what the table path was installed as: an exact path or the subpath wildcard add_subpath_route writes
fn route_shape(table_path: &str) -> RouteShape {
    match table_path.strip_suffix(SUBPATH_SUFFIX) {
        Some(base) => RouteShape::Subpath {
            base: base.to_owned(),
        },
        None => RouteShape::Exact {
            path: table_path.to_owned(),
        },
    }
}

enum RouteShape {
    Exact { path: String },
    Subpath { base: String },
}

// how the route serves the path: exactly, or the subpath rest (empty right after the slash)
enum PathRest<'rest> {
    Exact,
    Subpath(&'rest str),
}

impl RouteShape {
    fn rest<'path>(&self, path: &'path str) -> Option<PathRest<'path>> {
        match self {
            Self::Exact { path: configured } => {
                (configured.as_str() == path).then_some(PathRest::Exact)
            }
            Self::Subpath { base } => path
                .strip_prefix(base.as_str())
                .and_then(|rest| rest.strip_prefix('/'))
                .map(PathRest::Subpath),
        }
    }
}

struct TableRoute {
    shape: RouteShape,
    methods: BTreeSet<String>,
}

// the installed routes in the table's order: B3614 keeps only ids there, so each remembered path is placed by it
fn ordered_routes(routes: &PassThroughRoutes) -> Vec<TableRoute> {
    let order = routes.table.order();
    let mut placed = Vec::new();
    for (path, methods) in routes.remembered.keys() {
        let Some(position) = table_position(routes, &order, path, methods) else {
            continue;
        };
        let shape = route_shape(path);
        placed.push((
            position,
            TableRoute {
                shape,
                methods: starlette_methods(methods),
            },
        ));
    }
    placed.sort_by_key(|placed| placed.0);
    placed.into_iter().map(|(_position, route)| route).collect()
}

fn table_position(
    routes: &PassThroughRoutes,
    order: &[RouteId],
    path: &str,
    methods: &BTreeSet<String>,
) -> Option<usize> {
    let installed = routes
        .table
        .colliding_routes(path, methods)
        .into_iter()
        .find(|route| route.path.as_str() == path && &route.methods == methods)?;
    order.iter().position(|route_id| *route_id == installed.id)
}

#[must_use]
pub fn match_route(routes: &PassThroughRoutes, path: &str, method: &str) -> RouteMatch {
    let normalized = routes
        .registry
        .normalize_route(path)
        .unwrap_or_else(|| path.to_owned());
    let mut first_partial: Option<Vec<String>> = None;
    for route in ordered_routes(routes) {
        let Some(rest) = route.shape.rest(&normalized) else {
            continue;
        };
        if route.methods.contains(method) {
            let subpath = match rest {
                PathRest::Exact => None,
                PathRest::Subpath(tail) => Some(tail),
            };
            return registry_match(routes, &route.shape, &normalized, method, subpath);
        }
        if first_partial.is_none() {
            first_partial = Some(route.methods.iter().cloned().collect());
        }
    }
    first_partial.map_or(RouteMatch::Missing, |allow| RouteMatch::WrongMethod {
        allow,
    })
}

fn registry_match(
    routes: &PassThroughRoutes,
    shape: &RouteShape,
    path: &str,
    method: &str,
    subpath: Option<&str>,
) -> RouteMatch {
    let endpoint = match shape {
        RouteShape::Exact { path: configured } => configured.clone(),
        RouteShape::Subpath { base } => base.clone(),
    };
    if !routes.registry.is_registered(path) {
        return RouteMatch::Unregistered { endpoint };
    }
    let Some(metadata) = routes.registry.get_registered(path, Some(method)) else {
        return unregistered_method(routes, path, method, endpoint);
    };
    let Some(params) = routes.endpoints.get(&entry_key(metadata)).cloned() else {
        return RouteMatch::Unregistered { endpoint };
    };
    RouteMatch::Found {
        entry: Box::new(RegisteredEntry {
            metadata: metadata.clone(),
            params,
        }),
        subpath: subpath.map(str::to_owned),
    }
}

fn unregistered_method(
    routes: &PassThroughRoutes,
    path: &str,
    method: &str,
    endpoint: String,
) -> RouteMatch {
    if routes.registry.get_registered(path, None).is_some() {
        return RouteMatch::UnregisteredMethod {
            method: method.to_owned(),
            path: path.to_owned(),
        };
    }
    RouteMatch::Unregistered { endpoint }
}

// B3616's route key: {endpoint_id}:{type}:{path}:{sorted methods}
fn entry_key(metadata: &PassThroughMetadata) -> String {
    let mut methods = metadata.methods.clone();
    methods.sort_unstable();
    let route_type = match metadata.route_type {
        PassThroughRouteType::Exact => "exact",
        PassThroughRouteType::Subpath => "subpath",
    };
    format!(
        "{}:{route_type}:{}:{}",
        metadata.endpoint_id,
        metadata.path,
        methods.join(",")
    )
}
