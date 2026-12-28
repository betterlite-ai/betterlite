use betterlite_server_inference::route_inspection::{NestedApp, Route, RouteInfo};

use super::super::RouteDirectory;

fn endpoint(path: &str, name: &str) -> Route {
    Route {
        path: Some(path.to_owned()),
        methods: Some(Some(vec!["GET".to_owned()])),
        name: Some(name.to_owned()),
        endpoint: Some(name.to_owned()),
        app: None,
    }
}

fn mount(path: &str, routes: Vec<Route>) -> Route {
    Route {
        path: Some(path.to_owned()),
        methods: None,
        name: None,
        endpoint: None,
        app: Some(NestedApp {
            name: "SubApp".to_owned(),
            routes,
        }),
    }
}

#[test]
fn endpoint_before_mount() {
    let mut route = mount("/mixed", vec![endpoint("/nested", "ignored")]);
    route.endpoint = Some("regular".to_owned());
    let directory = RouteDirectory::project(&[route]);
    assert_eq!(
        directory.routes,
        [RouteInfo {
            path: Some("/mixed".to_owned()),
            methods: None,
            name: None,
            endpoint: Some("regular".to_owned()),
            mounted_app: None,
        }]
    );
}

#[test]
fn one_level_mounted_app() {
    let nested = mount("/child", vec![endpoint("/grandchild", "ignored")]);
    let mut direct = endpoint("/items", "items");
    direct.methods = Some(None);
    let route = mount("/parent///", vec![Route::default(), nested, direct]);
    let directory = RouteDirectory::project(&[route]);
    assert_eq!(
        directory.routes,
        [
            RouteInfo {
                path: Some("/parent/child".to_owned()),
                methods: Some(vec!["GET".to_owned(), "POST".to_owned()]),
                name: None,
                endpoint: Some("SubApp".to_owned()),
                mounted_app: Some(true),
            },
            RouteInfo {
                path: Some("/parent/items".to_owned()),
                methods: None,
                name: Some("items".to_owned()),
                endpoint: Some("items".to_owned()),
                mounted_app: Some(true),
            }
        ]
    );
}

#[test]
fn null_fields_retained() {
    let route = Route {
        path: None,
        methods: None,
        name: None,
        endpoint: Some("socket".to_owned()),
        app: None,
    };
    let directory = RouteDirectory::project(&[route]);
    assert_eq!(
        serde_json::to_string(&directory).unwrap(),
        r#"{"routes":[{"path":null,"methods":null,"name":null,"endpoint":"socket"}]}"#
    );
}

#[test]
fn no_endpoint_or_app_skipped() {
    let mut pathless = mount("", vec![endpoint("/child", "unreachable")]);
    pathless.path = None;
    let mut no_app = endpoint("/skip", "irrelevant");
    no_app.endpoint = None;
    let projected = RouteDirectory::project(&[pathless, no_app, Route::default()]);
    assert!(projected.routes.is_empty());
}

#[test]
fn duplicate_descriptors_keep_order() {
    let first = endpoint("/z", "first");
    let second = mount(
        "/a",
        vec![endpoint("/one", "middle"), endpoint("/two", "last")],
    );
    let projected = RouteDirectory::project(&[first.clone(), second, first]);
    let paths: Vec<_> = projected
        .routes
        .iter()
        .map(|route| route.path.as_deref())
        .collect();
    assert_eq!(
        paths,
        [Some("/z"), Some("/a/one"), Some("/a/two"), Some("/z")]
    );
    assert_eq!(projected.routes[0].methods, Some(vec!["GET".to_owned()]));
}
