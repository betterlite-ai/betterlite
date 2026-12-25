use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_config::sections::request_headers::Settings as HeadersSettings;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::api::request_destination::RequestData;
use crate::api::request_headers::cleaning::clean_headers;
use crate::api::request_headers::error::RequestHeadersError;
use crate::api::request_headers::{ForwardedHeaders, HeaderAuth, RequestHeaders, SpanContext};
use crate::api::request_metadata_safety::MetadataPrincipal;
use crate::api::request_metadata_safety::admin::{
    ALLOW_CLIENT_MOCK_RESPONSE_KEY,
    ALLOW_PRICING_OVERRIDE_KEY,
    ALLOW_REDACTION_OPT_OUT_KEY,
    // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
    key_or_team_metadata_flag_is_true,
};
use crate::api::request_metadata_safety::identity::stampable_key_hash;
// ast-grep-ignore: no-long-names - the B1104 helper keeps its published name
use crate::api::request_metadata_safety::strip::strip_untrusted_request_header_controls;
use crate::api::request_principal_metadata::PrincipalFacts;

use super::controls::{credential_fields, find_header};
use super::input::{IntakePrincipal, RequestFacts, text_map};
use super::json_ext::as_text;
use super::metadata_flow::headers_object;
use super::settings::{IntakeFlag, IntakeSettings};

const API_KEY_FIELD: &str = "api_key";
const URL_KEY: &str = "url";
const METHOD_KEY: &str = "method";
const HEADERS_KEY: &str = "headers";
const BODY_KEY: &str = "body";
const CREDENTIAL_FIELDS_KEY: &str = "credential_fields";
const ARRIVAL_TIME_KEY: &str = "arrival_time";
const USER_FIELD: &str = "user";
const X_API_KEY: &str = "x-api-key";
const X_LITELLM_API_KEY: &str = "x-litellm-api-key";
const AUTHORIZATION: &str = "authorization";

pub(super) struct HeaderStage {
    pub forwarded: ForwardedHeaders,
    pub safe: IndexMap<String, String>,
}

pub(super) fn prepare_headers(
    request: &RequestFacts,
    settings: &IntakeSettings,
    allow_opt_out: bool,
) -> HeaderStage {
    let authenticated_with_header =
        if find_header(request.headers.iter(), X_LITELLM_API_KEY).is_some() {
            Some(X_LITELLM_API_KEY)
        } else if find_header(request.headers.iter(), AUTHORIZATION).is_some() {
            Some(AUTHORIZATION)
        } else if find_header(request.headers.iter(), X_API_KEY).is_some() {
            Some(X_API_KEY)
        } else {
            None
        };
    let auth = HeaderAuth {
        litellm_key_header_name: settings.litellm_key_header_name.clone(),
        forward_provider_auth: settings.forward_provider_auth.0,
        authenticated_with_header: authenticated_with_header.map(str::to_owned),
    };
    let mut forwarded = clean_headers(&request.headers, &auth);
    // ast-grep-ignore: no-long-names - the B1104 helper keeps its published name
    strip_untrusted_request_header_controls(&mut forwarded, allow_opt_out);
    let safe = forwarded
        .iter()
        .filter(|(name, _)| {
            !request
                .excluded_header_names
                .iter()
                .any(|excluded| excluded.eq_ignore_ascii_case(name))
        })
        .map(|(name, value)| (name.clone(), value.logged().to_owned()))
        .collect();
    HeaderStage { forwarded, safe }
}

pub(super) fn forward_provider_key(data: &mut RequestData, forwarded: &ForwardedHeaders) {
    if let Some(value) = find_header(forwarded.iter(), X_API_KEY) {
        data.insert(
            API_KEY_FIELD.to_owned(),
            Json::Text(value.expose().to_owned()),
        );
    }
}

pub(super) fn proxy_server_request(
    request: &RequestFacts,
    safe: &IndexMap<String, String>,
    data: &RequestData,
    arrival_time: f64,
) -> Json {
    Json::Object(IndexMap::from([
        (URL_KEY.to_owned(), Json::Text(request.url.clone())),
        (METHOD_KEY.to_owned(), Json::Text(request.method.clone())),
        (HEADERS_KEY.to_owned(), headers_object(safe)),
        (BODY_KEY.to_owned(), Json::Null),
        (CREDENTIAL_FIELDS_KEY.to_owned(), credential_fields(data)),
        (
            ARRIVAL_TIME_KEY.to_owned(),
            serde_json::Number::from_f64(arrival_time).map_or(Json::Null, Json::Number),
        ),
    ]))
}

