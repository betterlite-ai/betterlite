use std::borrow::Borrow;
use std::cell::LazyCell;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use regex::Regex;
use url::Url;
use url::quirks::{domain_to_ascii, domain_to_unicode};

use super::{ProxyPolicy, ProxyRoute, bypasses, environment_proxies, parse_route};
use crate::sections::provider_url_destination::pattern::Scheme;

mod bidi;
pub mod endpoint;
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
    let primary = if entries(&exclusions).any(|entry| entry == "*") {
        exclusions.clear();
        Routes::new()
    } else if patterns(&exclusions).any(|(_, parsed)| parsed.is_none()) {
        // The exchange looks up "all" even when no proxy was configured.
        exclusions.clear();
        Routes::from(["no", "all"].map(|key| {
            let target = key.to_owned();
            let scheme = Scheme::Http;
            let name = "no".to_owned();
            (Mount { target, scheme }, ProxyRoute::Invalid { name })
        }))
    } else {
        endpoint::routes(&proxies, &mut exclusions)
    };
    ProxyPolicy {
        no_proxy: format!("{HTTPX_NO_PROXY_PREFIX}{exclusions}"),
        primary,
        fallback: BTreeMap::new(),
        warnings: Vec::new(),
    }
}

fn entries(exclusions: &str) -> impl Iterator<Item = &str> {
    exclusions.split(',').filter_map(|raw| {
        let entry =
            raw.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}'));
        (!entry.is_empty()).then_some(entry)
    })
}

const MOUNT: &str = concat!(
    r"^(?:(?<scheme>[a-zA-Z][a-zA-Z0-9+.-]*)?:)?",
    r"(?://(?:(?<user>[^/?#]*)@)?(?:\[(?<ip>[^/?#]*)\]|(?<name>[^:/?#@]*))",
    r":?(?<port>[^/?#]*))?(?<path>[^?#]*)",
);

fn patterns(exclusions: &str) -> impl Iterator<Item = (&str, Option<Pattern>)> {
    let grammar = LazyCell::new(|| Regex::new(MOUNT).ok());
    entries(exclusions).map(move |entry| {
        let parsed = grammar.as_ref().and_then(|rule| pattern(entry, rule));
        (entry, parsed)
    })
}

fn bypasses_url(exclusions: &str, target: &Url, scheme_proxy: bool) -> bool {
    let proxy_scheme = if scheme_proxy { target.scheme() } else { "all" };
    let port = target.port().map(i64::from);
    patterns(exclusions).any(|(entry, parsed)| {
        entry.strip_suffix("://") == Some(proxy_scheme)
            || parsed.is_some_and(|pattern| {
                // HTTPX orders mounts by port, host, then scheme. A tie keeps the proxy first.
                let specific = pattern.port.is_some() || pattern.host != "*";
                let unrestricted = matches!(pattern.scheme.as_str(), "" | "all");
                (specific || proxy_scheme == "all" && !unrestricted)
                    && (unrestricted || pattern.scheme == target.scheme())
                    && pattern.port.is_none_or(|value| Some(value) == port)
                    && matches_host(&pattern.host, target)
            })
    })
}

struct Pattern {
    scheme: String,
    host: String,
    port: Option<i64>,
}

fn ipv6(host: &str) -> bool {
    let (address, zone) = host.split_once('%').unwrap_or((host, ""));
    let valid_zone = !zone.contains('%') && !host.ends_with('%');
    valid_zone && address.parse::<Ipv6Addr>().is_ok()
}

