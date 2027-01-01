#![cfg(test)]

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process;
use std::thread;

use rstest::rstest;
use secrecy::ExposeSecret as _;
use url::Url;

use self::Outcome::Use;
use crate::loader::ConfigLoader;
use crate::proxy::bypass::endpoint::httpx_settings;
use crate::proxy::bypass::resolve_httpx;
use crate::proxy::{ProxyPolicy, ProxyRoute, ProxyWarning};
use crate::sections::provider_url_destination::pattern::Scheme;
use crate::types::ProxyTrust;

const PROXY: &str = "http://proxy.local:3128";
const DISABLED: &str = "litellm_settings: {disable_aiohttp_trust_env: true}";
const FALLBACK: &str =
    "litellm_settings: {disable_aiohttp_trust_env: true, aiohttp_trust_env: true}";

fn render(policy: &ProxyPolicy, target: &str) -> String {
    let url = Url::parse(target).unwrap();
    let route = match policy.route(&url) {
        None => "direct".to_owned(),
        Some(ProxyRoute::Forward(server)) => {
            let credentials = server.credentials.as_ref();
            let user = credentials
                .map(|found| format!("{}:{}@", found.username, found.password.expose_secret()));
            let (host, port) = (&server.host, server.port);
            format!("{}{host}:{port}", user.unwrap_or_default())
        }
        Some(ProxyRoute::Unsupported { scheme }) => format!("unsupported {scheme}"),
        Some(ProxyRoute::Invalid { name }) => format!("invalid {name}"),
    };
    let warnings = policy.warnings.iter().map(|warning| match warning {
        ProxyWarning::SecureProxyIgnored { name, scheme } => format!(" warn {name} {scheme}"),
        ProxyWarning::NetrcUnusable { .. } => " warn netrc".to_owned(),
    });
    format!("{route}{}", warnings.collect::<String>())
}

#[rstest]
#[case::on_by_default("", &[("HTTPS_PROXY", PROXY)], "https://api.example.com", "proxy.local:3128")]
#[case::trust_env_false_keeps_it_on("litellm_settings: {aiohttp_trust_env: false}", &[("HTTPS_PROXY", PROXY)], "https://api.example.com", "proxy.local:3128")]
#[case::off_by_setting(DISABLED, &[("HTTPS_PROXY", PROXY)], "https://api.example.com", "direct")]
#[case::off_by_environment("", &[("DISABLE_AIOHTTP_TRUST_ENV", " TRUE "), ("HTTPS_PROXY", PROXY)], "https://api.example.com", "direct")]
#[case::numeric_disable_value("", &[("DISABLE_AIOHTTP_TRUST_ENV", "1"), ("HTTPS_PROXY", PROXY)], "https://api.example.com", "direct")]
#[case::lowercase_wins("", &[("HTTPS_PROXY", "http://upper.local:1"), ("https_proxy", "http://lower.local:2")], "https://api.example.com", "lower.local:2")]
#[case::empty_lowercase_clears("", &[("HTTPS_PROXY", PROXY), ("https_proxy", "")], "https://api.example.com", "direct")]
#[case::cgi_drops_uppercase_http("", &[("HTTP_PROXY", PROXY), ("REQUEST_METHOD", "GET")], "http://api.example.com", "direct")]
#[case::cgi_keeps_lowercase_http("", &[("REQUEST_METHOD", "GET"), ("http_proxy", PROXY)], "http://api.example.com", "proxy.local:3128")]
#[case::no_proxy_suffix("", &[("HTTPS_PROXY", PROXY), ("NO_PROXY", "other.org, .Example.com")], "https://API.example.com", "direct")]
#[case::no_proxy_exact("", &[("HTTPS_PROXY", PROXY), ("no_proxy", "example.com")], "https://example.com", "direct")]
#[case::no_proxy_ipv6("", &[("HTTPS_PROXY", PROXY), ("NO_PROXY", "::1")], "https://[::1]:8443", "direct")]
#[case::no_proxy_ipv6_digit_tail_as_port("", &[("HTTPS_PROXY", PROXY), ("NO_PROXY", "fe80:")], "https://[fe80::1]", "direct")]
#[case::no_proxy_ipv6_hex_tail_kept("", &[("HTTPS_PROXY", PROXY), ("NO_PROXY", "fe80:")], "https://[fe80::a]", "proxy.local:3128")]
#[case::no_proxy_star("", &[("HTTPS_PROXY", PROXY), ("NO_PROXY", "*")], "https://api.example.com", "direct")]
#[case::no_proxy_other_host("", &[("HTTPS_PROXY", PROXY), ("NO_PROXY", "notexample.com")], "https://example.com", "proxy.local:3128")]
#[case::all_proxy_on_default_path("", &[("ALL_PROXY", "http://all.local:8080")], "https://api.example.com", "all.local:8080")]
#[case::scheme_proxy_beats_all("", &[("ALL_PROXY", "http://all.local:8080"), ("HTTPS_PROXY", PROXY)], "https://api.example.com", "proxy.local:3128")]
#[case::decided_per_scheme("", &[("HTTP_PROXY", PROXY)], "https://api.example.com", "direct")]
#[case::missing_scheme_prefixed("", &[("HTTPS_PROXY", "proxy.local:3128")], "https://api.example.com", "proxy.local:3128")]
#[case::default_port("", &[("HTTPS_PROXY", "http://proxy.local")], "https://api.example.com", "proxy.local:80")]
#[case::decoded_credentials("", &[("HTTPS_PROXY", "http://us%40er:p%40ss%3Aword@proxy.local:3128")], "https://api.example.com", "us@er:p@ss:word@proxy.local:3128")]
#[case::username_without_password("", &[("HTTPS_PROXY", "http://user@proxy.local:3128")], "https://api.example.com", "user:@proxy.local:3128")]
#[case::unsupported_scheme("", &[("HTTPS_PROXY", "socks5://user:secret@proxy.local:1080")], "https://api.example.com", "unsupported socks5")]
#[case::invalid_port("", &[("HTTPS_PROXY", "http://user:secret@proxy.local:99999")], "https://api.example.com", "invalid https")]
#[case::invalid_escape("", &[("HTTPS_PROXY", "http://user:%FF@proxy.local:3128")], "https://api.example.com", "invalid https")]
#[case::fallback_when_disabled(FALLBACK, &[("HTTP_PROXY", PROXY)], "http://api.example.com", "proxy.local:3128")]
#[case::fallback_by_environment(DISABLED, &[("AIOHTTP_TRUST_ENV", "true"), ("HTTP_PROXY", PROXY)], "http://api.example.com", "proxy.local:3128")]
#[case::fallback_ignores_all_proxy(FALLBACK, &[("ALL_PROXY", PROXY)], "https://api.example.com", "direct")]
#[case::fallback_respects_no_proxy(FALLBACK, &[("HTTP_PROXY", PROXY), ("NO_PROXY", "example.com")], "http://example.com", "direct")]
#[case::fallback_drops_https_proxy(FALLBACK, &[("HTTPS_PROXY", "https://user:secret@proxy.local:443")], "https://api.example.com", "direct warn https https")]
#[case::fallback_has_no_prefix(FALLBACK, &[("HTTP_PROXY", "proxy.local:3128")], "http://api.example.com", "unsupported proxy.local")]
#[case::fallback_reads_netrc(FALLBACK, &[("HTTP_PROXY", PROXY), ("NETRC", "~/.netrc")], "http://api.example.com", "netrc-user:netrc-pass@proxy.local:3128")]
#[case::fallback_netrc_default(FALLBACK, &[("HTTP_PROXY", "http://other.local:1"), ("NETRC", "~/.netrc")], "http://api.example.com", "fallback-user:fallback-pass@other.local:1")]
#[case::fallback_url_beats_netrc(FALLBACK, &[("HTTP_PROXY", "http://url:pass@proxy.local:3128"), ("NETRC", "~/.netrc")], "http://api.example.com", "url:pass@proxy.local:3128")]
#[case::fallback_home_netrc(FALLBACK, &[("HOME", "~"), ("HTTP_PROXY", PROXY)], "http://api.example.com", "netrc-user:netrc-pass@proxy.local:3128")]
#[case::fallback_missing_home_netrc(FALLBACK, &[("HOME", "/nonexistent"), ("HTTP_PROXY", PROXY)], "http://api.example.com", "proxy.local:3128")]
#[case::fallback_missing_named_netrc(FALLBACK, &[("HTTP_PROXY", PROXY), ("NETRC", "/nonexistent/netrc")], "http://api.example.com", "proxy.local:3128 warn netrc")]
#[case::fallback_invalid_netrc(FALLBACK, &[("HTTP_PROXY", PROXY), ("NETRC", "~/invalid")], "http://api.example.com", "proxy.local:3128 warn netrc")]
fn http_proxies_proxy_policy_tests_behavior(
    #[case] settings: &str,
    #[case] variables: &[(&str, &str)],
    #[case] target: &str,
    #[case] expected: &str,
) {
    let case = thread::current().name().unwrap().replace("::", "-");
    let home = env::temp_dir().join(format!("betterlite-proxy-{}-{case}", process::id()));
    fs::create_dir_all(&home).unwrap();
    let netrc = "machine proxy.local login netrc-user password netrc-pass\ndefault login fallback-user password fallback-pass\n";
    fs::write(home.join(".netrc"), netrc).unwrap();
    fs::write(home.join("invalid"), "machine").unwrap();
    let home_text = home.display().to_string();
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.replace('~', &home_text)))
        .collect();
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(settings)
    .unwrap();
    let policy = ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, &environment).unwrap();
    fs::remove_dir_all(&home).unwrap();
    assert_eq!(render(&policy, target), expected);
    assert!(!format!("{policy:?}").contains("secret"));
}

