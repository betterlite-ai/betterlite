use std::collections::BTreeMap;
use std::sync::Arc;

use percent_encoding::{AsciiSet, percent_decode_str, utf8_percent_encode};
use regex::{Captures, Regex};
use secrecy::SecretString;

use super::bidi::proxy_label;
use super::{
    DECIMAL_ZEROS, HTTPX_NO_PROXY_PREFIX, MOUNT, Mount, Routes, decimal_port, entries, hostname,
    ipv6,
};
use crate::proxy::{ProxyCredentials, ProxyPolicy, ProxyRoute, ProxyServer};
use crate::sections::provider_url_destination::pattern::Scheme;

const LIMIT: usize = 0x0001_0000;
const MOUNTS: [&str; 3] = ["http", "https", "all"];
const HOST: &AsciiSet = &quoted(b" <>[]^");
const FRAGMENT: &AsciiSet = &quoted(b" \"<>`");
const QUERY: &AsciiSet = &FRAGMENT.remove(b'`').add(b'#');
const PATH: &AsciiSet = &FRAGMENT.add(b'{').add(b'}');
const USER: &AsciiSet = &PATH.union(quoted(b";=@[\\]^|"));

const fn quoted(mut delimiters: &[u8]) -> AsciiSet {
    let mut set = AsciiSet::EMPTY;
    while let [byte, rest @ ..] = delimiters {
        set = set.add(*byte);
        delimiters = rest;
    }
    set
}

impl ProxyPolicy {
    #[must_use]
    pub fn httpx_mount(&self, scheme: &str) -> Option<&Mount> {
        self.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
        let (mount, _) = self
            .primary
            .get_key_value(scheme)
            .or_else(|| self.primary.get_key_value("all"))?;
        Some(mount)
    }

    #[must_use]
    pub fn httpx_proxy_error(&self) -> Option<&str> {
        self.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX)?;
        // A parse error also invalidates the other scheme, where the failing mount name differs.
        ["http", "https"].into_iter().find_map(|scheme| {
            let ProxyRoute::Invalid { name } = self.primary.get(scheme)? else {
                return None;
            };
            (name != scheme).then_some(name.as_str())
        })
    }
}

pub(super) fn routes(proxies: &BTreeMap<String, String>, exclusions: &mut String) -> Routes {
    let mut mounts = Routes::new();
    for name in MOUNTS {
        let Some(value) = proxies.get(name) else {
            continue;
        };
        if entries(exclusions).any(|entry| entry.strip_suffix("://") == Some(name)) {
            continue;
        }
        let Some((mount, route)) = httpx_settings(name, value) else {
            exclusions.clear();
            return Routes::from(MOUNTS.map(|key| {
                let target = key.to_owned();
                let scheme = Scheme::Http;
                let failure = ProxyRoute::Invalid {
                    name: name.to_owned(),
                };
                (Mount { target, scheme }, failure)
            }));
        };
        if let ProxyRoute::Unsupported { scheme } = &route
            && !matches!(scheme.as_str(), "socks5" | "socks5h")
        {
            // Existing exchange clients report unsupported transports at dispatch.
            exclusions.clear();
            let target = "all".to_owned();
            return Routes::from([(Mount { target, ..mount }, route)]);
        }
        mounts.insert(mount, route);
    }
    mounts
}

fn raw_host(name: &str) -> Option<String> {
    if let Some(inner) = name.strip_prefix('[')
        && let Some(ip) = inner.strip_suffix(']')
    {
        return (ip.is_ascii() && ipv6(ip)).then(|| name.to_owned());
    }
    // A proxy uses raw_host, so an ASCII A-label never goes through URL.host's IDNA decoder.
    let mut lower = name.to_ascii_lowercase();
    if !name.is_empty() && (!name.is_ascii() || !lower.starts_with("xn--")) {
        lower = hostname(name, proxy_label)?;
    }
    Some(utf8_percent_encode(&lower, HOST).to_string())
}

