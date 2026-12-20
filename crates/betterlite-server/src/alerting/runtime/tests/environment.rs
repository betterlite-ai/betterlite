use std::path::PathBuf;

use betterlite_config::loader::EnvironmentLookup;

use crate::alerting::runtime::environment::SizedEnvironment;

struct HomeEnvironment;

impl EnvironmentLookup for HomeEnvironment {
    fn lookup(&self, _name: &str) -> Option<String> {
        None
    }

    fn system_home(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/home/test"))
    }
}

#[test]
fn the_runtime_lookup_forwards_system_home() {
    let environment = HomeEnvironment;
    let lookup = SizedEnvironment {
        environment: &environment,
    };
    assert_eq!(lookup.system_home(), Some(PathBuf::from("/home/test")));
}
