use std::collections::BTreeMap;

use betterlite_anthropic::headers::catalog::{
    ModelListResponse, ModelRecord, anthropic_model_list_response, model_created_at,
};
use betterlite_auth::auth_context_sources::claude::ClaudeNameSources;
use betterlite_auth::auth_context_sources::claude_view::claude_code_view_ids;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use betterlite_router::deployment_catalog::scope::litellm_model;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use num_traits::ToPrimitive as _;
use serde::Serialize;

use super::ViewError;
use crate::model_listing::ModelListingError;
use crate::model_listing::display_names::configured_display_names;
use crate::model_listing::info::{
    ModelInfoRequest, ModelInfoResponse, ModelInfoSources, create_model_info_response,
};

#[derive(Serialize)]
pub struct ModelList {
    data: Vec<ModelInfoResponse>,
    object: &'static str,
}

pub fn list(
    entries: &[(String, String)],
    sources: &ModelInfoSources<'_>,
    include_metadata: bool,
    fallback_type: Option<&str>,
) -> Result<ModelList, ModelListingError> {
    let mut data = Vec::with_capacity(entries.len());
    for (response, lookup) in entries {
        let request = ModelInfoRequest {
            model_id: lookup,
            provider: "openai",
            include_metadata,
            fallback_type,
        };
        let mut row = create_model_info_response(&request, sources)?;
        row.id.clone_from(response);
        data.push(row);
    }
    Ok(ModelList {
        data,
        object: "list",
    })
}

pub fn retrieve(
    ids: (String, String),
    lookup: &CatalogLookup<'_>,
    resolution: &ResolutionContext<'_>,
    sources: &ModelInfoSources<'_>,
) -> Result<Option<ModelInfoResponse>, ViewError> {
    let (response, model_id) = ids;
    let Some(deployment) = lookup.deployment_by_group_name(&model_id)? else {
        return Ok(None);
    };
    let provider = resolve(
        &ResolutionRequest {
            model: litellm_model(deployment),
            custom_llm_provider: None,
            api_key: None,
            api_base: None,
        },
        resolution,
    )?;
    let request = ModelInfoRequest {
        model_id: &model_id,
        provider: provider.provider.slug(),
        include_metadata: false,
        fallback_type: None,
    };
    let mut row = create_model_info_response(&request, sources)?;
    row.id = response;
    Ok(Some(row))
}

pub struct Client<'view> {
    pub headers: &'view BTreeMap<String, String>,
    pub names: ClaudeNameSources<'view>,
}

impl ModelList {
    pub fn anthropic(
        self,
        entries: &[(String, String)],
        client: &Client<'_>,
        sources: &ModelInfoSources<'_>,
        lookup: Option<&CatalogLookup<'_>>,
    ) -> Result<ModelListResponse, ViewError> {
        let mut info = BTreeMap::<String, JsonObject>::new();
        if let Some(router) = lookup {
            for (_, key) in entries {
                if let Some(row) = router.deployment_by_group_name(key)? {
                    info.insert(key.clone(), row.model_info.clone());
                }
            }
        }
        let display = configured_display_names(entries, &info);
        let records = self
            .data
            .into_iter()
            .map(|row| ModelRecord {
                id: row.id,
                max_input_tokens: row.max_input_tokens,
                max_output_tokens: row.max_output_tokens,
            })
            .collect::<Vec<_>>();
        let limits = records
            .iter()
            .map(|row| {
                let tokens = row.max_input_tokens.and_then(|limit| limit.to_f64());
                (row.id.clone(), tokens)
            })
            .collect::<Vec<_>>();
        let ids = claude_code_view_ids(&limits, client.headers, &client.names);
        let created = model_created_at(sources.created_at)?;
        Ok(anthropic_model_list_response(
            &records, &display, &ids, &created,
        ))
    }
}
