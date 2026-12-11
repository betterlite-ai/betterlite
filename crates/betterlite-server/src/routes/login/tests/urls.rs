#![cfg(test)]
use betterlite_config::loader::ConfigLoader;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::middleware::request_root_paths::RootPaths;
use std::collections::BTreeMap;

#[test]
fn login_url_defaults() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    assert_eq!(config.sections.login_return.control_plane_url, None);
    assert!(config.sections.login_routes.redis.is_none());
    let urls = CustomUrls {
        proxy_base_url: config.sections.proxy_base_url.proxy_base_url,
    };
    let root = &config.sections.request_root_paths.server_root_path;
    assert_eq!(
        format!(
            "{}/ui?login=success",
            urls.custom_url("http://proxy/", root).trim_end_matches('/')
        ),
        "http://proxy/ui?login=success"
    );
    assert!(
        config
            .sections
            .request_root_paths
            .server_root_paths
            .is_empty()
    );
}

#[test]
fn proxy_base_override() {
    let loader = ConfigLoader {
        lookup: BTreeMap::from([
            (
                "PROXY_BASE_URL".to_owned(),
                "https://public.example/base/".to_owned(),
            ),
            ("CONTROL_PLANE".to_owned(), "https://cp.example".to_owned()),
        ]),
    };
    let config = loader
        .load("general_settings: {control_plane_url: os.environ/CONTROL_PLANE}")
        .unwrap();
    assert_eq!(
        config.sections.login_return.control_plane_url.as_deref(),
        Some("https://cp.example")
    );
    let urls = CustomUrls {
        proxy_base_url: config.sections.proxy_base_url.proxy_base_url,
    };
    assert_eq!(
        format!(
            "{}/ui?login=success",
            urls.custom_url("http://internal/", "")
                .trim_end_matches('/')
        ),
        "https://public.example/base/ui?login=success"
    );
    assert!(
        loader
            .load("general_settings: {control_plane_url: os.environ/MISSING}")
            .is_err()
    );
}

#[test]
fn request_root_not_duplicated() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([
            (
                "PROXY_BASE_URL".to_owned(),
                "https://public.example/gateway".to_owned(),
            ),
            ("SERVER_ROOT_PATH".to_owned(), "/gateway".to_owned()),
            (
                "SERVER_ROOT_PATHS".to_owned(),
                "/gateway,/alternate".to_owned(),
            ),
        ]),
    }
    .load("{}")
    .unwrap();
    assert_eq!(
        config.sections.request_root_paths.server_root_paths,
        ["/gateway", "/alternate"]
    );
    let _paths = RootPaths::from_settings(&config.sections.request_root_paths).unwrap();
    let urls = CustomUrls {
        proxy_base_url: config.sections.proxy_base_url.proxy_base_url,
    };
    assert_eq!(
        format!(
            "{}/ui?login=success",
            urls.custom_url(
                "http://proxy/gateway/",
                &config.sections.request_root_paths.server_root_path
            )
            .trim_end_matches('/')
        ),
        "https://public.example/gateway/ui?login=success"
    );
}

#[test]
fn empty_control_plane_disables_v3() {
    let config = ConfigLoader {
        lookup: BTreeMap::from([("EMPTY".to_owned(), String::new())]),
    }
    .load("general_settings: {control_plane_url: os.environ/EMPTY}")
    .unwrap();
    assert_eq!(
        config.sections.login_return.control_plane_url.as_deref(),
        Some("")
    );
    let urls = CustomUrls {
        proxy_base_url: config.sections.proxy_base_url.proxy_base_url,
    };
    assert_eq!(
        format!(
            "{}/ui?login=success",
            urls.custom_url("http://proxy/", "").trim_end_matches('/')
        ),
        "http://proxy/ui?login=success"
    );
}
