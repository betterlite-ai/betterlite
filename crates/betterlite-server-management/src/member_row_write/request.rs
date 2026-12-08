use betterlite_server_base::key_fields::values::Amount;

// The member an endpoint adds: a supplied user_id wins over a supplied email, even an empty one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NewMember<'request> {
    pub user_id: Option<&'request str>,
    pub user_email: Option<&'request str>,
}

// add_new_member's arguments besides the tables; auth_user_id and proxy_admin_name only name the budget's creator.
#[derive(Clone, Copy, Debug)]
pub struct MemberRowWriteRequest<'request> {
    pub team_id: &'request str,
    pub new_member: NewMember<'request>,
    pub max_budget_in_team: Option<Amount>,
    pub allowed_models: Option<&'request [String]>,
    pub budget_duration: Option<&'request str>,
    pub default_team_budget_id: Option<&'request str>,
    pub auth_user_id: Option<&'request str>,
    pub proxy_admin_name: &'request str,
}
