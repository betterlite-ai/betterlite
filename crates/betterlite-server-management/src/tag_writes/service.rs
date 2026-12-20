use std::collections::BTreeMap;

use betterlite_auth::auth_cache::keys::CacheKey;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use serde_json::Number;

use crate::scim_projections::timestamps::isoformat;
use crate::tag_writes::error::TagWriteError;
use crate::tag_writes::ports::{BudgetHandoff, DeploymentLookup, TagCacheEviction, TagStore};
use crate::tag_writes::records::{
    TagConfig, TagDeleteResponse, TagRecord, TagRequest, TagWriteResponse,
};

// update_tag and delete_tag answer a missing client with their own text, not new_tag's diagnostic.
pub const DATABASE_NOT_CONNECTED: &str = "Database not connected";

pub struct TagWriteService<'ports> {
    pub store: Option<&'ports dyn TagStore>,
    pub cache: &'ports dyn TagCacheEviction,
    pub deployments: &'ports dyn DeploymentLookup,
    pub budget: &'ports dyn BudgetHandoff,
    pub router_configured: bool,
}

impl TagWriteService<'_> {
    fn database(&self, detail: &str) -> Result<&dyn TagStore, TagWriteError> {
        self.store.ok_or_else(|| TagWriteError::Detail {
            detail: detail.to_owned(),
        })
    }

    // new_tag: existence, budget, model names, the tag row, both cache keys, then the deployments.
    pub async fn create(
        &self,
        request: &TagRequest,
        user_id: Option<&str>,
    ) -> Result<TagWriteResponse, TagWriteError> {
        let store = self.database(CommonProxyErrors::DbNotConnectedError.as_str())?;
        if !self.router_configured {
            return Err(TagWriteError::Detail {
                detail: CommonProxyErrors::NoLlmRouter.as_str().to_owned(),
            });
        }
        if store.find_tag(&request.name).await?.is_some() {
            return Err(TagWriteError::Detail {
                detail: format!("400: Tag {} already exists", request.name),
            });
        }
        let budget_id = self.budget.budget_for_tag(request, None, false).await?;
        let models = request.models.clone().unwrap_or_default();
        // _get_model_names logs its failure and answers an empty map, so the tag is still created
        let model_info = store.model_names(&models).await.unwrap_or_default();
        let data = create_data(request, &models, &model_info, budget_id, user_id);
        let row = store.create_tag(data).await?;
        let tag_key = CacheKey::Tag(&request.name).render();
        self.cache
            .evict(&[tag_key, CacheKey::TagRegistry.render()])
            .await;
        self.attach(store, &models, &request.name).await?;
        Ok(TagWriteResponse {
            message: format!("Tag {} created successfully", request.name),
            tag: tag_config(row, model_info),
        })
    }

    // update_tag: the budget handoff, model names, the tag row, then only the individual tag key.
    pub async fn update(&self, request: &TagRequest) -> Result<TagWriteResponse, TagWriteError> {
        let store = self.database(DATABASE_NOT_CONNECTED)?;
        let Some(existing) = store.find_tag(&request.name).await? else {
            return Err(TagWriteError::Detail {
                detail: format!("404: Tag {} not found", request.name),
            });
        };
        let cleared =
            request.supplied.contains("budget_duration") && request.budget_duration.is_none();
        let budget_id = self
            .budget
            .budget_for_tag(request, existing.budget_id.as_deref(), cleared)
            .await?;
        let models = request.models.clone().unwrap_or_default();
        let model_info = store.model_names(&models).await.unwrap_or_default();
        let mut data = tag_fields(request, &models, &model_info);
        if budget_id.as_deref() != existing.budget_id.as_deref() {
            data.insert(
                String::from("budget_id"),
                budget_id.map_or(JsonData::Null, JsonData::String),
            );
        }
        let Some(row) = store.update_tag(&request.name, data).await? else {
            return Err(TagWriteError::Detail {
                detail: format!("404: Tag {} not found", request.name),
            });
        };
        self.cache
            .evict(&[CacheKey::Tag(&request.name).render()])
            .await;
        Ok(TagWriteResponse {
            message: format!("Tag {} updated successfully", request.name),
            tag: tag_config(row, model_info),
        })
    }

    // delete_tag: the existence read, the delete, then both keys; deployment tags and the budget stay.
    pub async fn delete(&self, name: &str) -> Result<TagDeleteResponse, TagWriteError> {
        let store = self.database(DATABASE_NOT_CONNECTED)?;
        if store.find_tag(name).await?.is_none() {
            return Err(TagWriteError::Detail {
                detail: format!("404: Tag {name} not found"),
            });
        }
        if !store.delete_tag(name).await? {
            return Err(TagWriteError::Detail {
                detail: format!("the tag row {name} was not deleted"),
            });
        }
        let tag_key = CacheKey::Tag(name).render();
        self.cache
            .evict(&[tag_key, CacheKey::TagRegistry.render()])
            .await;
        Ok(TagDeleteResponse {
            message: format!("Tag {name} deleted successfully"),
        })
    }

    // asyncio.gather over every deployment a model lists; the first failure stops the rest.
    async fn attach(
        &self,
        store: &dyn TagStore,
        models: &[String],
        tag: &str,
    ) -> Result<(), TagWriteError> {
        let deployments = models
            .iter()
            .flat_map(|model| self.deployments.deployments_by_model(model));
        for deployment in deployments {
            // _add_tag_to_deployment raises its own HTTPException, and new_tag's catch keeps str(e)'s 500 prefix.
            attach_tag(store, &deployment.model_id, tag)
                .await
                .map_err(|inner| TagWriteError::Detail {
                    detail: format!("500: {}", inner.detail()),
                })?;
        }
        Ok(())
    }
}

