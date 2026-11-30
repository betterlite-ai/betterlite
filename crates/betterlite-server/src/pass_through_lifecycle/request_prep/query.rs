use std::slice::from_ref;

use betterlite_models::passthrough_policies::query_merge::{
    QueryParameters, QueryValue, merge_query_parameters,
};
use indexmap::IndexMap;
use url::Url;
use url::form_urlencoded;

use super::types::{IncomingRequest, PassThroughArgs};

pub(super) fn requested_query(
    args: &PassThroughArgs,
    req: &IncomingRequest,
) -> Option<QueryParameters> {
    if let Some(params) = args
        .query_params
        .as_ref()
        .filter(|params| !params.is_empty())
    {
        return Some(route_query(params));
    }
    if req.query_params.is_empty() {
        return None;
    }
    Some(route_query(&req.query_params))
}

fn route_query(params: &IndexMap<String, String>) -> QueryParameters {
    params
        .iter()
        .map(|(name, value)| (name.clone(), QueryValue::Single(value.clone())))
        .collect()
}

pub(super) fn merge_request_query(
    args: &PassThroughArgs,
    mut url: Url,
    requested: Option<QueryParameters>,
) -> (Url, Option<QueryParameters>) {
    let defaults = args
        .default_query_params
        .as_ref()
        .filter(|defaults| !defaults.is_empty());
    if defaults.is_none() && args.merge_query_params != Some(true) {
        return (url, requested);
    }
    let empty = QueryParameters::new();
    let merged = merge_query_parameters(&url, requested.as_ref().unwrap_or(&empty), defaults);
    let encoded = encode_query(&merged);
    if encoded.is_empty() {
        url.set_query(None);
    } else {
        url.set_query(Some(&encoded));
    }
    (url, None)
}

fn encode_query(params: &QueryParameters) -> String {
    let mut serializer = form_urlencoded::Serializer::new(String::new());
    for (name, value) in params {
        match value {
            QueryValue::Single(single) => {
                serializer.append_pair(name, single);
            }
            QueryValue::Multiple(values) => {
                for entry in values {
                    serializer.append_pair(name, entry);
                }
            }
        }
    }
    serializer.finish()
}

pub(super) fn logging_url(url: &Url, requested: Option<&QueryParameters>) -> String {
    let mut logging = url.as_str().to_owned();
    let Some(params) = requested.filter(|params| !params.is_empty()) else {
        return logging;
    };
    logging.push(if logging.contains('?') { '&' } else { '?' });
    logging.push_str(&query_pairs_plain(params));
    logging
}

fn query_pairs_plain(params: &QueryParameters) -> String {
    let mut pairs: Vec<String> = Vec::new();
    for (name, value) in params {
        let entries = match value {
            QueryValue::Single(single) => from_ref(single),
            QueryValue::Multiple(list) => list.as_slice(),
        };
        for entry in entries {
            pairs.push(format!("{name}={entry}"));
        }
    }
    pairs.join("&")
}