fn render_websocket(policy: &ProxyPolicy, target: &str) -> String {
    let url = Url::parse(target).unwrap();
    match policy.websocket_route(&url) {
        None => "direct".to_owned(),
        Some(ProxyRoute::Forward(server)) => format!("{}:{}", server.host, server.port),
        Some(ProxyRoute::Unsupported { scheme }) => format!("unsupported {scheme}"),
        Some(ProxyRoute::Invalid { name }) => format!("invalid {name}"),
    }
}

fn policy_from(settings: &str, variables: &[(&str, &str)]) -> ProxyPolicy {
    let environment: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(settings)
    .unwrap();
    ProxyPolicy::resolve(&config.litellm_settings.proxy_trust, &environment).unwrap()
}

#[rstest]
#[case::wss_prefers_wss("", &[("WSS_PROXY", "http://wss.local:1"), ("SOCKS_PROXY", "socks5://socks.local:2"), ("HTTPS_PROXY", "http://https.local:3")], "wss://api.example.com", "wss.local:1")]
#[case::wss_socks_before_https("", &[("SOCKS_PROXY", "socks5://socks.local:2"), ("HTTPS_PROXY", "http://https.local:3")], "wss://api.example.com", "unsupported socks5")]
#[case::wss_https("", &[("HTTPS_PROXY", "http://https.local:3")], "wss://api.example.com", "https.local:3")]
#[case::wss_ignores_ws_and_http("", &[("WS_PROXY", "http://ws.local:4"), ("HTTP_PROXY", "http://http.local:5")], "wss://api.example.com", "direct")]
#[case::ws_prefers_ws("", &[("WS_PROXY", "http://ws.local:4"), ("SOCKS_PROXY", "socks5://socks.local:2"), ("HTTPS_PROXY", "http://https.local:3"), ("HTTP_PROXY", "http://http.local:5")], "ws://api.example.com", "ws.local:4")]
#[case::ws_socks_before_https("", &[("SOCKS_PROXY", "socks5h://socks.local:2"), ("HTTPS_PROXY", "http://https.local:3")], "ws://api.example.com", "unsupported socks5h")]
#[case::ws_https_before_http("", &[("HTTPS_PROXY", "http://https.local:3"), ("HTTP_PROXY", "http://http.local:5")], "ws://api.example.com", "https.local:3")]
#[case::ws_http("", &[("HTTP_PROXY", "http://http.local:5")], "ws://api.example.com", "http.local:5")]
#[case::ws_ignores_wss("", &[("WSS_PROXY", "http://wss.local:1")], "ws://api.example.com", "direct")]
#[case::all_proxy_ignored("", &[("ALL_PROXY", "http://all.local:8080")], "wss://api.example.com", "direct")]
#[case::socks_http_value_rewritten("", &[("SOCKS_PROXY", "http://proxy.local:1080")], "wss://api.example.com", "unsupported socks5h")]
#[case::socks_bare_value_rewritten("", &[("SOCKS_PROXY", "proxy.local:1080")], "wss://api.example.com", "unsupported socks5h")]
#[case::no_proxy_exact("", &[("HTTPS_PROXY", "http://https.local:3"), ("NO_PROXY", "example.com")], "wss://example.com", "direct")]
#[case::no_proxy_default_port("", &[("HTTPS_PROXY", "http://https.local:3"), ("NO_PROXY", "example.com:443")], "wss://example.com", "direct")]
#[case::no_proxy_other_port("", &[("HTTPS_PROXY", "http://https.local:3"), ("NO_PROXY", "example.com:8443")], "wss://example.com", "https.local:3")]
#[case::no_proxy_ws_default_port("", &[("WS_PROXY", "http://ws.local:4"), ("NO_PROXY", "example.com:80")], "ws://example.com", "direct")]
#[case::no_proxy_star("", &[("HTTPS_PROXY", "http://https.local:3"), ("NO_PROXY", "*")], "wss://api.example.com", "direct")]
#[case::disabled_by_environment("", &[("DISABLE_AIOHTTP_TRUST_ENV", " TRUE "), ("HTTPS_PROXY", "http://https.local:3")], "wss://api.example.com", "direct")]
#[case::disabled_by_setting(DISABLED, &[("HTTPS_PROXY", "http://https.local:3")], "wss://api.example.com", "direct")]
#[case::invalid_proxy("", &[("HTTPS_PROXY", "http://user:secret@proxy.local:99999")], "wss://api.example.com", "invalid https")]
fn websocket_route_behavior(
    #[case] settings: &str,
    #[case] variables: &[(&str, &str)],
    #[case] target: &str,
    #[case] expected: &str,
) {
    let policy = policy_from(settings, variables);
    assert_eq!(render_websocket(&policy, target), expected);
    assert!(!format!("{policy:?}").contains("secret"));
}

