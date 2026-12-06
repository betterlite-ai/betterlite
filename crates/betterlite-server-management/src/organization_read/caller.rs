#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationCaller {
    pub user_id: Option<String>,
    pub admin_view: bool,
}
