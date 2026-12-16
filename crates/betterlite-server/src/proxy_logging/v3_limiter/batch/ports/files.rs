use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::entity_model_access::{
    error::EntityModelAccessError, key::can_key_call_model,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::database_reencryption::DEFAULT_RECURSE_DEPTH;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::batch_input_accounting::error::{BatchHttpError, BatchManagedFileError};
use betterlite_core::api::batch_input_accounting::ports::{
    BatchAccessCheck, BatchFileFetch, BatchFileRequest, BatchFileSource, BatchKeyGrant,
    BatchModelAccess, BatchTeamLookup,
};
use betterlite_env::EnvError;
use betterlite_http::{error::HttpError, proxy::ProxiedClient};
use betterlite_models::{decisions::Json, model_registration::JsonObject};
use betterlite_openai::files::error::FilesError;
use betterlite_openai::files::records::FileContentRequest;
use betterlite_openai::files::{ClientArgs, FilesApi, get_openai_client, select_client};
use indexmap::IndexMap;
use secrecy::SecretString;
use std::{collections::BTreeMap, convert::Infallible, sync::Arc};
use uuid::Uuid;
#[derive(Debug, thiserror::Error)]
pub enum FileSourceError {
    #[error(transparent)]
    Files(#[from] FilesError),
    #[error(transparent)]
    Policy(#[from] EnvError),
    #[error("the outbound HTTP client for batch input file reads is unavailable")]
    Client(#[from] HttpError),
    #[error("the batch file fetch parameter `{field}` has the wrong type or value")]
    InvalidParameter { field: &'static str },
}
#[derive(Default)]
pub struct ProviderFileSource {
    trust: ProxyTrust,
}
const fn http_failure(status: u16, message: String) -> BatchFileFetch {
    BatchFileFetch::Http(BatchHttpError {
        status,
        detail: Json::Text(message),
    })
}
type FetchResult = Result<BatchFileFetch, FileSourceError>;
#[async_trait]
impl BatchFileSource for ProviderFileSource {
    type Error = FileSourceError;
    async fn fetch(&self, request: BatchFileRequest<'_>) -> FetchResult {
        let BatchFileRequest::Provider {
            file_id, params, ..
        } = request
        else {
            return Ok(BatchFileFetch::ManagedUnavailable(
                BatchManagedFileError::HookMissing,
            ));
        };
        let provider = match optional_text(params, "custom_llm_provider") {
            Ok(Some(value)) => value,
            Ok(None) => String::from("openai"),
            Err(error) => return Ok(http_failure(400, error.to_string())),
        };
        if provider != "openai" {
            return Ok(http_failure(400, format!("unsupported `{provider}`")));
        }
        let Ok(args) = client_args(params) else {
            return Ok(http_failure(400, String::from("invalid batch file args")));
        };
        let policy = ProxyPolicy::resolve(&self.trust, &BTreeMap::new())?;
        let client = ProxiedClient::outbound(&Arc::new(policy))?;
        let files_client = select_client(get_openai_client(args, None, true)?, true)?;
        let api = FilesApi {
            transport: client,
            boundaries: Uuid::new_v4,
        };
        let content_request = FileContentRequest {
            file_id: file_id.to_owned(),
            extra_headers: IndexMap::new(),
            extra_body: IndexMap::new(),
            timeout: None,
        };
        match api.file_content(&files_client, &content_request).await {
            Ok(content) => Ok(BatchFileFetch::Content(content.body)),
            Err(FilesError::Status(error)) => Ok(http_failure(error.status, error.message)),
            Err(error) => Ok(http_failure(400, error.to_string())),
        }
    }
}
pub(crate) fn client_args(params: &JsonObject) -> Result<ClientArgs, FileSourceError> {
    Ok(ClientArgs {
        api_key: optional_text(params, "api_key")?.map(SecretString::from),
        api_base: optional_text(params, "api_base")?,
        timeout: None,
        max_retries: None,
        organization: optional_text(params, "organization")?,
    })
}
pub(crate) type TextResult = Result<Option<String>, FileSourceError>;
pub(crate) fn optional_text(params: &JsonObject, field: &'static str) -> TextResult {
    match params.get(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(text)) if text.is_empty() => Ok(None),
        Some(Json::Text(text)) => Ok(Some(text.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(FileSourceError::InvalidParameter { field })
        }
    }
}
type Caller = UserAPIKeyAuth;
type AccessResult = Result<BatchAccessCheck, Infallible>;
type GrantResult = Result<BatchKeyGrant, Infallible>;
type TeamResult = Result<BatchTeamLookup<()>, Infallible>;
pub struct KeyModelAccess;
#[async_trait]
impl BatchModelAccess for KeyModelAccess {
    type Team = ();
    type Error = Infallible;
    fn database_available(&self) -> bool {
        false
    }
    async fn team(&self, _team_id: &str) -> TeamResult {
        Ok(BatchTeamLookup::Failed)
    }
    async fn team_can_access(&self, _: &str, _: &Caller, _: &Self::Team) -> AccessResult {
        Ok(BatchAccessCheck::Failed {
            message: "team model access is unavailable without a database".to_owned(),
        })
    }
    async fn key_group_grants(&self, _: &str, _: &Caller, _: &Self::Team) -> GrantResult {
        Ok(BatchKeyGrant::Denied)
    }
    async fn member_can_access(&self, _: &str, _: &Caller, _: &Self::Team) -> AccessResult {
        Ok(BatchAccessCheck::Allowed)
    }
    async fn key_can_call(&self, model: &str, caller: &Caller) -> AccessResult {
        let requested = RequestedModels::One(model.to_owned());
        let aliases = BTreeMap::new();
        let context = ModelAccessContext {
            view: None,
            global_model_aliases: &aliases,
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: DEFAULT_RECURSE_DEPTH,
        };
        let check = can_key_call_model(&requested, caller, &context, None).await;
        Ok(match check {
            Ok(()) => BatchAccessCheck::Allowed,
            Err(EntityModelAccessError::Denied(denial)) => BatchAccessCheck::Denied {
                message: denial.as_proxy_exception().message.clone(),
            },
            Err(error) => BatchAccessCheck::Failed {
                message: error.to_string(),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{FileSourceError, KeyModelAccess, ProviderFileSource, client_args, optional_text};
    use betterlite_core::api::batch_input_accounting::ports::{
        BatchFileFetch, BatchFileRequest, BatchFileSource, BatchKeyGrant, BatchModelAccess,
        BatchTeamLookup,
    };
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use secrecy::ExposeSecret as _;

    fn fields(entries: &[(&str, Json)]) -> JsonObject {
        entries
            .iter()
            .map(|(key, value)| (String::from(*key), value.clone()))
            .collect()
    }

    #[test]
    fn batch_limiter_optional_file_text_handles_missing_null_empty_and_text() {
        let empty = fields(&[("empty", Json::Text(String::new()))]);
        let null = fields(&[("null", Json::Null)]);
        let text = fields(&[("text", Json::Text(String::from("value")))]);
        assert_eq!(optional_text(&empty, "missing").unwrap(), None);
        assert_eq!(optional_text(&null, "null").unwrap(), None);
        assert_eq!(optional_text(&empty, "empty").unwrap(), None);
        assert_eq!(
            optional_text(&text, "text").unwrap(),
            Some(String::from("value"))
        );
    }

    #[test]
    fn batch_limiter_rejects_non_text_file_parameters() {
        let params = fields(&[("api_key", Json::Bool(true))]);
        assert!(matches!(
            optional_text(&params, "api_key"),
            Err(FileSourceError::InvalidParameter { field: "api_key" })
        ));
        assert!(matches!(
            client_args(&params),
            Err(FileSourceError::InvalidParameter { .. })
        ));
    }

    #[test]
    fn batch_limiter_reads_file_client_arguments() {
        let params = fields(&[
            ("api_key", Json::Text(String::from("secret"))),
            ("api_base", Json::Text(String::from("https://api.example"))),
            ("organization", Json::Text(String::from("org"))),
        ]);
        let args = client_args(&params).unwrap();
        assert_eq!(args.api_base.as_deref(), Some("https://api.example"));
        assert_eq!(args.organization.as_deref(), Some("org"));
        assert_eq!(args.api_key.unwrap().expose_secret(), "secret");
    }

    #[tokio::test]
    async fn batch_limiter_file_source_answers_managed_and_unsupported_provider_requests() {
        let source = ProviderFileSource::default();
        let auth = super::UserAPIKeyAuth::construct(super::AuthInput::Dict(
            serde_json::from_str(r#"{"api_key":"key"}"#).unwrap(),
        ))
        .unwrap();
        let managed = source
            .fetch(BatchFileRequest::Managed {
                file_id: "file-1",
                caller: &auth,
            })
            .await
            .unwrap();
        assert_eq!(
            managed,
            BatchFileFetch::ManagedUnavailable(super::BatchManagedFileError::HookMissing)
        );

        let params = fields(&[("custom_llm_provider", Json::Text(String::from("azure")))]);
        let unsupported = source
            .fetch(BatchFileRequest::Provider {
                file_id: "file-1",
                params: &params,
                caller: None,
            })
            .await
            .unwrap();
        assert!(matches!(unsupported, BatchFileFetch::Http(error) if error.status == 400));
    }

    #[tokio::test]
    async fn batch_limiter_model_access_reports_database_and_fallback_decisions() {
        let access = KeyModelAccess;
        assert!(!access.database_available());
        assert!(matches!(
            access.team("team").await.unwrap(),
            BatchTeamLookup::Failed
        ));
        let auth: super::UserAPIKeyAuth = super::UserAPIKeyAuth::construct(super::AuthInput::Dict(
            serde_json::from_str(r#"{"api_key":"key"}"#).unwrap(),
        ))
        .unwrap();
        assert!(matches!(
            access.key_group_grants("model", &auth, &()).await.unwrap(),
            BatchKeyGrant::Denied
        ));
        assert!(matches!(
            access.member_can_access("model", &auth, &()).await.unwrap(),
            super::BatchAccessCheck::Allowed
        ));
        assert!(matches!(
            access.team_can_access("model", &auth, &()).await.unwrap(),
            super::BatchAccessCheck::Failed { .. }
        ));
        assert!(matches!(
            access.key_can_call("model", &auth).await.unwrap(),
            super::BatchAccessCheck::Allowed
        ));
    }
}