#[rstest]
#[case::disable("DISABLE_AIOHTTP_TRUST_ENV")]
#[case::enable("AIOHTTP_TRUST_ENV")]
fn shared_env_proxy_trust(#[case] name: &str) {
    let mut environment = BTreeMap::from([
        (name.to_owned(), " Yes ".to_owned()),
        (
            "HTTP_PROXY".to_owned(),
            "http://proxy.local:3128".to_owned(),
        ),
    ]);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    assert_eq!(
        policy.primary.is_empty(),
        name == "DISABLE_AIOHTTP_TRUST_ENV"
    );
    assert_eq!(policy.fallback.is_empty(), name != "AIOHTTP_TRUST_ENV");
    environment.insert(name.to_owned(), String::new());
    let defaults = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    assert!(!defaults.primary.is_empty());
    assert!(defaults.fallback.is_empty());
    environment.insert(name.to_owned(), "maybe".to_owned());
    let error = ProxyPolicy::resolve(&ProxyTrust::default(), &environment)
        .unwrap_err()
        .to_string();
    assert!(error.contains(name));
    assert!(!error.contains("maybe"));
}

#[test]
fn httpx_exchange_route() {
    let policy = resolve_httpx(&BTreeMap::from([
        (
            "HTTPS_PROXY".to_owned(),
            "https://proxy.example:8443".to_owned(),
        ),
        ("NO_PROXY".to_owned(), "api.openai.com".to_owned()),
    ]));
    assert_eq!(
        render(&policy, "https://api.openai.com/v1/moderations"),
        "direct"
    );
    assert_eq!(
        render(&policy, "https://auth.openai.com/oauth/token"),
        "proxy.example:8443"
    );
    let (mount, _) = policy.primary.get_key_value("https").unwrap();
    assert_eq!(mount.scheme, Scheme::Https);
}

const AUTH: &str = "auth.openai.com";
const BOOKS: &str = "xn--bcher-kva.example";
const WWW_BOOKS: &str = "www.xn--bcher-kva.example";
const VIA_PROXY: &str = "proxy.local:3128";
const GARAY: &str = "https://auth.openai.com:\u{10d44}\u{10d44}\u{10d43}";
const ARABIC: &str = "https://auth.openai.com:\u{668}_\u{664}\u{664}\u{663}";
const SEPARATOR_STAR: &str = "\u{1c}*\u{1d}\u{1e}\u{1f}";

