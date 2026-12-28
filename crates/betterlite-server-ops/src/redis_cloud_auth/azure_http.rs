use std::io;
use std::time::{Duration, Instant};

use betterlite_azure::azure_arc_identity::{ArcTransport, MetadataRequest, MetadataResponse};
use betterlite_azure::azure_client_secret::transport::{
    Clock, HttpMethod, HttpReply, HttpRequest, Transport as ClientSecretTransport,
};
use betterlite_azure::azure_hosted_identity::request::{
    HostedRequest, HostedResponse, HostedTransport,
};
use betterlite_azure::azure_managed_identity::imds::ImdsTransport;
use betterlite_azure::azure_username_password::UsernamePasswordError as GrantError;
use betterlite_azure::azure_username_password::transport::{
    GRANT_BACKOFF_MS, GrantReply, HttpRequest as GrantPost, Transport as PasswordTransport,
    combined_header, retry_delay,
};
use betterlite_core::email_date::{mktime_tz, parsedate_tz};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use chrono::NaiveDate;
use http::Method;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretSlice, SecretString};
use tokio::runtime::Handle;
use tokio::time::sleep;
use url::Url;

use betterlite_azure::oidc_exchange::transport::{
    HttpReply as OidcReply, Transport as OidcTransport,
};

const TOKEN_TIMEOUT: Duration = Duration::from_secs(30);
const METADATA_TIMEOUT: Duration = Duration::from_secs(5);

pub trait AzureIo:
    ClientSecretTransport
    + PasswordTransport
    + OidcTransport
    + ImdsTransport
    + HostedTransport
    + ArcTransport
    + 'static
{
}

impl<T> AzureIo for T where
    T: ClientSecretTransport
        + PasswordTransport
        + OidcTransport
        + ImdsTransport
        + HostedTransport
        + ArcTransport
        + 'static
{
}

pub struct Exchange<'url> {
    pub method: Method,
    pub url: &'url str,
    pub query: Vec<(String, String)>,
    pub headers: HeaderMap,
    pub body: RequestBody,
    pub deadline: Duration,
}

pub struct AzureHttp {
    pub runtime: Handle,
    pub client: ProxiedClient,
}

impl AzureHttp {
    fn exchange(&self, request: Exchange<'_>) -> io::Result<UpstreamResponse> {
        let url = Url::parse(request.url)
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidInput, source))?;
        let outbound = OutboundRequest {
            method: request.method,
            url,
            query: request.query,
            headers: request.headers,
            body: request.body,
            deadline: request.deadline,
        };
        self.runtime
            .block_on(self.client.send_buffered(outbound))
            .map_err(io::Error::other)
    }

    fn metadata_get(&self, request: &MetadataRequest) -> io::Result<MetadataResponse> {
        let response = self.exchange(Exchange {
            method: Method::GET,
            url: &request.url,
            query: request.query.clone(),
            headers: header_map(secret_headers(&request.headers))?,
            body: RequestBody::Empty,
            deadline: request.timeout,
        })?;
        let (status, body) = text_reply(response.status, response.body)?;
        Ok(MetadataResponse {
            status,
            headers: header_pairs(&response.headers),
            body,
        })
    }

    fn form_exchange(&self, request: Exchange<'_>) -> io::Result<HttpReply> {
        let response = self.exchange(request)?;
        let (status, body) = text_reply(response.status, response.body)?;
        Ok(HttpReply { status, body })
    }
}

fn header_map(headers: Vec<(String, String)>) -> io::Result<HeaderMap> {
    let mut map = HeaderMap::new();
    for (raw_name, raw_value) in headers {
        let name = HeaderName::from_bytes(raw_name.as_bytes())
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidInput, source))?;
        let value = HeaderValue::from_str(&raw_value)
            .map_err(|source| io::Error::new(io::ErrorKind::InvalidInput, source))?;
        map.append(name, value);
    }
    Ok(map)
}

fn form_body(form: &[(String, String)]) -> RequestBody {
    let encoded = form_urlencoded::Serializer::new(String::new())
        .extend_pairs(
            form.iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        )
        .finish();
    RequestBody::Bytes {
        content_type: HeaderValue::from_static("application/x-www-form-urlencoded"),
        data: encoded.into_bytes(),
    }
}

fn text_reply(status: u16, body: Vec<u8>) -> io::Result<(u16, SecretString)> {
    let text = String::from_utf8(body)
        .map_err(|source| io::Error::new(io::ErrorKind::InvalidData, source))?;
    Ok((status, SecretString::from(text)))
}

// HTTP header bytes outside ASCII are ISO-8859-1, as http.client reads them
fn header_pairs(headers: &HeaderMap) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for name in headers.keys() {
        for value in headers.get_all(name) {
            let text = value.as_bytes().iter().map(|&byte| char::from(byte));
            pairs.push((name.to_string(), text.collect()));
        }
    }
    pairs
}

