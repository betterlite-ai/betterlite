use std::collections::BTreeSet;

pub trait RegisteredServers: Send + Sync {
    fn server_ids(&self) -> BTreeSet<String>;
}