#[rstest]
#[case::uppercase("https://AUTH.OPENAI.COM", AUTH, "direct")]
#[case::decode_upper("https://XN--BAD", AUTH, "invalid no")]
#[case::decode_lower("https://xn--bad", AUTH, "invalid no")]
#[case::empty_alabel("https://Xn--", AUTH, "invalid no")]
#[case::decode_valid("https://XN--BCHER-KVA.example", BOOKS, "direct")]
#[case::decode_later("https://xn--bcher-kva.XN--BAD", AUTH, "invalid no")]
#[case::encode_bad_alabel("https://XN--BAD.b\u{fc}cher.example", AUTH, "invalid no")]
#[case::skip_later("https://www.XN--BAD", AUTH, VIA_PROXY)]
#[case::skip_bare("XN--BAD", AUTH, VIA_PROXY)]
#[case::unicode_first("https://b\u{fc}cher.example", BOOKS, "direct")]
#[case::unicode_later("https://www.B\u{dc}CHER.example", WWW_BOOKS, "direct")]
#[case::encode_bare("b\u{fc}cher.example", BOOKS, "invalid no")]
#[case::encode_wildcard("https://*.b\u{fc}cher.example", WWW_BOOKS, "invalid no")]
#[case::decomposed("https://bu\u{0308}cher.example", BOOKS, "invalid no")]
#[case::invisible("https://a\u{200b}uth.openai.com", AUTH, "invalid no")]
#[case::fullwidth_first("https://\u{ff41}uth.openai.com", AUTH, "invalid no")]
#[case::fullwidth_later("https://auth.\u{ff4f}penai.com", AUTH, "invalid no")]
#[case::fullwidth_dot("https://auth\u{ff0e}openai.com", AUTH, "direct")]
#[case::percent_encoded("https://%61uth.openai.com", AUTH, VIA_PROXY)]
#[case::empty_https("://auth.openai.com", AUTH, "direct")]
#[case::empty_http("://auth.openai.com", "http://auth.openai.com", "direct")]
#[case::https_only("https://auth.openai.com", "http://auth.openai.com", VIA_PROXY)]
#[case::empty_exact("://auth.openai.com", "sub.auth.openai.com", VIA_PROXY)]
#[case::empty_port("://auth.openai.com:443", AUTH, VIA_PROXY)]
#[case::positive("https://auth.openai.com:+443", AUTH, "direct")]
#[case::fullwidth_port("https://auth.openai.com:\u{ff14}\u{ff14}\u{ff13}", AUTH, "direct")]
#[case::garay(GARAY, AUTH, "invalid no")]
#[case::arabic_port(ARABIC, "auth.openai.com:8443", "direct")]
#[case::wide("https://auth.openai.com:65536", AUTH, VIA_PROXY)]
#[case::ipv6("::1", "[::1]", "direct")]
#[case::ipv6_tail("::1:443", "[::1:443]", "direct")]
#[case::ipv6_signed("::1:+443", "[::1:443]", "invalid no")]
#[case::bare_brackets("[::1]:443", "[::1]", "invalid no")]
#[case::ipv6_unbracketed("https://::1:+443", "[::1]", "invalid no")]
#[case::ipv6_bad_literal("https://[::1:+443]", "[::1:443]", "invalid no")]
#[case::ipv6_port("https://[::1]:+443", "[::1]", "direct")]
#[case::ipv4_invalid("https://999.0.0.1", "example.org", "invalid no")]
#[case::error_after_match("auth.openai.com, https://XN--BAD", AUTH, "invalid no")]
#[case::star_clears_error("https://XN--BAD, *", AUTH, "direct")]
#[case::last_at("https://a:b@c@host/path@other:bad", "host", "direct")]
#[case::scheme_case("HTTPS://host:443", "host", VIA_PROXY)]
#[case::signed_zero("http://host:-0", "http://host:0", "direct")]
#[case::negative("http://host:-80", "http://host", VIA_PROXY)]
#[case::separator("https://host:4__43", "host", "invalid no")]
#[case::ipv6_case("https://[::A]", "[::a]", VIA_PROXY)]
#[case::ipv6_spelling("0:0:0:0:0:0:0:1", "[::1]", VIA_PROXY)]
#[case::ipv4("127.0.0.1/8", "127.0.0.1", "direct")]
#[case::no_short_ipv4("https://127.1", "127.0.0.1", VIA_PROXY)]
#[case::empty_entries(" , , ", "host", VIA_PROXY)]
#[case::localhost("LOCALHOST", "sub.localhost", VIA_PROXY)]
#[case::subdomain(".example.com", "sub.example.com", "direct")]
#[case::root(".example.com", "example.com", VIA_PROXY)]
#[case::suffix("example.com", "sub.example.com", "direct")]
#[case::boundary("example.com", "noexample.com", VIA_PROXY)]
#[case::bare_alabel(BOOKS, BOOKS, VIA_PROXY)]
#[case::noncanonical("https://xn---bbk", "host", "invalid no")]
#[case::bad_sibling("https://xn--bcher-kva._test", "host", "invalid no")]
#[case::replace_mount("https://", "host", "direct")]
#[case::tied_mount("https://*", "host", VIA_PROXY)]
#[case::specific_mount("ftp://*", "ftp://host", "direct")]
#[case::bad_zone("https://[::1%]", "host", "invalid no")]
#[case::two_zones("https://[::1%a%b]", "host", "invalid no")]
#[case::control("https://ho\tst", "host", "invalid no")]
#[case::url_limit(&format!("https://host/{}", "a".repeat(0xFFF3)), "host", "direct")]
#[case::url_long(&format!("https://host/{}", "a".repeat(0xFFF4)), "host", "invalid no")]
#[case::digit_limit(&format!("https://host:{}", "9".repeat(4_300)), "host", VIA_PROXY)]
#[case::digits_long(&format!("https://host:{}", "9".repeat(4_301)), "host", "invalid no")]
#[case::after_nine("https://host:\u{66a}", "host", "invalid no")]
#[case::label_limit(&format!("https://{}.\u{fc}", "a".repeat(63)), "host", VIA_PROXY)]
#[case::label_long(&format!("https://{}.\u{fc}", "a".repeat(64)), "host", "invalid no")]
#[case::leading_dash("https://-a.\u{fc}", "host", "invalid no")]
#[case::trailing_dash("https://a-.\u{fc}", "host", "invalid no")]
#[case::reserved("https://ab--cd.\u{fc}", "host", "invalid no")]
#[case::escaped_alabel("https://xn--bcher-kv%61", "host", "invalid no")]
#[case::port_only("https://:8443", "host:8443", "direct")]
#[case::root_dot("https://a\u{ff61}b\u{3002}", "a.b.", "direct")]
#[case::decode_limit(&format!("https://{BOOKS}.{}", "a".repeat(232)), "host", VIA_PROXY)]
#[case::decode_long(&format!("https://{BOOKS}.{}", "a".repeat(233)), "host", "invalid no")]
#[case::encode_limit(&format!("https://{}\u{fc}", "a.".repeat(123)), "host", VIA_PROXY)]
#[case::encode_long(&format!("https://{}\u{fc}", "a.".repeat(124)), "host", "invalid no")]
#[case::star_first(" *, https://XN--BAD", AUTH, "direct")]
#[case::empty_port_text("https://host:", "host:80", "direct")]
#[case::spaced_port("https://host: +0080 /path", "host:80", "direct")]
#[case::port_sign("https://host:+", "host", "invalid no")]
#[case::leading_separator("https://host:_443", "host", "invalid no")]
#[case::trailing_separator("https://host:443_", "host", "invalid no")]
#[case::http_default("http://host:80", "http://host:81", "direct")]
#[case::ws_default("ws://host:80", "ws://host:81", "direct")]
#[case::wss_default("wss://host:443", "wss://host:81", "direct")]
#[case::ftp_default("ftp://host:21", "ftp://host:81", "direct")]
#[case::bare_port("host:443", "host", VIA_PROXY)]
#[case::explicit_port("://host:443", "http://host:443", "direct")]
#[case::ipv6_scope("fe80::1%eth0", "[fe80::1]", VIA_PROXY)]
#[case::ipv4_leading_zero("https://01.2.3.4", "1.2.3.4", "invalid no")]
#[case::ipv4_shaped_bare("999.0.0.1", "host", VIA_PROXY)]
#[case::no_subdomain(".example.com", ".example.com", VIA_PROXY)]
#[case::no_prefix("example.com", ".example.com", VIA_PROXY)]
#[case::empty_inner_label("https://b\u{fc}cher..example", "host", "invalid no")]
#[case::valid_dash("https://a-b.b\u{fc}cher", "a-b.xn--bcher-kva", "direct")]
#[case::mixed_alabel(
    "https://xn--bcher-kva.b\u{fc}cher",
    "xn--bcher-kva.xn--bcher-kva",
    "direct"
)]
#[case::emoji("https://\u{1f600}.example", "host", "invalid no")]
#[case::emoji_alabel("https://xn--e28h.example", "host", "invalid no")]
#[case::tatweel("https://a\u{640}b.example", "host", "invalid no")]
#[case::middle_dot("https://l\u{b7}l.example", "xn--ll-0ea.example", "direct")]
#[case::misplaced_dot("https://a\u{b7}b.example", "host", "invalid no")]
#[case::valid_tsek("https://a\u{f0b}b.example", "host", VIA_PROXY)]
#[case::iteration_mark("https://a\u{3031}b.example", "host", "invalid no")]
#[case::connector("https://a\u{203f}b.example", "host", "invalid no")]
#[case::decimal_label("https://b\u{fc}cher.v2", "xn--bcher-kva.v2", "direct")]
#[case::ipv4_exact("127.0.0.1/8", "custom://sub.127.0.0.1", VIA_PROXY)]
#[case::relative_query("//auth.openai.com/?next=https://other", AUTH, "direct")]
#[case::relative_path("//auth.openai.com/path?url=https://example.org", AUTH, "direct")]
#[case::fragment_host("//auth.openai.com#https://other", "other", VIA_PROXY)]
#[case::relative_colon(":://other", AUTH, "invalid no")]
#[case::relative_slashes(":////foo", AUTH, "invalid no")]
#[case::relative_no_authority(":////auth.openai.com", AUTH, "invalid no")]
#[case::empty_userinfo("://@//host", AUTH, "invalid no")]
#[case::empty_port_slashes("://://host", AUTH, "invalid no")]
#[case::userinfo_slashes("://user@//host", AUTH, VIA_PROXY)]
#[case::port_slashes("://:0//host", "host:0", "direct")]
#[case::host_slashes("://auth.openai.com//host", AUTH, "direct")]
#[case::scheme_slashes("https:////host", AUTH, VIA_PROXY)]
#[case::path_scheme("https:path?url=http://other:bad", AUTH, VIA_PROXY)]
#[case::invalid_scheme("1notascheme://host:bad", AUTH, VIA_PROXY)]
#[case::custom_scheme("a+1.b-c://host", "a+1.b-c://host", "direct")]
#[case::separator_url("\u{1c}https://auth.openai.com\u{1f}", AUTH, "direct")]
#[case::separator_list("other, \u{1d}\u{1e}auth.openai.com\u{1c} ", AUTH, "direct")]
#[case::separator_star(SEPARATOR_STAR, AUTH, "direct")]
#[case::separator_inside("https://ho\u{1c}st", "host", "invalid no")]
#[case::before_separator("\u{1b}*", AUTH, "invalid no")]
#[case::katakana_dot("https://\u{30ab}\u{30fb}\u{30ca}.jp", "xn--lck2c6g.jp", "direct")]
#[case::katakana_alabel("https://xn--lck2c6g.example", "xn--lck2c6g.example", "direct")]
#[case::hiragana_dot("https://\u{30fb}\u{3042}.jp", "xn--l8j3u.jp", "direct")]
#[case::han_dot("https://\u{30fb}\u{5c71}.jp", "xn--vek712k.jp", "direct")]
#[case::katakana_missing("https://a\u{30fb}b.jp", "host", "invalid no")]
#[case::katakana_bad_alabel("https://xn--ab-3n4a.jp", "host", "invalid no")]
#[case::dot_other_label("https://\u{30fb}.\u{30ab}", "host", "invalid no")]
#[case::greek_sign("https://\u{375}\u{3b1}.gr", "xn--wva4j.gr", "direct")]
#[case::greek_alabel("https://xn--wva4j.gr", "xn--wva4j.gr", "direct")]
#[case::greek_last("https://\u{3b1}\u{375}.gr", "host", "invalid no")]
#[case::greek_bad_alabel("https://xn--wva3j.gr", "host", "invalid no")]
#[case::greek_wrong_script("https://\u{375}a.gr", "host", "invalid no")]
#[case::hebrew_single("https://\u{5d0}\u{5f3}.il", "xn--4db4e.il", "direct")]
#[case::hebrew_single_alabel("https://xn--4db4e.il", "xn--4db4e.il", "direct")]
#[case::hebrew_double("https://\u{5d0}\u{5f4}.il", "xn--4db6e.il", "direct")]
#[case::hebrew_double_alabel("https://xn--4db6e.il", "xn--4db6e.il", "direct")]
#[case::hebrew_first("https://\u{5f3}\u{5d0}.il", "host", "invalid no")]
#[case::hebrew_bad_single("https://xn--4db3e.il", "host", "invalid no")]
#[case::hebrew_wrong_script("https://\u{627}\u{5f4}.il", "host", "invalid no")]
#[case::hebrew_bad_double("https://xn--4db5e.il", "host", "invalid no")]
#[case::old_jamo("https://\u{1100}.example", "host", "invalid no")]
#[case::old_jamo_alabel("https://xn--ypd.example", "host", "invalid no")]
#[case::jamo_extension_a("https://\u{a960}.example", "host", "invalid no")]
#[case::jamo_extension_b("https://xn--z88b.example", "host", "invalid no")]
#[case::hangul_syllable("https://\u{ac00}.example", "xn--o39a.example", "direct")]
#[case::unknown_bidi("https://\u{1c8a}.example", "host", "invalid no")]
#[case::unknown_bidi_alabel("https://xn--d4f.example", "host", "invalid no")]
#[case::unicode_15_1("https://\u{2ebf0}.example", "xn--8g0n.example", "direct")]
#[case::mixed_digits("https://\u{627}\u{661}\u{6f0}.example", "host", "invalid no")]
#[case::mixed_digits_alabel("https://xn--mgb0j2q.example", "host", "invalid no")]
#[case::arabic_digits("https://\u{627}\u{661}.example", "xn--mgb0j.example", "direct")]
#[case::extended_digits("https://\u{627}\u{6f0}.example", "xn--mgb61b.example", "direct")]
#[case::reversed_digits("https://\u{627}\u{6f0}\u{661}.example", "host", "invalid no")]
#[case::middle_dot_left("https://a\u{b7}l.example", "host", "invalid no")]
#[case::middle_dot_right("https://l\u{b7}a.example", "host", "invalid no")]
#[case::musical_mark("https://a\u{1d167}.example", "host", "invalid no")]
#[case::symbol_mark("https://a\u{20d0}.example", "host", "invalid no")]
#[case::unknown_before_lowercase("https://\u{a7cb}.example", "host", "invalid no")]
#[case::unknown_later_label("https://www.\u{a7dc}.example", "host", "invalid no")]
#[case::known_lowercase("https://\u{264}.example", "xn--3na.example", "direct")]
#[case::cherokee_alabel("https://xn--58d.example", "xn--58d.example", "direct")]
#[case::cherokee_last_alabel("https://xn--lce.example", "xn--lce.example", "direct")]
#[case::cherokee_unicode("https://\u{13a0}.example", "host", "invalid no")]
#[case::cherokee_last_unicode("https://\u{13f5}.example", "host", "invalid no")]
#[case::cherokee_lowercase("https://\u{ab70}.example", "host", "invalid no")]
#[case::cherokee_lowercase_alabel("https://xn--kz9a.example", "host", "invalid no")]
#[case::query_boundary("//auth.openai.com?url=https://other", AUTH, "direct")]
#[case::fragment_boundary("//auth.openai.com#https://other", AUTH, "direct")]
#[case::hebrew_wrong_script_alabel("https://xn--5eb5h.il", "host", "invalid no")]
#[case::geresh_after_arabic("https://\u{627}\u{5f3}.il", "host", "invalid no")]
#[case::geresh_after_arabic_alabel("https://xn--4eb7h.il", "host", "invalid no")]
#[case::numeric_match(
    "custom://\u{30ab}\u{30fb}\u{30ca}.1",
    "custom://xn--lck2c6g.1",
    "direct"
)]
#[case::numeric_distinct(
    "custom://\u{30ab}\u{30fb}\u{30ca}.1",
    "custom://xn--bcher-kva.1",
    VIA_PROXY
)]
#[case::numeric_suffix("custom://xn--bcher-kva.1", "custom://xn--bcher-kva.2", VIA_PROXY)]
#[case::numeric_wildcard(".1", "custom://xn--bcher-kva.1", "direct")]
#[case::numeric_bare_alabel("xn--bcher-kva.1", "custom://xn--bcher-kva.1", VIA_PROXY)]
#[case::numeric_decode_later(".xn--bcher-kva.1", "custom://xn--lck2c6g.xn--bcher-kva.1", VIA_PROXY)]
#[case::numeric_skip_later(".xn--bcher-kva.1", "custom://www.xn--bcher-kva.1", "direct")]
#[case::all_relative_tie("all:path?url=https://other", "all://host", VIA_PROXY)]
#[case::all_upper_tie("ALL://*", "all://host", VIA_PROXY)]
#[case::all_replaced("all://", "all://host", "direct")]
#[case::all_specific("all://host", "all://host", "direct")]
#[case::specific_relative("custom:path?url=https://other", "custom://host", "direct")]
#[case::numeric_uppercase("custom://xn--bcher-kva.1", "custom://XN--BCHER-KVA.1", "direct")]
#[case::custom_uppercase("custom://host", "custom://HOST", "direct")]
fn httpx_exclusion_route(#[case] exclusions: &str, #[case] url: &str, #[case] expected: &str) {
    let policy = resolve_httpx(&BTreeMap::from([
        ("ALL_PROXY".to_owned(), PROXY.to_owned()),
        ("HTTPS_PROXY".to_owned(), PROXY.to_owned()),
        ("HTTP_PROXY".to_owned(), PROXY.to_owned()),
        ("NO_PROXY".to_owned(), exclusions.to_owned()),
    ]));
    if expected == "invalid no" {
        assert!(
            matches!(policy.primary.get("no"), Some(ProxyRoute::Invalid { name }) if name == "no")
        );
    } else {
        assert!(!policy.primary.contains_key("no"));
    }
    if exclusions == SEPARATOR_STAR || exclusions.split(',').any(|entry| entry.trim() == "*") {
        assert!(policy.primary.is_empty());
    }
    let prefix = if url.contains("://") { "" } else { "https://" };
    assert_eq!(render(&policy, &format!("{prefix}{url}")), expected);
}

