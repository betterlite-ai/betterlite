use betterlite_auth::sso_types::records::{
    MicrosoftGraphGroupResponse, MicrosoftServicePrincipalTeam,
};
use betterlite_config::microsoft_group_sync::Settings as GraphSettings;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::url_policy::origin::assert_same_origin;
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};

use super::MAX_GRAPH_API_PAGES;
use super::decode::{
    ServicePrincipalGroupPage, decode_microsoft_graph_page, decode_service_principal_page,
    directory_group_ids,
};
use super::defaults::TeamDefaults;
use super::error::GraphSyncError;
use super::teams::{SsoTeamService, create_litellm_teams_from_service_principal_team_ids};

// one Microsoft SSO sign-in's Graph reads and the teams they create, with the configured endpoint and defaults
pub struct GraphSync<'sync> {
    pub transport: &'sync ProxiedClient,
    pub settings: &'sync GraphSettings,
    pub defaults: Option<TeamDefaults<'sync>>,
    pub teams: &'sync dyn SsoTeamService,
}

impl GraphSync<'_> {
    // get_user_groups_from_graph_api: any failure logs and answers an empty membership, team writes included
    pub async fn get_user_groups_from_graph_api(
        &self,
        access_token: Option<&SecretString>,
    ) -> Vec<String> {
        match self.collect_user_groups(access_token).await {
            Ok(group_ids) => group_ids,
            Err(error) => {
                tracing::error!("Error getting user groups from Microsoft Graph API: {error}");
                Vec::new()
            }
        }
    }

    async fn collect_user_groups(
        &self,
        access_token: Option<&SecretString>,
    ) -> Result<Vec<String>, GraphSyncError> {
        let mut assigned_ids = Vec::new();
        if let Some(service_principal_id) = self.settings.service_principal_id.as_deref() {
            let (group_ids, teams) = get_group_ids_from_service_principal(
                self.transport,
                &self.settings.graph_api_base_url,
                service_principal_id,
                access_token,
            )
            .await?;
            tracing::debug!(?group_ids, "Service principal group IDs");
            assigned_ids = group_ids;
            if !assigned_ids.is_empty() {
                create_litellm_teams_from_service_principal_team_ids(
                    &teams,
                    self.teams,
                    self.defaults,
                )
                .await?;
            }
        }
        let mut group_ids = self.membership_group_ids(access_token).await?;
        if !assigned_ids.is_empty() {
            group_ids.retain(|group_id| {
                assigned_ids
                    .iter()
                    .flatten()
                    .any(|assigned| assigned == group_id)
            });
        }
        Ok(group_ids)
    }

    async fn membership_group_ids(
        &self,
        access_token: Option<&SecretString>,
    ) -> Result<Vec<String>, GraphSyncError> {
        let mut group_ids = Vec::new();
        let mut next_link = Some(format!("{}/me/memberOf", self.settings.graph_api_base_url));
        let mut page_count = 0_usize;
        while let Some(url) = next_link.take() {
            if page_count >= MAX_GRAPH_API_PAGES {
                tracing::warn!(
                    limit = MAX_GRAPH_API_PAGES,
                    "Reached maximum page limit. Some groups may not be included."
                );
                break;
            }
            let (page_group_ids, link) = fetch_and_parse_groups(
                self.transport,
                &self.settings.graph_api_base_url,
                &url,
                access_token,
            )
            .await?;
            group_ids.extend(page_group_ids);
            next_link = link;
            page_count = page_count.saturating_add(1);
        }
        Ok(group_ids)
    }
}

// fetch_and_parse_groups: one page's ids and its @odata.nextLink, with the origin checked before the Bearer leaves
pub async fn fetch_and_parse_groups(
    transport: &ProxiedClient,
    base_url: &str,
    url: &str,
    access_token: Option<&SecretString>,
) -> Result<(Vec<String>, Option<String>), GraphSyncError> {
    assert_same_origin(url, base_url)?;
    let mut headers = HeaderMap::new();
    if let Some(token) = access_token {
        let authorization = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
            .map_err(GraphSyncError::Header)?;
        headers.insert(AUTHORIZATION, authorization);
    }
    let body = send_graph_request(transport, url, headers).await?;
    let response: MicrosoftGraphGroupResponse = decode_microsoft_graph_page(&body)?;
    let group_ids = directory_group_ids(&response);
    Ok((group_ids, response.odata_next_link))
}

// ast-grep-ignore: no-long-names - LiteLLM names this method
pub async fn get_group_ids_from_service_principal(
    transport: &ProxiedClient,
    base_url: &str,
    service_principal_id: &str,
    access_token: Option<&SecretString>,
) -> Result<(Vec<Option<String>>, Vec<MicrosoftServicePrincipalTeam>), GraphSyncError> {
    let mut group_ids = Vec::new();
    let mut teams = Vec::new();
    let mut next_link = Some(format!(
        "{base_url}/servicePrincipals/{service_principal_id}/appRoleAssignedTo"
    ));
    let mut page_count = 0_usize;
    while let Some(url) = next_link.take() {
        if page_count >= MAX_GRAPH_API_PAGES {
            tracing::warn!(
                limit = MAX_GRAPH_API_PAGES,
                "Reached maximum page limit. Some service principal group assignments may not be included."
            );
            break;
        }
        let page = assignment_page(transport, base_url, &url, access_token).await?;
        group_ids.extend(page.group_ids);
        teams.extend(page.teams);
        next_link = page.odata_next_link;
        page_count = page_count.saturating_add(1);
    }
    Ok((group_ids, teams))
}

async fn assignment_page(
    transport: &ProxiedClient,
    base_url: &str,
    url: &str,
    access_token: Option<&SecretString>,
) -> Result<ServicePrincipalGroupPage, GraphSyncError> {
    assert_same_origin(url, base_url)?;
    let mut headers = HeaderMap::new();
    if let Some(token) = access_token {
        let authorization = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
            .map_err(GraphSyncError::Header)?;
        headers.insert(AUTHORIZATION, authorization);
    }
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    let body = send_graph_request(transport, url, headers).await?;
    decode_service_principal_page(&body)
}

// the status is ignored on purpose: the source parses the body as JSON first, whatever Graph answered
async fn send_graph_request(
    transport: &ProxiedClient,
    url: &str,
    headers: HeaderMap,
) -> Result<Vec<u8>, GraphSyncError> {
    let request = transport
        .client
        .get(url)
        .headers(headers)
        .build()
        .map_err(|source| GraphSyncError::Transport(HttpError::Request(source)))?;
    let response = transport
        .execute_buffered(request, transport.limits.body_bytes)
        .await
        .map_err(GraphSyncError::Transport)?;
    Ok(response.body)
}
