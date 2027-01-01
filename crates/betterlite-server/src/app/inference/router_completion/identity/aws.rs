use betterlite_bedrock::aws_endpoints::live_reads::AttemptKeys;
use betterlite_config::sections::bedrock_settings::SessionTagValue;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_router::model_group_info::error::GroupInfoError;
use betterlite_router::model_group_info::fields::text_list;
use secrecy::SecretString;
use thiserror::Error;

const DROP_LIST: &str = "additional_drop_params";
const SESSION_TAGS: &str = "aws_session_tags";

// each message names the field and never its value, since the field can hold a secret
#[derive(Debug, Error)]
pub(in crate::app::inference::router_completion) enum AwsParameterError {
    #[error("{field} must be a string")]
    Text { field: &'static str },
    #[error("additional_drop_params must be a list of strings")]
    DropList(#[source] Box<GroupInfoError>),
    #[error("aws_session_tags must be session tags")]
    SessionTags(#[source] serde_json::Error),
}

// the merged request of one attempt and the drop list it applies
struct Merged<'request> {
    request: &'request JsonObject,
    dropped: Vec<String>,
}

impl Merged<'_> {
    fn text(&self, field: &'static str) -> Result<Option<String>, AwsParameterError> {
        let listed = self.dropped.iter().any(|name| name == field);
        match self.request.get(field).filter(|_| !listed) {
            None | Some(Json::Null) => Ok(None),
            Some(Json::Text(value)) => Ok(Some(value.clone())),
            Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
                Err(AwsParameterError::Text { field })
            }
        }
    }

    fn tags(&self) -> Result<Option<SessionTagValue>, AwsParameterError> {
        let listed = self.dropped.iter().any(|name| name == SESSION_TAGS);
        let Some(value) = self.request.get(SESSION_TAGS).filter(|_| !listed) else {
            return Ok(None);
        };
        let written = serde_json::to_string(value).map_err(AwsParameterError::SessionTags)?;
        serde_json::from_str(&written)
            .map(Some)
            .map_err(AwsParameterError::SessionTags)
    }
}

// router.py merges the kwargs over the row, so the kwargs' drop list replaces the row's, and an empty list drops nothing
pub(super) fn attempt_keys(
    request: &JsonObject,
    row: &ChatDeployment,
) -> Result<AttemptKeys, AwsParameterError> {
    let dropped = match request.get(DROP_LIST) {
        None | Some(Json::Null) => row.drop_policy.additional_drop_params.clone(),
        Some(list) => text_list(list, DROP_LIST)
            .map_err(|error| AwsParameterError::DropList(Box::new(error)))?,
    };
    let merged = Merged { request, dropped };
    Ok(AttemptKeys {
        access_key_id: merged.text("aws_access_key_id")?.map(SecretString::from),
        secret_access_key: merged
            .text("aws_secret_access_key")?
            .map(SecretString::from),
        session_token: merged.text("aws_session_token")?.map(SecretString::from),
        region_name: merged.text("aws_region_name")?,
        session_name: merged.text("aws_session_name")?,
        profile_name: merged.text("aws_profile_name")?,
        role_name: merged.text("aws_role_name")?,
        web_identity_token: merged
            .text("aws_web_identity_token")?
            .map(SecretString::from),
        external_id: merged.text("aws_external_id")?,
        session_tags: merged.tags()?,
        sts_endpoint: merged.text("aws_sts_endpoint")?,
        runtime_endpoint: merged.text("aws_bedrock_runtime_endpoint")?,
        dropped: merged.dropped,
        resolved: None,
    })
}
