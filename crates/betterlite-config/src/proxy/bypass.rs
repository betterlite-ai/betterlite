use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use unicode_general_category::{GeneralCategory, get_general_category};
use url::Url;
use url::quirks::{domain_to_ascii, domain_to_unicode};

use super::{ProxyPolicy, ProxyRoute, bypasses, environment_proxies, parse_route};
use crate::sections::provider_url_destination::pattern::Scheme;

pub(super) type Routes = BTreeMap<Mount, ProxyRoute>;

// Mount priority and lookup depend on the target scheme alone, regardless of the connection to the proxy.
#[derive(Clone, Debug, Eq)]
pub struct Mount {
    pub target: String,
    pub scheme: Scheme,
}

impl Borrow<str> for Mount {
    fn borrow(&self) -> &str {
        &self.target
    }
}

impl PartialEq for Mount {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target
    }
}

impl Ord for Mount {
    fn cmp(&self, other: &Self) -> Ordering {
        self.target.cmp(&other.target)
    }
}

impl PartialOrd for Mount {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub(super) fn primary_routes(proxies: &BTreeMap<String, String>, httpx: bool) -> Routes {
    let mut primary = BTreeMap::new();
    for (name, value) in proxies {
        if httpx && !matches!(name.as_str(), "http" | "https" | "all") {
            continue;
        }
        let prefix = if value.contains("://") { "" } else { "http://" };
        let (mount, parsed) = parse_route(name, &format!("{prefix}{value}"), None, httpx);
        let route = match parsed {
            // websockets rewrites an http:// SOCKS_PROXY value to socks5h://, which it cannot dial without python-socks
            ProxyRoute::Forward(_) if name == "socks" => ProxyRoute::Unsupported {
                scheme: "socks5h".to_owned(),
            },
            other @ (ProxyRoute::Forward(_)
            | ProxyRoute::Unsupported { .. }
            | ProxyRoute::Invalid { .. }) => other,
        };
        primary.insert(mount, route);
    }
    primary
}

// Keep the policy's public NO_PROXY field slot while distinguishing URL matching from host matching.
const HTTPX_NO_PROXY_PREFIX: &str = "\0";

#[must_use]
pub fn resolve_httpx(environment: &BTreeMap<String, String>) -> ProxyPolicy {
    let mut proxies = environment_proxies(environment);
    let mut exclusions = proxies.remove("no").unwrap_or_default();
    let mut entries = exclusions.split(',').map(str::trim);
    let primary = if entries.clone().any(|entry| entry == "*") {
        exclusions.clear();
        Routes::new()
    } else if entries.any(|entry| !entry.is_empty() && pattern(entry).is_none()) {
        // The exchange looks up "all" even when no proxy was configured.
        exclusions.clear();
        Routes::from(["no", "all"].map(|key| {
            let target = key.to_owned();
            let scheme = Scheme::Http;
            let name = "no".to_owned();
            (Mount { target, scheme }, ProxyRoute::Invalid { name })
        }))
    } else {
        primary_routes(&proxies, true)
    };
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}"),
        primary,
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    }
}

fn bypasses_url(exclusions: &str, target: &Url, scheme_proxy: bool) -> bool {
    let proxy_scheme = if scheme_proxy { target.scheme() } else { "all" };
    exclusions.split(',').map(str::trim).any(|entry| {
        if entry.strip_suffix("://") == Some(proxy_scheme) {
            return true;
        }
        pattern(entry).is_some_and(|pattern| {
            // HTTPX orders mounts by port, host, then scheme. A tie keeps the proxy first.
            let specific = pattern.port.is_some() || pattern.host != "*";
            let preferred = specific || proxy_scheme == "all" && pattern.scheme == target.scheme();
            preferred && matches_url(&pattern, target)
        })
    })
}

struct Pattern {
    scheme: String,
    host: String,
    port: Option<i64>,
}