fn pattern(entry: &str, grammar: &Regex) -> Option<Pattern> {
    let address = entry.split('/').next()?;
    let key = if entry.contains("://") {
        entry.to_owned()
    } else if ipv6(address) {
        format!("all://[{entry}]")
    } else if entry.eq_ignore_ascii_case("localhost") || address.parse::<Ipv4Addr>().is_ok() {
        format!("all://{entry}")
    } else {
        format!("all://*{entry}")
    };
    (key.chars().count() <= 0x0001_0000 && key.bytes().all(|byte| !byte.is_ascii_control()))
        .then_some(())?;
    let captures = grammar.captures(&key)?;
    let field = |name| captures.name(name).map_or("", |value| value.as_str());
    let (original, raw, path) = (field("scheme"), field("port"), field("path"));
    let host = if let Some(ip) = captures.name("ip") {
        ipv6(ip.as_str()).then_some(())?;
        ip.as_str().to_owned()
    } else {
        let relative = (original, field("user"), field("name"), raw) == ("", "", "", "");
        if relative && (path.starts_with("//") || path.starts_with(':')) {
            return None;
        }
        hostname(field("name"), idna_label)?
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
    (!digits.split('_').any(str::is_empty)).then_some(())?;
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

fn hostname(name: &str, encode: fn(&str, &Regex) -> Option<String>) -> Option<String> {
    let mut parts = name.split('.');
    if parts.clone().count() == 4
        && parts.all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        name.parse::<Ipv4Addr>().ok()?;
    }
    (name.is_ascii() || Regex::new(r"^\p{Age=15.1}+$").ok()?.is_match(name)).then_some(())?;
    let lower = if name.is_empty() { "*" } else { name }.to_lowercase();
    if name.is_ascii() && !lower.starts_with("xn--") {
        return Some(lower);
    }
    let domain = lower.replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".");
    (domain.chars().count() <= 254).then_some(())?;
    // IDNA 2008 restricts the URL repertoire further, and Python 3.13 knows bidi classes through Unicode 15.1.
    let invalid = Regex::new(concat!(
        r"^$|^-|-$|^..--|\P{Age=15.1}",
        r"|[^\p{Ll}\p{Lo}\p{Lm}\p{Mn}\p{Mc}\d\u{6fd}\u{6fe}\u{f0b}\u{3007}\u{200c}\u{200d}",
        r"\u{b7}\u{375}\u{5f3}\u{5f4}\u{30fb}\u{13a0}-\u{13f5}-]",
        r"|[\u{640}\u{7fa}\u{302e}\u{302f}\u{3031}-\u{3035}\u{303b}\u{20d0}-\u{20ff}\u{1d100}-\u{1d24f}]",
        r"|[\u{1100}-\u{11ff}\u{a960}-\u{a97f}\u{d7b0}-\u{d7ff}]",
        r"|(?:^|[^l])\u{b7}|\u{b7}(?:$|[^l])",
        r"|\u{375}(?:$|\P{Greek})|(?:^|\P{Hebrew})[\u{5f3}\u{5f4}]",
        r"|^[^\p{Han}\p{Hiragana}\p{Katakana}]*\u{30fb}[^\p{Han}\p{Hiragana}\p{Katakana}]*$",
        r"|[\u{660}-\u{669}].*[\u{6f0}-\u{6f9}]|[\u{6f0}-\u{6f9}].*[\u{660}-\u{669}]",
    )).ok()?;
    let labels = domain
        .split_terminator('.')
        .map(|label| encode(label, &invalid))
        .collect::<Option<Vec<_>>>()?;
    let mut encoded = labels.join(".");
    (name.is_ascii() || encoded.len() <= 253 && labels.iter().all(|label| label.len() <= 63))
        .then_some(())?;
    if domain.ends_with('.') {
        encoded.push('.');
    }
    Some(encoded)
}

fn display(host: &str) -> String {
    if !host.starts_with("xn--") {
        return host.to_owned();
    }
    if host.contains('.') {
        return host.split('.').map(display).collect::<Vec<_>>().join(".");
    }
    domain_to_unicode(host)
}

fn idna_label(label: &str, invalid: &Regex) -> Option<String> {
    let decoded = display(label);
    (!invalid.is_match(&decoded)).then_some(())?;
    if decoded.is_ascii() {
        return Some(decoded);
    }
    // URL processing maps some non-IDNA labels onto a different, valid hostname.
    let ascii = domain_to_ascii(&decoded);
    let canonical = !label.starts_with("xn--") || ascii == label;
    (canonical && domain_to_unicode(&ascii) == decoded).then_some(ascii)
}

fn matches_host(pattern: &str, target: &Url) -> bool {
    let expected = display(pattern);
    let host = target.host_str().unwrap_or_default();
    let actual = display(&host.trim_matches(['[', ']']).to_ascii_lowercase());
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
    let Some(exclusions) = policy.no_proxy.strip_prefix(HTTPX_NO_PROXY_PREFIX) else {
        let host = url.host_str().unwrap_or_default().trim_matches(['[', ']']);
        return bypasses(&policy.no_proxy, host);
    };
    bypasses_url(exclusions, url, policy.primary.contains_key(url.scheme()))
}