const fn request_method(method: HttpMethod) -> Method {
    match method {
        HttpMethod::Get => Method::GET,
        HttpMethod::Post => Method::POST,
    }
}

fn secret_headers<Name>(headers: &[(Name, SecretString)]) -> Vec<(String, String)>
where
    Name: AsRef<str>,
{
    headers
        .iter()
        .map(|(name, value)| (name.as_ref().to_owned(), value.expose_secret().to_owned()))
        .collect()
}

impl ClientSecretTransport for AzureHttp {
    fn send(&self, request: &HttpRequest) -> io::Result<HttpReply> {
        let headers = header_map(request.headers.clone())?;
        // authority discovery is a GET and carries no form, so it sends no body at all
        let (method, request_body) = match request.method {
            HttpMethod::Get => (Method::GET, RequestBody::Empty),
            HttpMethod::Post => (Method::POST, form_body(&request.form)),
        };
        self.form_exchange(Exchange {
            method,
            url: &request.url,
            query: request.query.clone(),
            headers,
            body: request_body,
            deadline: TOKEN_TIMEOUT,
        })
    }
}

// Azure constructs a datetime before computing the delay, rejecting rollover and leap seconds.
#[must_use]
pub fn retry_date(raw: &str) -> Option<i64> {
    let date =
        parsedate_tz(raw).filter(|date| date.zone_offset.unwrap_or(0).unsigned_abs() < 86_400)?;
    let field = |value| u32::try_from(value).ok();
    NaiveDate::from_ymd_opt(i32::try_from(date.year).ok()?, date.month, field(date.day)?)?
        .and_hms_opt(field(date.hour)?, field(date.minute)?, field(date.second)?)?;
    mktime_tz(&date)
}

impl<'url> Exchange<'url> {
    fn password(request: &'url GrantPost) -> io::Result<Self> {
        Ok(Self {
            method: request_method(request.method),
            url: &request.url,
            query: request.query.clone(),
            headers: header_map(request.headers.clone())?,
            body: form_body(&request.form),
            deadline: TOKEN_TIMEOUT,
        })
    }
}

impl PasswordTransport for AzureHttp {
    fn send(&self, request: &GrantPost) -> io::Result<HttpReply> {
        self.form_exchange(Exchange::password(request)?)
    }

    fn send_grant(&self, request: &GrantPost, clock: &dyn Clock) -> Result<GrantReply, GrantError> {
        let timeout = io::ErrorKind::TimedOut;
        let start = Instant::now();
        let post = || {
            let mut exchange = Exchange::password(request)?;
            exchange.deadline = TOKEN_TIMEOUT.checked_sub(start.elapsed()).ok_or(timeout)?;
            self.exchange(exchange)
        };
        let mut reply = post()?;
        for base in GRANT_BACKOFF_MS.map(Duration::from_millis) {
            let now = clock.now_unix_seconds();
            let Some(delay) = retry_delay(reply.status, &reply.headers, now, base, retry_date)?
            else {
                break;
            };
            if delay >= TOKEN_TIMEOUT.saturating_sub(start.elapsed()) {
                return Err(GrantError::from(io::Error::from(timeout)));
            }
            self.runtime.block_on(async { sleep(delay).await });
            reply = post()?;
        }
        Ok(GrantReply {
            status: reply.status,
            content_type: combined_header(&reply.headers, CONTENT_TYPE.as_str()),
            body: SecretSlice::from(reply.body),
        })
    }
}

impl OidcTransport for AzureHttp {
    fn post_form(&self, url: &str, form: &[(String, SecretString)]) -> io::Result<OidcReply> {
        let reply = self.form_exchange(Exchange {
            method: Method::POST,
            url,
            query: Vec::new(),
            headers: HeaderMap::new(),
            body: form_body(&secret_headers(form)),
            deadline: TOKEN_TIMEOUT,
        })?;
        Ok(OidcReply {
            status: reply.status,
            body: reply.body,
        })
    }
}

impl ImdsTransport for AzureHttp {
    fn get(&self, request: &MetadataRequest) -> io::Result<MetadataResponse> {
        self.metadata_get(request)
    }
}

impl ArcTransport for AzureHttp {
    fn get(&self, request: &MetadataRequest) -> io::Result<MetadataResponse> {
        self.metadata_get(request)
    }
}

impl HostedTransport for AzureHttp {
    fn send(&self, request: &HostedRequest) -> io::Result<HostedResponse> {
        let response = self.exchange(Exchange {
            method: request_method(request.method),
            url: &request.url,
            query: request.query.clone(),
            headers: header_map(secret_headers(&request.headers))?,
            body: form_body(&request.form),
            deadline: METADATA_TIMEOUT,
        })?;
        let status = response.status;
        if status != 200 {
            return Err(io::Error::other(format!(
                "the managed identity endpoint returned HTTP status {status}"
            )));
        }
        let content_type = combined_header(&response.headers, CONTENT_TYPE.as_str());
        let (_status, body) = text_reply(status, response.body)?;
        Ok(HostedResponse { content_type, body })
    }
}
