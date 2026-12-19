use std::collections::BTreeMap;
use std::env::current_exe;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_ops::app_setup::ui_content::{restructure_ui_folder, rewrite_root_path};
use betterlite_server_ops::app_setup::ui_folder::{select_ui_folder, validate_ui_folder};
use tower_http::services::ServeDir;

mod tests;

pub(super) fn mount(router: Router, env: &BTreeMap<String, String>, root: &str) -> Router {
    let executable = match current_exe() {
        Ok(path) => path,
        Err(error) => {
            tracing::error!(%error, "cannot locate the packaged admin UI");
            return router;
        }
    };
    let folder = select_ui_folder(env, &executable.with_file_name("ui"));
    if !validate_ui_folder(&folder) {
        return router;
    }
    if let Err(error) = restructure_ui_folder(&folder) {
        tracing::error!(%error, folder = %folder.display(), "cannot prepare the admin UI");
        return router;
    }
    rewrite_root_path(&folder, root);
    let assets = ServeDir::new(folder.join("_next")).append_index_html_on_directories(false);
    let pages = Router::new()
        .nest_service("/ui", ServeDir::new(folder))
        .layer(from_fn_with_state(root.to_owned(), directory_redirect));
    router
        .nest_service("/_next", assets.clone())
        .nest_service("/litellm-asset-prefix/_next", assets)
        .merge(pages)
}

// ServeDir sees the path after nest_service strips the mount prefix.
async fn directory_redirect(
    State(scalar): State<String>,
    request: Request,
    next: Next,
) -> Response {
    let root = get_request_root_path(request.extensions(), &scalar);
    let mut response = next.run(request).await;
    if let Some(target) = response
        .headers()
        .get(header::LOCATION)
        .and_then(|value| value.to_str().ok())
    {
        let location = format!("{}/ui{target}", root.trim_end_matches('/'));
        match HeaderValue::from_str(&location) {
            Ok(value) => {
                response.headers_mut().insert(header::LOCATION, value);
            }
            Err(error) => tracing::error!(%error, "invalid admin UI redirect"),
        }
    }
    response
}