#[test]
fn httpx_invalid_without_proxy() {
    let policy = resolve_httpx(&BTreeMap::from([(
        "NO_PROXY".to_owned(),
        "host:bad".to_owned(),
    )]));
    assert!(matches!(policy.primary.get("no"), Some(ProxyRoute::Invalid { name }) if name == "no"));
    assert_eq!(render(&policy, "https://other.example"), "invalid no");
}

#[test]
fn httpx_mount_priority() {
    let policy = resolve_httpx(&BTreeMap::from([
        (
            "HTTPS_PROXY".to_owned(),
            "http://primary.example:443".to_owned(),
        ),
        (
            "ALL_PROXY".to_owned(),
            "https://fallback.example".to_owned(),
        ),
        ("SOCKS_PROXY".to_owned(), "http://socks.example".to_owned()),
    ]));
    assert_eq!(policy.primary.len(), 2);
    let (primary, _) = policy.primary.get_key_value("https").unwrap();
    let (fallback, _) = policy.primary.get_key_value("all").unwrap();
    assert_eq!(primary.scheme, Scheme::Http);
    assert_eq!(fallback.scheme, Scheme::Https);
    assert_eq!(
        render(&policy, "https://auth.openai.com"),
        "primary.example:443"
    );
    assert_eq!(
        render(&policy, "http://example.org"),
        "fallback.example:443"
    );
    assert_ne!(primary, fallback);
    assert!(fallback < primary);
    let other = resolve_httpx(&BTreeMap::from([(
        "HTTPS_PROXY".to_owned(),
        "https://primary.example".to_owned(),
    )]));
    let (secure, _) = other.primary.get_key_value("https").unwrap();
    assert_eq!(primary, secure);
    assert_eq!(primary.cmp(secure), Ordering::Equal);
    assert_eq!(primary.partial_cmp(fallback), Some(Ordering::Greater));
}

