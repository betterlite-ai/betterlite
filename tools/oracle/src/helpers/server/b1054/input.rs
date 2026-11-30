use betterlite_models::decisions::Json;
use serde::Deserialize;

fn default_body() -> String {
    String::from("{}")
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SdkReply {
    #[default]
    Job,
    None,
    Error,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouterReply {
    #[default]
    Absent,
    Job,
    None,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HookReply {
    #[default]
    Absent,
    Job,
    Other,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ErrorSpec {
    pub message: String,
    pub status: u16,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Caller {
    pub allowed_model_region: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Call {
    pub job_id: String,
    pub alias: bool,
    #[serde(default = "default_body")]
    pub body: String,
    pub query: String,
    pub config: Option<Vec<Json>>,
    pub caller: Caller,
    pub require_managed_files: bool,
    pub managed: Option<bool>,
    pub sdk: SdkReply,
    pub sdk_error: Option<ErrorSpec>,
    pub router: RouterReply,
    #[serde(rename = "call_id")]
    pub litellm_call_id: Option<String>,
    pub hook: HookReply,
    pub hook_error: Option<ErrorSpec>,
}

#[derive(Deserialize)]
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
