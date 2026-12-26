use super::Registration;

pub(super) const ROUTES: &[Registration] = &[
    ("POST", "/invitation/new", "new_invitation"),
    ("GET", "/invitation/info", "invitation_info"),
    ("POST", "/invitation/update", "invitation_update"),
    ("POST", "/invitation/delete", "invitation_delete"),
    ("POST", "/queue/chat/completions", "async_queue_request"),
];