const HTTP: Scheme = Scheme::Http;
const HTTPS: Scheme = Scheme::Https;

#[derive(Clone, Copy)]
enum Outcome {
    Use(&'static str, u16, Scheme),
    Reject,
    Unsupported,
    Ignore,
    Deferred,
}

#[rstest]
#[case::bare("ALL_PROXY", "https", "proxy.example", Use("proxy.example", 80, HTTP))]
#[case::short_ipv4("HTTPS_PROXY", "https", "http://127.1:8080", Use("127.1", 8080, HTTP))]
#[case::ipv4(
    "HTTP_PROXY",
    "http",
    "http://127.0.0.1:8080",
    Use("127.0.0.1", 8080, HTTP)
)]
#[case::leading_zero("HTTPS_PROXY", "https", "https://127.0.0.01", Outcome::Reject)]
#[case::over_octet("HTTP_PROXY", "https", "http://256.0.0.1", Outcome::Reject)]
#[case::mapped_ipv4(
    "HTTP_PROXY",
    "http",
    "http://127\u{3002}0\u{3002}0\u{3002}01:3128",
    Use("127.0.0.01", 3128, HTTP)
)]
#[case::copy_ipv4(
    "HTTP_PROXY",
    "https",
    "http://u@127\u{3002}0\u{3002}0\u{3002}01:3128",
    Outcome::Reject
)]
#[case::unused_ipv4(
    "HTTP_PROXY",
    "https",
    "http://127\u{3002}0\u{3002}0\u{3002}01:3128",
    Outcome::Ignore
)]
#[case::space(
    "HTTP_PROXY",
    "http",
    "http://proxy host:8080",
    Use("proxy%20host", 8080, HTTP)
)]
#[case::braces(
    "HTTP_PROXY",
    "http",
    "http://proxy{test}.example:8080",
    Use("proxy{test}.example", 8080, HTTP)
)]
#[case::rtl_sibling(
    "HTTP_PROXY",
    "http",
    "http://3proxy.\u{645}\u{62b}\u{627}\u{644}:8080",
    Use("3proxy.xn--mgbh0fb", 8080, HTTP)
)]
#[case::unknown_bidi("HTTP_PROXY", "https", "http://\u{088f}.example", Outcome::Reject)]
#[case::root_dot(
    "ALL_PROXY",
    "https",
    "https://B\u{dc}CHER.example.",
    Use("xn--bcher-kva.example.", 443, HTTPS)
)]
#[case::mixed_labels(
    "ALL_PROXY",
    "http",
    "https://xn--bcher-kva.\u{4f8b}\u{5b50}",
    Use("xn--bcher-kva.xn--fsqu00a", 443, HTTPS)
)]
#[case::han_zero(
    "HTTPS_PROXY",
    "https",
    "https://\u{3007}.example",
    Use("xn--w6j.example", 443, HTTPS)
)]
#[case::tatweel(
    "HTTPS_PROXY",
    "https",
    "https://\u{645}\u{62b}\u{640}\u{627}\u{644}.example",
    Outcome::Reject
)]
#[case::middle_dot(
    "HTTPS_PROXY",
    "https",
    "https://l\u{b7}l.example",
    Use("xn--ll-0ea.example", 443, HTTPS)
)]
#[case::wrong_context("HTTP_PROXY", "https", "http://a\u{b7}b.example", Outcome::Reject)]
#[case::fullwidth("ALL_PROXY", "https", "https://\u{ff50}roxy.example", Outcome::Reject)]
#[case::nfc("ALL_PROXY", "https", "https://e\u{301}.example", Outcome::Reject)]
#[case::domain_user(
    "HTTPS_PROXY",
    "https",
    "https://DOMAIN\\alice:pw@proxy.example:8443",
    Use("proxy.example", 8443, HTTPS)
)]
#[case::last_at(
    "ALL_PROXY",
    "https",
    "https://us@er:pw:1@proxy.example/a@host:bad",
    Use("proxy.example", 443, HTTPS)
)]
#[case::lossy(
    "ALL_PROXY",
    "http",
    "https://user:%FF@proxy.example",
    Use("proxy.example", 443, HTTPS)
)]
#[case::signed_port(
    "HTTPS_PROXY",
    "https",
    "https://proxy.example:+8443",
    Use("proxy.example", 8443, HTTPS)
)]
#[case::wide_port("HTTP_PROXY", "https", "http://proxy.example:99999", Outcome::Deferred)]
#[case::empty_host("HTTP_PROXY", "https", "http://:8080", Outcome::Deferred)]
#[case::unused_bad_port("HTTP_PROXY", "https", "http://proxy.example:bad", Outcome::Reject)]
#[case::selected_bad_port("HTTPS_PROXY", "https", "https://proxy.example:bad", Outcome::Reject)]
#[case::control("HTTP_PROXY", "https", "http://pro\txy.example", Outcome::Reject)]
#[case::url_limit(
    "HTTPS_PROXY",
    "https",
    "https://proxy.example/{N}",
    Use("proxy.example", 443, HTTPS)
)]
#[case::url_long("HTTPS_PROXY", "https", "https://proxy.example/{N}a", Outcome::Reject)]
#[case::path_no_copy(
    "HTTPS_PROXY",
    "https",
    "https://proxy.example/{P}",
    Use("proxy.example", 443, HTTPS)
)]
#[case::path_long(
    "HTTPS_PROXY",
    "https",
    "https://u:p@proxy.example/{P}",
    Outcome::Reject
)]
#[case::encoded_dots(
    "HTTPS_PROXY",
    "https",
    "https://u:p@proxy.example/{P}/%2e%2e",
    Outcome::Reject
)]
#[case::literal_dots(
    "HTTPS_PROXY",
    "https",
    "https://u:p@proxy.example/{P}/..",
    Use("proxy.example", 443, HTTPS)
)]
#[case::user_long("HTTPS_PROXY", "https", "https://{P}@proxy.example", Outcome::Reject)]
#[case::authority_limit(
    "HTTPS_PROXY",
    "https",
    "https://{L}ab@proxy.example",
    Use("proxy.example", 443, HTTPS)
)]
#[case::authority_long(
    "HTTPS_PROXY",
    "https",
    "https://{L}abc@proxy.example",
    Outcome::Reject
)]
#[case::default_port(
    "HTTPS_PROXY",
    "https",
    "https://{L}ab@proxy.example:443",
    Use("proxy.example", 443, HTTPS)
)]
#[case::uppercase_port(
    "HTTPS_PROXY",
    "https",
    "HTTPS://{L}ab@proxy.example:443",
    Outcome::Reject
)]
#[case::uppercase_scheme(
    "HTTPS_PROXY",
    "https",
    "HTTPS://{L}ab@proxy.example",
    Use("proxy.example", 443, HTTPS)
)]
#[case::ipv6_spelling(
    "HTTP_PROXY",
    "http",
    "http://[0:0:0:0:0:0:0:1]:3128",
    Use("[0:0:0:0:0:0:0:1]", 3128, HTTP)
)]
#[case::scope(
    "HTTPS_PROXY",
    "https",
    "http://[fe80::1%eth0]:3128",
    Use("[fe80::1%eth0]", 3128, HTTP)
)]
#[case::tls_scope(
    "HTTPS_PROXY",
    "https",
    "https://[fe80::1%eth0]:3128",
    Use("[fe80::1%eth0]", 3128, HTTPS)
)]
#[case::unicode_scope(
    "HTTP_PROXY",
    "https",
    "http://[fe80::1%\u{3bb}]:3128",
    Outcome::Reject
)]
#[case::empty_scope("HTTP_PROXY", "https", "http://[fe80::1%]:3128", Outcome::Reject)]
#[case::double_scope(
    "HTTP_PROXY",
    "https",
    "http://[fe80::1%eth0%zone]:3128",
    Outcome::Reject
)]
#[case::scope_limit(
    "HTTP_PROXY",
    "http",
    "http://{L}abcdefg@[::1%a^]",
    Use("[::1%a^]", 80, HTTP)
)]
#[case::scope_long("HTTP_PROXY", "http", "http://{L}abcdefgh@[::1%a^]", Outcome::Reject)]
#[case::port_max("HTTP_PROXY", "http", "proxy:65535", Use("proxy", u16::MAX, HTTP))]
#[case::port_zero("HTTP_PROXY", "http", "proxy:0", Use("proxy", 0, HTTP))]
#[case::empty_port("ALL_PROXY", "http", "https://proxy:", Use("proxy", 443, HTTPS))]
#[case::negative("HTTP_PROXY", "https", "http://proxy:-1", Outcome::Deferred)]
#[case::unicode_port("ALL_PROXY", "http", "proxy: +\u{668}_0 ", Use("proxy", 80, HTTP))]
#[case::control_tail("ALL_PROXY", "http", "proxy/p#\u{7f}", Outcome::Reject)]
#[case::raw_ascii("ALL_PROXY", "http", "XN--BAD.%61", Use("xn--bad.%61", 80, HTTP))]
#[case::no_credentials("ALL_PROXY", "http", "http://:@proxy/{P}", Use("proxy", 80, HTTP))]
#[case::empty_user("ALL_PROXY", "http", "http://:pw@proxy/{P}", Outcome::Reject)]
#[case::query_limit(
    "HTTP_PROXY",
    "http",
    "u@proxy?{L}abcdefghijklmnop",
    Use("proxy", 80, HTTP)
)]
#[case::query_long("HTTP_PROXY", "http", "u@proxy?{L}abcdefghijklmno<", Outcome::Reject)]
#[case::fragment_limit(
    "HTTP_PROXY",
    "http",
    "u@proxy#{L}abcdefghijklmnop",
    Use("proxy", 80, HTTP)
)]
#[case::fragment_long("HTTP_PROXY", "http", "u@proxy#{L}abcdefghijklmno`", Outcome::Reject)]
#[case::path_limit(
    "HTTP_PROXY",
    "http",
    "u@proxy/{L}abcdefghijklmno",
    Use("proxy", 80, HTTP)
)]
#[case::path_long_one("HTTP_PROXY", "http", "u@proxy/{L}abcdefghijklmnop", Outcome::Reject)]
#[case::empty_root("HTTP_PROXY", "http", "u@proxy/../../{P}/./..", Use("proxy", 80, HTTP))]
#[case::http_default(
    "HTTP_PROXY",
    "http",
    "http://{L}ab@proxy.example:80",
    Use("proxy.example", 80, HTTP)
)]
#[case::port_counts("HTTP_PROXY", "http", "http://{L}ab@proxy.example:81", Outcome::Reject)]
#[case::port_digits("HTTP_PROXY", "http", "http://{L}@proxy.example:81", Outcome::Reject)]
#[case::root_preserved(
    "HTTP_PROXY",
    "http",
    "u@proxy/../../{L}abcdefghijklmnop",
    Outcome::Reject
)]
#[case::trim_port(
    "HTTP_PROXY",
    "http",
    "{L}@proxy.example:+0_1",
    Use("proxy.example", 1, HTTP)
)]
#[case::negative_sign("HTTP_PROXY", "http", "{L}@proxy.example:-1", Outcome::Reject)]
#[case::empty_user_password("HTTP_PROXY", "http", "http://:@proxy", Use("proxy", 80, HTTP))]
#[case::raw_escapes("HTTP_PROXY", "http", "http://x<^>y", Use("x%3C%5E%3Ey", 80, HTTP))]
#[case::copy_escapes("HTTP_PROXY", "http", "http://u@x<^>y", Use("x%3c%5e%3ey", 80, HTTP))]
#[case::encoded_user("HTTP_PROXY", "http", "http://{L}@ab@proxy.example", Outcome::Reject)]
#[case::large_port(
    "HTTP_PROXY",
    "http",
    "http://{L}@p:100000000000000000000000",
    Outcome::Reject
)]
#[case::encoded_host("HTTP_PROXY", "http", "http://{L}ab@prox .example", Outcome::Reject)]
#[case::query_at("ALL_PROXY", "http", "u@HOST?url=@other:bad", Use("host", 80, HTTP))]
#[case::fragment_at("ALL_PROXY", "http", "host#@other:bad", Use("host", 80, HTTP))]
#[case::unknown_scheme("HTTP_PROXY", "https", "ftp://proxy", Outcome::Unsupported)]
#[case::bidi_mark(
    "HTTP_PROXY",
    "http",
    "http://\u{05d0}\u{1b3a}.example:8080",
    Use("xn--4db870i.example", 8080, HTTP)
)]
#[case::bidi_unused(
    "HTTP_PROXY",
    "https",
    "http://\u{05d0}\u{1b3a}.example:8080",
    Outcome::Ignore
)]
#[case::bidi_marks(
    "ALL_PROXY",
    "http",
    "\u{5d0}\u{1b3a}\u{1b3c}\u{1b42}\u{1171e}",
    Use("xn--4db870igay49433a", 80, HTTP)
)]
#[case::bidi_repeat(
    "ALL_PROXY",
    "https",
    "\u{5d0}\u{1b3a}-0\u{1b3a}",
    Use("xn---0-uld240tca", 80, HTTP)
)]
#[case::bidi_non_nfc("HTTP_PROXY", "http", "\u{5d0}\u{1b3a}\u{1b35}", Outcome::Reject)]
#[case::bidi_latin("HTTP_PROXY", "http", "\u{5d0}\u{1b3a}a", Outcome::Reject)]
#[case::bidi_bias_limit(
    "HTTP_PROXY",
    "http",
    "\u{5d0}\u{5d1}\u{687}\u{1b3a}",
    Use("xn--4dbc06cm67d", 80, HTTP)
)]
#[case::encoded_bidi(
    "HTTP_PROXY",
    "http",
    "http://xn--4db870i\u{3002}example:8080",
    Use("xn--4db870i.example", 8080, HTTP)
)]
#[case::encoded_unused(
    "HTTP_PROXY",
    "https",
    "http://xn--4db870i\u{3002}example:8080",
    Outcome::Ignore
)]
#[case::encoded_repeated(
    "HTTP_PROXY",
    "http",
    "xn---0-uld240tca\u{3002}example",
    Use("xn---0-uld240tca.example", 80, HTTP)
)]
#[case::encoded_multiple(
    "HTTP_PROXY",
    "http",
    "xn--4db870igay49433a\u{3002}example",
    Use("xn--4db870igay49433a.example", 80, HTTP)
)]
#[case::noncanonical("HTTP_PROXY", "https", "xn---4db870i\u{3002}example", Outcome::Reject)]
#[case::encoded_latin("HTTP_PROXY", "https", "xn--a-zhc065n\u{3002}example", Outcome::Reject)]
#[case::unsupported_port("HTTP_PROXY", "https", "ftp://proxy:bad", Outcome::Reject)]
#[case::unsupported_host("HTTP_PROXY", "https", "ftp://256.0.0.1", Outcome::Reject)]
#[case::unsupported_wide("HTTP_PROXY", "https", "ftp://proxy:99999", Outcome::Unsupported)]
#[case::unsupported_no_copy(
    "HTTP_PROXY",
    "https",
    "ftp://u@127\u{3002}0\u{3002}0\u{3002}01",
    Outcome::Unsupported
)]
#[case::numeric_dot("HTTP_PROXY", "http", "http://127.1.:8080", Use("127.1.", 8080, HTTP))]
fn httpx_proxy_url(
    #[case] variable: &str,
    #[case] target: &str,
    #[case] value: &str,
    #[case] expected: Outcome,
) {
    let proxy = value
        .replace("{L}", &"\u{3bb}".repeat(10_920))
        .replace("{P}", &"\u{3bb}".repeat(12_000))
        .replace("{N}", &"\u{3bb}".repeat(65_514));
    let name = variable.trim_end_matches("_PROXY").to_ascii_lowercase();
    let setup = httpx_settings(&name, &proxy);
    let policy = resolve_httpx(&BTreeMap::from([(variable.to_owned(), proxy)]));
    let route = policy.route(&Url::parse(&format!("{target}://{AUTH}")).unwrap());
    match expected {
        Use(host, port, scheme) => {
            let Some(ProxyRoute::Forward(server)) = route else {
                panic!("expected a forward route");
            };
            assert_eq!((server.host.as_str(), server.port), (host, port));
            let (mount, _) = policy.primary.get_key_value(name.as_str()).unwrap();
            assert_eq!(mount.scheme, scheme);
        }
        Outcome::Reject => {
            assert!(matches!(route, Some(ProxyRoute::Invalid { name: bad }) if *bad == name));
            assert!(setup.is_none());
        }
        Outcome::Unsupported => {
            assert!(matches!(route, Some(ProxyRoute::Unsupported { scheme }) if scheme == "ftp"));
        }
        Outcome::Ignore | Outcome::Deferred => {
            assert!(route.is_none());
            let (_, parsed) = setup.unwrap();
            assert_eq!(
                matches!(parsed, ProxyRoute::Invalid { .. }),
                matches!(expected, Outcome::Deferred)
            );
        }
    }
}

