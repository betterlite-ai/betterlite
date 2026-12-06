// The fields of UserAPIKeyAuth _set_model_blocked_status reads: its role gate and the user_id its write stores.
#[derive(Clone, Copy, Debug)]
pub struct Caller<'caller> {
    pub user_id: Option<&'caller str>,
    pub is_proxy_admin: bool,
}
