use betterlite_config::ui_settings::UiSettingsDict;
use betterlite_db::team_rows::team::TeamBase;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) steps: Vec<Step>,
}

// One ui_view_users call, with every collaborator the route reaches stubbed from the case.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    pub(crate) caller: Caller,
    pub(crate) settings: UiSettingsDict,
    pub(crate) memberships: Vec<MembershipCase>,
    #[serde(default)]
    pub(crate) user_missing: Flag,
    pub(crate) teams: Vec<TeamBase<String>>,
    pub(crate) rows: Vec<RowCase>,
    pub(crate) params: ParamsCase,
}

// A bool on the wire; the newtype keeps struct_excessive_bools off the case input.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(transparent)]
pub(crate) struct Flag(pub(crate) bool);

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Caller {
    pub(crate) user_id: Option<String>,
    pub(crate) team_id: Option<String>,
    pub(crate) role: Option<Role>,
}

// _user_has_admin_view's two roles; every other caller is scoped when the flag is on.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    ProxyAdmin,
    ProxyAdminViewer,
}

// One entry in caller_user.organization_memberships, kept in stored order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MembershipCase {
    pub(crate) organization_id: String,
}

// A row find_many would return; LiteLLM validates it through LiteLLM_UserTableFiltered.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RowCase {
    pub(crate) user_id: String,
    pub(crate) user_email: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ParamsCase {
    pub(crate) user_id: Option<String>,
    pub(crate) user_email: Option<String>,
    pub(crate) search: Option<String>,
    pub(crate) team_id: Option<String>,
    pub(crate) page: i64,
    pub(crate) page_size: i64,
}
