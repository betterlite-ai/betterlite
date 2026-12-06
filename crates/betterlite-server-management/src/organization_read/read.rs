use async_trait::async_trait;
use axum::Json as AxumJson;
use axum::response::{IntoResponse, Response};
use betterlite_models::decisions::Json;
use betterlite_server_base::error_body::{AuthenticationFailure, authentication_error};
use serde::Serialize;

use crate::member_request_contracts::organization::OrganizationTableWithMembers;
use crate::organization_read::access::{OrgAccessCheck, OrganizationAccessFailure};
use crate::organization_read::caller::OrganizationCaller;
use crate::organization_read::error::OrganizationReadError;
use crate::organization_read::filter::ListFilter;
use crate::organization_read::projection::{RawOrganization, redact_member_passwords};
use crate::organization_read::query::{OrganizationQuery, OrganizationScope};
use crate::organization_read::request::{
    OrganizationRequest, decode_info_query, decode_list_query,
};

// every row read the three handlers make from the organization tables
#[async_trait]
pub trait OrganizationReadStore: Send + Sync {
    async fn membership_organization_ids(
        &self,
        user_id: Option<&str>,
    ) -> Result<Vec<String>, OrganizationReadError>;

    async fn find_organizations(
        &self,
        query: &OrganizationQuery,
    ) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError>;

    async fn find_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTableWithMembers>, OrganizationReadError>;

    async fn find_organizations_by_ids(
        &self,
        organization_ids: &[String],
    ) -> Result<Vec<RawOrganization>, OrganizationReadError>;
}

async fn verify_access(
    access: &dyn OrgAccessCheck,
    organization_id: &str,
) -> Result<(), OrganizationReadError> {
    match access.verify(organization_id).await {
        Ok(()) => Ok(()),
        Err(OrganizationAccessFailure::Denied) => Err(OrganizationReadError::AccessDenied),
        Err(OrganizationAccessFailure::Unavailable) => {
            Err(OrganizationReadError::AccessUnavailable)
        }
    }
}

pub async fn list_organizations(
    store: &dyn OrganizationReadStore,
    caller: &OrganizationCaller,
    filter: &ListFilter,
) -> Result<Vec<OrganizationTableWithMembers>, OrganizationReadError> {
    let mut rows = if caller.admin_view {
        let scope = match filter.organization_id.as_deref() {
            Some(organization_id) => OrganizationScope::Exact(organization_id.to_owned()),
            None => OrganizationScope::All,
        };
        let query = OrganizationQuery {
            scope,
            alias: filter.organization_alias.clone(),
        };
        store.find_organizations(&query).await?
    } else {
        let memberships = store
            .membership_organization_ids(caller.user_id.as_deref())
            .await?;
        if memberships.is_empty() {
            return Ok(Vec::new());
        }
        let scope = match filter.organization_id.as_deref() {
            Some(organization_id) => {
                if !memberships
                    .iter()
                    .any(|membership| membership == organization_id)
                {
                    return Ok(Vec::new());
                }
                OrganizationScope::Exact(organization_id.to_owned())
            }
            None => OrganizationScope::In(memberships),
        };
        let query = OrganizationQuery {
            scope,
            alias: filter.organization_alias.clone(),
        };
        store.find_organizations(&query).await?
    };
    for row in &mut rows {
        redact_member_passwords(row);
    }
    Ok(rows)
}

pub async fn organization_info(
    store: &dyn OrganizationReadStore,
    access: &dyn OrgAccessCheck,
    organization_id: &str,
) -> Result<OrganizationTableWithMembers, OrganizationReadError> {
    verify_access(access, organization_id).await?;
    let Some(mut row) = store.find_organization(organization_id).await? else {
        return Err(OrganizationReadError::NotFound);
    };
    redact_member_passwords(&mut row);
    Ok(row)
}

pub async fn deprecated_organization_info(
    store: &dyn OrganizationReadStore,
    access: &dyn OrgAccessCheck,
    organization_ids: &[String],
) -> Result<Vec<RawOrganization>, OrganizationReadError> {
    if organization_ids.is_empty() {
        return Err(OrganizationReadError::EmptyOrganizations);
    }
    for organization_id in organization_ids {
        verify_access(access, organization_id).await?;
    }
    store.find_organizations_by_ids(organization_ids).await
}

fn rendered<T: Serialize>(result: Result<T, OrganizationReadError>) -> Response {
    match result {
        Ok(value) => AxumJson(value).into_response(),
        Err(error) => error.into_response(),
    }
}

pub async fn list_response(
    store: Option<&dyn OrganizationReadStore>,
    caller: Option<&OrganizationCaller>,
    raw_query: Option<&str>,
) -> Response {
    let Some(caller) = caller else {
        return authentication_error(&AuthenticationFailure::Missing);
    };
    let filter = decode_list_query(raw_query);
    let Some(store) = store else {
        return OrganizationReadError::DatabaseNotConnected.into_response();
    };
    rendered(list_organizations(store, caller, &filter).await)
}

pub async fn info_get_response(
    store: Option<&dyn OrganizationReadStore>,
    access: &dyn OrgAccessCheck,
    caller: Option<&OrganizationCaller>,
    raw_query: Option<&str>,
) -> Response {
    if caller.is_none() {
        return authentication_error(&AuthenticationFailure::Missing);
    }
    match (decode_info_query(raw_query), store) {
        (Ok(query), Some(store)) => {
            rendered(organization_info(store, access, &query.organization_id).await)
        }
        (Ok(_query), None) => OrganizationReadError::DatabaseNotConnected.into_response(),
        (Err(error), _store) => error.into_response(),
    }
}

pub async fn info_post_response(
    store: Option<&dyn OrganizationReadStore>,
    access: &dyn OrgAccessCheck,
    caller: Option<&OrganizationCaller>,
    body: &Json,
) -> Response {
    if caller.is_none() {
        return authentication_error(&AuthenticationFailure::Missing);
    }
    let request = match OrganizationRequest::decode(body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };
    let Some(store) = store else {
        return OrganizationReadError::DatabaseNotConnected.into_response();
    };
    match deprecated_organization_info(store, access, &request.organizations).await {
        Ok(rows) => AxumJson(rows).into_response(),
        Err(error) => error.into_response(),
    }
}
