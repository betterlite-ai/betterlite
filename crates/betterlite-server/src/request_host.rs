use axum::http::uri::Authority;
use axum::http::{HeaderMap, Uri, header};

mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequestHost<'request> {
    pub scheme: &'request str,
    pub authority: &'request str,
}

impl<'request> RequestHost<'request> {
    // Starlette's request.base_url: the URI's scheme wins, and the authority falls back to the Host header
    #[must_use]
    pub fn read(uri: &'request Uri, headers: &'request HeaderMap) -> Self {
        let scheme = uri.scheme_str().unwrap_or("http");
        let authority = uri
            .authority()
            .map(Authority::as_str)
            .or_else(|| {
                headers
                    .get(header::HOST)
                    .and_then(|value| value.to_str().ok())
            })
            .unwrap_or_default();
        Self { scheme, authority }
    }

    #[must_use]
    // ast-grep-ignore: no-one-line-functions - B10227 gives the four routes one base-URL method
    pub fn base_url(self, root_path: &str) -> String {
        format!("{}://{}{root_path}/", self.scheme, self.authority)
    }
}
