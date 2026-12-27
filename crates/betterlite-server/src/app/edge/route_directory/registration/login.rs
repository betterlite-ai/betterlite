use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/login", "login"),
    ("POST", "/v2/login", "login_v2"),
    ("POST", "/v3/login", "login_v3"),
    ("POST", "/v3/login/exchange", "login_v3_exchange"),
];