fn port(text: &str, original: &str, default: u16) -> Option<(Option<u16>, usize)> {
    if text.is_empty() {
        return Some((Some(default), 0));
    }
    let raw = text.trim();
    let number = decimal_port(raw)?;
    let value = u16::try_from(number).ok();
    if original.bytes().all(|byte| byte.is_ascii_lowercase()) && value == Some(default) {
        return Some((value, 0));
    }
    // Even an integer too wide to dial counts in the serialized authority.
    let digits = raw
        .chars()
        .filter(|ch| !matches!(ch, '+' | '-' | '_'))
        .skip_while(|ch| DECIMAL_ZEROS.contains(*ch))
        .count()
        .max(1);
    let prefix = if number.is_negative() { 2_usize } else { 1 };
    Some((value, prefix.saturating_add(digits)))
}

fn path_without_dots(path: &str) -> String {
    let mut segments = Vec::new();
    for part in path.split('/') {
        match part {
            "." => {}
            ".." => {
                if segments.len() > 1 {
                    segments.pop();
                }
            }
            other => segments.push(other),
        }
    }
    segments.join("/")
}

fn copy_fits(fields: &Captures<'_>, host: &str, port_width: usize) -> bool {
    let field = |key| fields.name(key).map_or("", |found| found.as_str());
    let path = path_without_dots(field("path"));
    let suffix = host.len().saturating_add(port_width).saturating_add(1);
    [
        (field("user"), USER, suffix),
        (path.as_str(), PATH, 0),
        (field("query"), QUERY, 0),
        (field("fragment"), FRAGMENT, 0),
    ]
    .iter()
    .all(|&(value, set, extra)| {
        let length = utf8_percent_encode(value, set).map(str::len).sum::<usize>();
        length.saturating_add(extra) <= LIMIT
    })
}

fn server(name: &str, fields: &Captures<'_>, default: u16) -> Option<ProxyRoute> {
    let field = |key| fields.name(key).map_or("", |found| found.as_str());
    let mut host = match fields.name("ip") {
        Some(ip) => raw_host(&format!("[{}]", ip.as_str()))?,
        None => raw_host(field("name"))?,
    };
    let (number, width) = port(field("port"), field("scheme"), default)?;
    let user = field("user");
    let (login, secret) = user.split_once(':').unwrap_or((user, ""));
    let credentials = if login.is_empty() && secret.is_empty() {
        None
    } else {
        copy_fits(fields, &host, width).then_some(())?;
        host = raw_host(&host)?;
        let decode = |value: &str| percent_decode_str(value).decode_utf8_lossy().into_owned();
        Some(ProxyCredentials {
            username: decode(login),
            password: SecretString::from(decode(secret)),
        })
    };
    let Some(port) = number.filter(|_| !host.is_empty()) else {
        return Some(ProxyRoute::Invalid {
            name: name.to_owned(),
        });
    };
    Some(ProxyRoute::Forward(Arc::new(ProxyServer {
        host,
        port,
        credentials,
    })))
}

pub(in crate::proxy) fn httpx_settings(name: &str, value: &str) -> Option<(Mount, ProxyRoute)> {
    let prefix = if value.contains("://") { "" } else { "http://" };
    let input = format!("{prefix}{value}");
    if input.chars().count() > LIMIT || input.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let grammar = Regex::new(&format!(
        r"{MOUNT}(?:\?(?<query>[^#]*))?(?:#(?<fragment>.*))?$"
    ))
    .ok()?;
    let fields = grammar.captures(&input)?;
    let protocol = fields.name("scheme")?.as_str().to_ascii_lowercase();
    let target = name.to_owned();
    let (scheme, route) = match protocol.as_str() {
        "http" => (Scheme::Http, server(name, &fields, 80)?),
        "https" => (Scheme::Https, server(name, &fields, 443)?),
        _ => (Scheme::Http, ProxyRoute::Unsupported { scheme: protocol }),
    };
    Some((Mount { target, scheme }, route))
}