fn ipv6(host: &str) -> Option<Ipv6Addr> {
    let (address, zone) = host.split_once('%').unwrap_or((host, ""));
    if zone.contains('%') || host.ends_with('%') {
        return None;
    }
    address.parse().ok()
}

fn pattern(entry: &str) -> Option<Pattern> {
    let address = entry.split('/').next()?;
    let key = if entry.contains("://") {
        entry.to_owned()
    } else if ipv6(address).is_some() {
        format!("all://[{entry}]")
    } else if entry.eq_ignore_ascii_case("localhost") || address.parse::<Ipv4Addr>().is_ok() {
        format!("all://{entry}")
    } else {
        format!("all://*{entry}")
    };
    if key.chars().count() > 65_536 || key.bytes().any(|byte| byte.is_ascii_control()) {
        return None;
    }
    let (original, suffix) = key.split_once("://")?;
    let authority = suffix.split(['/', '?', '#']).next()?;
    let (_, server) = authority.rsplit_once('@').unwrap_or(("", authority));
    let bracketed = server
        .strip_prefix('[')
        .and_then(|tail| tail.rsplit_once(']'));
    let (host, raw) = if let Some((literal, rest)) = bracketed {
        ipv6(literal)?;
        (literal.to_owned(), rest.strip_prefix(':').unwrap_or(rest))
    } else {
        let (name, port) = server.split_once(':').unwrap_or((server, ""));
        (hostname(name)?, port)
    };
    let port = if raw.is_empty() {
        None
    } else {
        match (original, decimal_port(raw.trim())?) {
            ("http" | "ws", 80) | ("https" | "wss", 443) | ("ftp", 21) => None,
            (_, number) => Some(number),
        }
    };
    let scheme = original.to_ascii_lowercase();
    Some(Pattern { scheme, host, port })
}

// CPython 3.13 uses the Unicode 15.1 decimal blocks, including the five adjacent mathematical sets.
const DECIMAL_ZEROS: &str = concat!(
    "\u{30}\u{660}\u{6f0}\u{7c0}\u{966}\u{9e6}\u{a66}\u{ae6}\u{b66}\u{be6}\u{c66}\u{ce6}\u{d66}",
    "\u{de6}\u{e50}\u{ed0}\u{f20}\u{1040}\u{1090}\u{17e0}\u{1810}\u{1946}\u{19d0}\u{1a80}\u{1a90}",
    "\u{1b50}\u{1bb0}\u{1c40}\u{1c50}\u{a620}\u{a8d0}\u{a900}\u{a9d0}\u{a9f0}\u{aa50}\u{abf0}",
    "\u{ff10}\u{104a0}\u{10d30}\u{11066}\u{110f0}\u{11136}\u{111d0}\u{112f0}\u{11450}\u{114d0}",
    "\u{11650}\u{116c0}\u{11730}\u{118e0}\u{11950}\u{11c50}\u{11d50}\u{11da0}\u{11f50}\u{16a60}",
    "\u{16ac0}\u{16b50}\u{1d7ce}\u{1d7d8}\u{1d7e2}\u{1d7ec}\u{1d7f6}\u{1e140}\u{1e2f0}\u{1e4f0}",
    "\u{1e950}\u{1fbf0}",
);

fn decimal_port(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.split('_').any(str::is_empty) {
        return None;
    }
    let mut number = 0_i64;
    let mut symbols = digits.chars().filter(|ch| *ch != '_');
    for symbol in symbols.by_ref().take(4_300) {
        let digit = DECIMAL_ZEROS.chars().find_map(|zero| {
            let offset = u32::from(symbol).checked_sub(u32::from(zero))?;
            (offset < 10).then_some(i64::from(offset))
        })?;
        number = number.saturating_mul(10).saturating_add(digit);
    }
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let signed = number.saturating_mul(sign);
    symbols.next().is_none().then_some(signed)
}

