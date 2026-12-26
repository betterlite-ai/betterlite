use async_trait::async_trait;
use betterlite_core::api::container_ownership::errors::ContainerListError;
use betterlite_core::api::container_ownership::list::list_owned_containers;
use betterlite_core::api::container_ownership::record::record_container_owner;
use betterlite_core::api::container_ownership::repository::ContainerObjectTable;
use betterlite_core::api::container_ownership::{
    ContainerCaller, ContainerListPage, ContainerListSource,
};
use betterlite_core::api::response_id_traversal::record::Record;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::decisions::Json as RecordJson;
use betterlite_prompts::arguments::json::Object as JsonObject;
use indexmap::IndexMap;

use super::error::{ContainerRouteError, OwnerError};
use super::ports::{ContainerOwners, ContainerPages, OwnedList};
use crate::api::container_file_requests::ports::OwnershipAccess;
use crate::auth::auth_identity::AuthContext;

// the production ContainerOwners shares B3371's ownership value, so a recorded owner is the one the access check reads
#[async_trait]
impl<Rows> ContainerOwners for OwnershipAccess<Rows>
where
    Rows: ContainerObjectTable,
{
    async fn list_owned(
        &self,
        pages: &dyn ContainerPages,
        list: OwnedList<'_>,
    ) -> Result<JsonObject, ContainerRouteError> {
        let caller = ContainerCaller {
            principal: Some(&list.caller.principal),
            custom_llm_provider: list.provider,
        };
        let source = PageSource { pages };
        let listed =
            list_owned_containers(&self.ownership, &source, list.after, list.limit, caller).await;
        let page = match listed {
            Ok(page) => page,
            Err(ContainerListError::Ownership(error)) => {
                return Err(ContainerRouteError::Access(error));
            }
            Err(ContainerListError::Fetch(error)) => return Err(error),
            Err(ContainerListError::InvalidLimit { limit }) => {
                return Err(ContainerRouteError::Limit { limit });
            }
        };
        Ok(transcode(&page)?)
    }

    async fn record_owner(
        &self,
        reply: &JsonObject,
        caller: &AuthContext,
        provider: &str,
    ) -> Result<JsonObject, OwnerError> {
        let response = Record::from_json(transcode::<JsonObject, RecordJson>(reply)?);
        let container_caller = ContainerCaller {
            principal: Some(&caller.principal),
            custom_llm_provider: provider,
        };
        record_container_owner(&self.ownership, &response, container_caller).await?;
        Ok(reply.clone())
    }
}

// the route's fetch_page as the upstream list list_owned_containers pages through
struct PageSource<'pages> {
    pages: &'pages dyn ContainerPages,
}

impl ContainerListSource for PageSource<'_> {
    type Failure = ContainerRouteError;

    async fn fetch_page(
        &self,
        after: Option<&str>,
        limit: i64,
    ) -> Result<ContainerListPage, ContainerRouteError> {
        let fields = self
            .pages
            .fetch_page(after.map(str::to_owned), Some(limit))
            .await?;
        Ok(list_page(transcode(&fields)?))
    }
}

// ContainerListPage's derived decode reads numbers inside data as maps under arbitrary_precision, so the items go through Record::from_json
fn list_page(mut fields: IndexMap<String, RecordJson>) -> ContainerListPage {
    let data = match fields.shift_remove("data") {
        Some(RecordJson::List(items)) => items.into_iter().map(Record::from_json).collect(),
        Some(
            RecordJson::Null
            | RecordJson::Bool(_)
            | RecordJson::Number(_)
            | RecordJson::Text(_)
            | RecordJson::Object(_),
        )
        | None => Vec::new(),
    };
    let first_id = page_text(fields.shift_remove("first_id"));
    let last_id = page_text(fields.shift_remove("last_id"));
    let has_more = matches!(
        fields.shift_remove("has_more"),
        Some(RecordJson::Bool(true))
    );
    ContainerListPage {
        data,
        first_id,
        last_id,
        has_more,
        extra: fields,
    }
}

fn page_text(value: Option<RecordJson>) -> Option<String> {
    match value {
        Some(RecordJson::Text(text)) => Some(text),
        Some(
            RecordJson::Null
            | RecordJson::Bool(_)
            | RecordJson::Number(_)
            | RecordJson::List(_)
            | RecordJson::Object(_),
        )
        | None => None,
    }
}