#[rstest]
#[case::domain("DOMAIN\\alice:pw", "DOMAIN\\alice", "pw")]
#[case::split("us@er:pw:1", "us@er", "pw:1")]
#[case::invalid_utf8("user:%FF", "user", "\u{fffd}")]
#[case::decode_once("%3A%40%25:p%252Fss", ":@%", "p%2Fss")]
#[case::password_only(":pw", "", "pw")]
#[case::user_only("user", "user", "")]
#[case::empty(":", "", "")]
fn httpx_credentials(#[case] raw: &str, #[case] user: &str, #[case] password: &str) {
    let value = format!("https://{raw}@proxy.example/a@host:bad");
    let policy = resolve_httpx(&BTreeMap::from([("ALL_PROXY".to_owned(), value)]));
    let Some(ProxyRoute::Forward(server)) = policy.primary.get("all") else {
        panic!("missing proxy");
    };
    if user.is_empty() && password.is_empty() {
        assert!(server.credentials.is_none());
    } else {
        let credentials = server.credentials.as_ref().unwrap();
        assert_eq!(credentials.username, user);
        assert_eq!(credentials.password.expose_secret(), password);
    }
}

#[rstest]
#[case::http("HTTP_PROXY", "http", "proxy:80")]
#[case::https("HTTPS_PROXY", "https", "proxy:80")]
#[case::all_http("ALL_PROXY", "http", "proxy:80")]
#[case::all_https("ALL_PROXY", "https", "proxy:80")]
#[case::unused("HTTPS_PROXY", "http", "direct")]
fn httpx_all_proxy(#[case] variable: &str, #[case] target: &str, #[case] expected: &str) {
    let environment = |value: &str| BTreeMap::from([(variable.to_owned(), value.to_owned())]);
    let url = format!("{target}://{AUTH}");
    assert_eq!(
        render(&resolve_httpx(&environment("proxy")), &url),
        expected
    );
    assert_eq!(render(&resolve_httpx(&environment("")), &url), "direct");
}