fn hostname(name: &str) -> Option<String> {
    let mut parts = name.split('.');
    if parts.clone().count() == 4
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        name.parse::<Ipv4Addr>().ok()?;
    }
    let lower = if name.is_empty() { "*" } else { name }.to_lowercase();
    if name.is_ascii() && !lower.starts_with("xn--") {
        return Some(lower);
    }
    let domain = lower.replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".");
    (domain.chars().count() <= 254).then_some(())?;
    let mut labels = Vec::new();
    for label in domain.split_terminator('.') {
        labels.push(idna_label(label)?);
    }
    let mut encoded = labels.join(".");
    if !name.is_ascii() && (encoded.len() > 253 || labels.iter().any(|label| label.len() > 63)) {
        return None;
    }
    if domain.ends_with('.') {
        encoded.push('.');
    }
    Some(encoded)
}

fn display(host: &str) -> String {
    if host.starts_with("xn--") {
        domain_to_unicode(host)
    } else {
        host.to_owned()
    }
}

fn idna_label(label: &str) -> Option<String> {
    let decoded = display(label);
    let malformed = decoded.is_empty() || decoded.starts_with('-') || decoded.ends_with('-');
    let reserved = decoded.chars().skip(2).take(2).eq(['-', '-']);
    let disallowed =
        "\u{640}\u{7fa}\u{302e}\u{302f}\u{3031}\u{3032}\u{3033}\u{3034}\u{3035}\u{303b}";
    let invalid = decoded.char_indices().any(|(index, ch)| match ch {
        '-' | '\u{6fd}' | '\u{6fe}' | '\u{f0b}' | '\u{3007}' | '\u{200c}' | '\u{200d}' => false,
        '\u{b7}' => !decoded
            .get(index.saturating_sub(1)..)
            .is_some_and(|tail| tail.starts_with("l\u{b7}l")),
        _ if disallowed.contains(ch) => true,
        _ => !matches!(
            get_general_category(ch),
            GeneralCategory::LowercaseLetter
                | GeneralCategory::OtherLetter
                | GeneralCategory::ModifierLetter
                | GeneralCategory::NonspacingMark
                | GeneralCategory::SpacingMark
                | GeneralCategory::DecimalNumber
        ),
    });
    if malformed || reserved || invalid {
        return None;
    }
    if decoded.is_ascii() {
        return Some(decoded);
    }
    // URL processing maps some non-IDNA labels onto a different, valid hostname.
    let ascii = domain_to_ascii(&decoded);
    let canonical = !label.starts_with("xn--") || ascii == label;
    (canonical && domain_to_unicode(&ascii) == decoded).then_some(ascii)
}

fn matches_url(pattern: &Pattern, target: &Url) -> bool {
    let port = target.port().map(i64::from);
    if (!matches!(pattern.scheme.as_str(), "" | "all") && pattern.scheme != target.scheme())
        || pattern.port.is_some_and(|value| Some(value) != port)
    {
        return false;
    }
    let expected = display(&pattern.host);
    let host = target.host_str().unwrap_or_default();
    let actual = display(host.trim_matches(['[', ']']));
    match expected.strip_prefix('*') {
        Some("") => true,
        Some(suffix) if suffix.starts_with('.') => actual != suffix && actual.ends_with(suffix),
        Some(domain) => {
            actual == domain
                || actual
                    .strip_suffix(domain)
                    .is_some_and(|prefix| prefix != "." && prefix.ends_with('.'))
        }
        None => actual == expected,
    }
}

pub(super) fn bypasses_http(policy: &ProxyPolicy, url: &Url) -> bool {
    policy
        .no_proxy
        .strip_prefix(HTTPX_NO_PROXY_PREFIX)
        .map_or_else(
            || {
                let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
                bypasses(&policy.no_proxy, host)
            },
            |exclusions| bypasses_url(exclusions, url, policy.primary.contains_key(url.scheme())),
        )
}
