#[derive(Clone, Copy, Debug)]
pub struct Caller<'caller> {
    pub user_id: Option<&'caller str>,
    pub is_proxy_admin: bool,
}
