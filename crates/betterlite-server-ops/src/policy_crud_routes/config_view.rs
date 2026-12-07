use betterlite_policy::records::JsonObject;
use betterlite_policy::records::attachment::PolicyAttachmentDBResponse;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::registry::PolicySource;
use betterlite_policy::values::{Policy, PolicyAttachment};

pub fn config_policy_response(
    policy_name: &str,
    policy: &Policy,
) -> Result<PolicyDBResponse, serde_json::Error> {
    let condition = policy
        .condition
        .as_ref()
        .map(|condition| serde_json::from_str::<JsonObject>(&serde_json::to_string(condition)?))
        .transpose()?;
    let pipeline = policy
        .pipeline
        .as_ref()
        .map(|pipeline| serde_json::from_str::<JsonObject>(&serde_json::to_string(pipeline)?))
        .transpose()?;
    Ok(PolicyDBResponse {
        policy_id: policy_name.to_owned(),
        policy_name: policy_name.to_owned(),
        version_number: 1,
        version_status: "production".to_owned(),
        parent_version_id: None,
        is_latest: true,
        published_at: None,
        production_at: None,
        inherit: policy.inherit.clone(),
        description: policy.description.clone(),
        guardrails_add: policy.guardrails.get_add(),
        guardrails_remove: policy.guardrails.get_remove(),
        condition,
        pipeline,
        created_at: None,
        updated_at: None,
        created_by: None,
        updated_by: None,
        definition_location: PolicySource::Config,
    })
}

#[must_use]
pub fn config_attachment_response(
    index: usize,
    attachment: &PolicyAttachment,
) -> PolicyAttachmentDBResponse {
    PolicyAttachmentDBResponse {
        attachment_id: format!("config-{index}"),
        policy_name: attachment.policy.clone(),
        scope: attachment.scope.clone(),
        teams: attachment.teams.clone().unwrap_or_default(),
        keys: attachment.keys.clone().unwrap_or_default(),
        models: attachment.models.clone().unwrap_or_default(),
        tags: attachment.tags.clone().unwrap_or_default(),
        priority: attachment.priority,
        default: attachment.default,
        created_at: None,
        updated_at: None,
        created_by: None,
        updated_by: None,
        definition_location: PolicySource::Config,
    }
}
