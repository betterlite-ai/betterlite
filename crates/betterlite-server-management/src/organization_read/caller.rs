// the user_api_key_dict fields the organization read handlers use, taken once from the key
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationCaller {
    pub user_id: Option<String>,
    pub admin_view: bool,
}