pub(super) fn apply_model_group_headers(
    data: &mut RequestData,
    principal: &IntakePrincipal,
    forwarded: &ForwardedHeaders,
    settings: &HeadersSettings,
    intake: &IntakeSettings,
) -> Result<(), RequestHeadersError> {
    let global_aliases = BTreeMap::new();
    let provider = UnresolvedProviderInference;
    let context = ModelAccessContext {
        view: None,
        global_model_aliases: &global_aliases,
        compaction: None,
        provider: &provider,
        max_recurse_depth: 0,
    };
    let service = RequestHeaders {
        settings,
        model_access: &context,
        limits: intake.limits,
        otel_enabled: intake.otel_enabled.0,
    };
    let team_aliases: BTreeMap<String, String> = text_map(principal.team_model_aliases.as_ref())
        .into_iter()
        .collect();
    let Some(group_headers) =
        service.model_group_headers(data, forwarded, &principal.facts, &team_aliases)?
    else {
        return Ok(());
    };
    let exposed = group_headers
        .iter()
        .map(|(name, value)| (name.clone(), Json::Text(value.expose().to_owned())))
        .collect();
    data.insert(HEADERS_KEY.to_owned(), Json::Object(exposed));
    Ok(())
}

pub(super) fn apply_user_projection(
    data: &mut RequestData,
    principal: &mut IntakePrincipal,
    user: Option<&str>,
    overwrite_user_with_key_hash: bool,
) {
    if let Some(user_value) = user {
        if principal.facts.end_user_id.is_none() {
            principal.facts.end_user_id = Some(user_value.to_owned());
        }
        if !data.contains_key(USER_FIELD) {
            data.insert(USER_FIELD.to_owned(), Json::Text(user_value.to_owned()));
        }
    }
    if overwrite_user_with_key_hash
        && let Some(hash) = stampable_key_hash(&metadata_principal(principal))
    {
        data.insert(USER_FIELD.to_owned(), Json::Text(hash));
    }
}

pub(super) fn metadata_principal(principal: &IntakePrincipal) -> MetadataPrincipal {
    MetadataPrincipal {
        api_key: principal.facts.api_key_hash.clone().map(SecretString::from),
        via_virtual_key: principal.via_virtual_key,
        metadata: Some(principal.facts.metadata.clone()),
        team_metadata: principal.facts.team_metadata.clone(),
    }
}

pub(super) fn effective_query(request: &RequestFacts) -> &[(String, String)] {
    if request.query_unavailable {
        &[]
    } else {
        &request.query
    }
}

pub(super) fn span_context_from_json(value: &Json) -> Option<SpanContext> {
    let (trace_id, is_valid) = match value {
        Json::Text(text) => (text.as_str(), true),
        Json::Object(fields) => {
            let trace_id = as_text(fields.get("trace_id")?)?;
            let is_valid = match fields.get("is_valid") {
                Some(Json::Bool(flag)) => *flag,
                Some(
                    Json::Null | Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_),
                )
                | None => true,
            };
            (trace_id, is_valid)
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => return None,
    };
    let parsed = u128::from_str_radix(&trace_id.to_ascii_lowercase(), 16).ok()?;
    Some(SpanContext {
        trace_id: parsed,
        is_valid,
    })
}

pub(super) struct PolicyFlags {
    pub mock: IntakeFlag,
    pub opt_out: IntakeFlag,
    pub pricing: IntakeFlag,
}

impl PolicyFlags {
    pub(super) fn new(facts: &PrincipalFacts) -> Self {
        let principal = MetadataPrincipal {
            api_key: None,
            via_virtual_key: false,
            metadata: Some(facts.metadata.clone()),
            team_metadata: facts.team_metadata.clone(),
        };
        Self {
            // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
            mock: IntakeFlag(key_or_team_metadata_flag_is_true(
                &principal,
                ALLOW_CLIENT_MOCK_RESPONSE_KEY,
            )),
            // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
            opt_out: IntakeFlag(key_or_team_metadata_flag_is_true(
                &principal,
                ALLOW_REDACTION_OPT_OUT_KEY,
            )),
            // ast-grep-ignore: no-long-names - the B1105 helper keeps its published name
            pricing: IntakeFlag(key_or_team_metadata_flag_is_true(
                &principal,
                ALLOW_PRICING_OVERRIDE_KEY,
            )),
        }
    }
}
