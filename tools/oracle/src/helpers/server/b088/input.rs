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
    Page,
    None,
    Error,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RouterReply {
    #[default]
    Absent,
    Job,
    Page,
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
    pub(crate) message: String,
    pub(crate) status: u16,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Caller {
    pub(crate) allowed_model_region: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    pub(crate) method: String,
    pub(crate) path: String,
    #[serde(default = "default_body")]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) query: String,
    #[serde(default)]
    pub(crate) config: Option<Vec<Json>>,
    #[serde(default)]
    pub(crate) caller: Caller,
    #[serde(default)]
    pub(crate) require_managed_files: bool,
    #[serde(default)]
    pub(crate) managed: Option<bool>,
    #[serde(default)]
    pub(crate) sdk: SdkReply,
    #[serde(default)]
    pub(crate) sdk_error: Option<ErrorSpec>,
    #[serde(default)]
    pub(crate) router: RouterReply,
    #[serde(default, rename = "call_id")]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) hook: HookReply,
    #[serde(default)]
    pub(crate) hook_error: Option<ErrorSpec>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) calls: Vec<Call>,
}

impl Call {
    pub(crate) fn uri(&self) -> String {
        if self.query.is_empty() {
            return self.path.clone();
        }
        format!("{}?{}", self.path, self.query)
    }
}