// The fields both writes replace: description (null when omitted), models and the model_info text.
fn tag_fields(
    request: &TagRequest,
    models: &[String],
    model_info: &BTreeMap<String, String>,
) -> BTreeMap<String, JsonData> {
    let mut data = BTreeMap::new();
    data.insert(
        String::from("description"),
        request
            .description
            .clone()
            .map_or(JsonData::Null, JsonData::String),
    );
    data.insert(
        String::from("models"),
        JsonData::Array(models.iter().cloned().map(JsonData::String).collect()),
    );
    data.insert(
        String::from("model_info"),
        JsonData::String(
            serde_json::to_string(model_info).unwrap_or_else(|_error| String::from("{}")),
        ),
    );
    data
}

// The new tag row adds its name, a zero spend, the budget id and the caller's user id.
fn create_data(
    request: &TagRequest,
    models: &[String],
    model_info: &BTreeMap<String, String>,
    budget_id: Option<String>,
    user_id: Option<&str>,
) -> BTreeMap<String, JsonData> {
    let mut data = tag_fields(request, models, model_info);
    data.extend([
        (
            String::from("tag_name"),
            JsonData::String(request.name.clone()),
        ),
        (
            String::from("spend"),
            Number::from_f64(0.0_f64).map_or(JsonData::Null, JsonData::Number),
        ),
        (
            String::from("budget_id"),
            budget_id.map_or(JsonData::Null, JsonData::String),
        ),
        (
            String::from("created_by"),
            user_id.map_or(JsonData::Null, |id| JsonData::String(id.to_owned())),
        ),
    ]);
    data
}

fn tag_config(record: TagRecord, model_info: BTreeMap<String, String>) -> TagConfig {
    TagConfig {
        name: record.tag_name,
        description: record.description,
        models: record.models,
        model_info,
        created_at: isoformat(record.created_at),
        updated_at: isoformat(record.updated_at),
        created_by: record.created_by,
    }
}

// _add_tag_to_deployment: the stored litellm_params gain the tag, and encrypted values stay encrypted.
async fn attach_tag(store: &dyn TagStore, model_id: &str, tag: &str) -> Result<(), TagWriteError> {
    let Some(stored) = store.model_params(model_id).await? else {
        return Err(TagWriteError::Detail {
            detail: format!("404: Model {model_id} not found in database"),
        });
    };
    let params = params_object(stored)?;
    let tagged = tagged_params(params, tag)?;
    let encoded =
        serde_json::to_string(&JsonData::Object(tagged)).map_err(TagWriteError::Encode)?;
    store
        .store_model_params(model_id, JsonData::String(encoded))
        .await
}

// Prisma hands the column back parsed or as text; anything but an object is betterlite's own 500.
fn params_object(stored: JsonData) -> Result<BTreeMap<String, JsonData>, TagWriteError> {
    let parsed = if let JsonData::String(text) = stored {
        serde_json::from_str::<JsonData>(&text).map_err(TagWriteError::Decode)?
    } else {
        stored
    };
    let JsonData::Object(params) = parsed else {
        return Err(TagWriteError::Detail {
            detail: String::from("the stored litellm_params is not an object"),
        });
    };
    Ok(params)
}

// The tags key defaults to an empty list, and a present tag is kept instead of appended twice.
fn tagged_params(
    mut params: BTreeMap<String, JsonData>,
    tag: &str,
) -> Result<BTreeMap<String, JsonData>, TagWriteError> {
    let mut tags = match params.remove("tags") {
        None | Some(JsonData::Null) => Vec::new(),
        Some(JsonData::Array(tags)) => tags,
        Some(other) => {
            params.insert(String::from("tags"), other);
            return Err(TagWriteError::Detail {
                detail: String::from("the stored litellm_params tags is not a list"),
            });
        }
    };
    let entry = JsonData::String(tag.to_owned());
    if !tags.contains(&entry) {
        tags.push(entry);
    }
    params.insert(String::from("tags"), JsonData::Array(tags));
    Ok(params)
}
