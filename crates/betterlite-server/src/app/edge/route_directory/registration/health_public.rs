use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("GET", "/health/liveliness", "health_liveliness"),
    ("GET", "/health/liveness", "health_liveliness"),
    ("GET", "/health/readiness", "health_readiness"),
];