#[rstest]
#[case::all_invalid("ALL_PROXY", "https://auth.openai.com", "invalid all")]
#[case::http_invalid("HTTP_PROXY", "https://auth.openai.com", "invalid http")]
#[case::https_invalid("HTTPS_PROXY", "http://auth.openai.com", "invalid https")]
#[case::replaced("HTTP_PROXY", "http://", "other:80")]
fn httpx_mount_construction(#[case] name: &str, #[case] exclude: &str, #[case] expected: &str) {
    let mut env = BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), "other".to_owned()),
        ("NO_PROXY".to_owned(), exclude.to_owned()),
    ]);
    env.insert(name.to_owned(), "proxy:bad".to_owned());
    assert_eq!(
        render(&resolve_httpx(&env), "https://auth.openai.com"),
        expected
    );
}

#[rstest]
#[case::socks5("socks5")]
#[case::socks5h("socks5h")]
fn httpx_socks_unsupported(#[case] scheme: &str) {
    let proxy = format!("{scheme}://proxy:1080");
    let policy = resolve_httpx(&BTreeMap::from([("ALL_PROXY".to_owned(), proxy)]));
    assert_eq!(
        render(&policy, "https://auth.openai.com"),
        format!("unsupported {scheme}")
    );
}

#[rstest]
#[case::encoded_left("xn--ngba799qt29t", "invalid http")]
#[case::encoded_right("xn--ngba799qu29t", "invalid http")]
#[case::literal_left("\u{628}\u{1171e}\u{64e}\u{200c}\u{628}", "invalid http")]
#[case::literal_right("\u{628}\u{200c}\u{64e}\u{1171e}\u{628}", "invalid http")]
#[case::transparent_left("xn--ngba592nbne", "xn--ngba592nbne.example:8080")]
#[case::transparent_right("xn--ngba913ndme", "xn--ngba913ndme.example:8080")]
#[case::trailing_mark("xn--ngba799qv29t", "xn--ngba799qv29t.example:8080")]
#[case::unrelated_mark("xn--ngba103n2me0947a", "xn--ngba103n2me0947a.example:8080")]
#[case::virama("xn--11b6iv14eu29t", "xn--11b6iv14eu29t.example:8080")]
#[case::bidi_end("\u{628}\u{200c}\u{628}-\u{1171e}", "invalid http")]
fn httpx_proxy_joiners(#[case] label: &str, #[case] expected: &str) {
    let proxy = format!("http://{label}\u{3002}example:8080");
    let policy = resolve_httpx(&BTreeMap::from([("HTTP_PROXY".to_owned(), proxy)]));
    assert_eq!(render(&policy, "http://auth.openai.com"), expected);
}
