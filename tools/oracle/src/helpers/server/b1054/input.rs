use betterlite_models::decisions::Json;
use serde::Deserialize;

fn default_body() -> String {
    String::from("{}")
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SdkReply {
    #[default]
    Job,
    None,
    Error,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouterReply {
    #[default]
    Absent,
    Job,
    None,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HookReply {
    #[default]
    Absent,
    Job,
    Other,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ErrorSpec {
    pub message: String,
    pub status: u16,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Caller {
    #[serde(default)]
    pub allowed_model_region: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    pub job_id: String,
    #[serde(default)]
    pub alias: bool,
    #[serde(default = "default_body")]
    pub body: String,
    #[serde(default)]
    pub query: String,
    // absent leaves finetune_settings unset; an empty list installs no provider entry
    #[serde(default)]
    pub config: Option<Vec<Json>>,
    #[serde(default)]
    pub caller: Caller,
    #[serde(default)]
    pub require_managed_files: bool,
    // absent installs no ownership checker; a bool installs one that allows or denies
    #[serde(default)]
    pub managed: Option<bool>,
    #[serde(default)]
    pub sdk: SdkReply,
    #[serde(default)]
    pub sdk_error: Option<ErrorSpec>,
    #[serde(default)]
    pub router: RouterReply,
    #[serde(default)]
    pub call_id: Option<String>,
    #[serde(default)]
    pub hook: HookReply,
    #[serde(default)]
    pub hook_error: Option<ErrorSpec>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub calls: Vec<Call>,
}

impl Call {
    pub(crate) fn uri(&self) -> String {
        let prefix = if self.alias { "/v1" } else { "" };
        let mut uri = format!("{prefix}/fine_tuning/jobs/{}/cancel", self.job_id);
        if !self.query.is_empty() {
            uri.push('?');
            uri.push_str(&self.query);
        }
        uri
    }
}
