use std::collections::BTreeSet;

use betterlite_server_spend::daily_activity_router::registered_paths;

use super::super::registration::{AREAS, BASE, LOGIN, PUBLIC};
use super::boot::Entry;

pub(super) fn check_inventory(entries: &[Entry]) {
    let mut remaining = entries.iter();
    for group in BASE {
        assert_group(&mut remaining, group);
    }
    let reports = registered_paths();
    let mut paths = BTreeSet::new();
    for _report in &reports {
        let entry = remaining.next().unwrap();
        assert_eq!(entry.methods, ["GET"]);
        assert!(entry.name.starts_with("get_"));
        assert!(!entry.endpoint.is_empty());
        assert!(paths.insert(entry.path.as_str()));
    }
    for report in &reports {
        assert!(paths.contains(report.path.as_str()), "{}", report.path);
    }
    assert_group(&mut remaining, AREAS);
    assert_group(&mut remaining, &[("GET", "/routes", "get_routes")]);
    assert_group(&mut remaining, PUBLIC);
    assert_group(
        &mut remaining,
        &[
            ("GET", "/", "swagger_ui_html"),
            ("GET", "/docs/oauth2-redirect", "swagger_ui_redirect"),
            ("GET", "/redoc", "redoc_html"),
            ("GET", "/openapi.json", "openapi"),
        ],
    );
    assert_group(&mut remaining, LOGIN);
    assert_eq!(remaining.next(), None);
}

fn assert_group<'a>(
    entries: &mut impl Iterator<Item = &'a Entry>,
    registrations: &[(&str, &str, &str)],
) {
    for &(method, path, endpoint) in registrations {
        if path == "/memory-usage" {
            continue;
        }
        let entry = entries.next().unwrap();
        assert_eq!(entry.path, path);
        assert_eq!(entry.methods, [method], "{path}");
        assert_eq!(entry.name, endpoint, "{path}");
        assert_eq!(entry.endpoint, endpoint, "{path}");
    }
}
