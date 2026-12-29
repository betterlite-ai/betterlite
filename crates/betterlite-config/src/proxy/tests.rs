#![cfg(test)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::process;
use std::thread;

use rstest::rstest;
use secrecy::ExposeSecret as _;
use url::Url;

use crate::loader::ConfigLoader;
use crate::proxy::bypass::{httpx_settings, resolve_httpx, uses_tls};
use crate::proxy::{ProxyPolicy, ProxyRoute, ProxyWarning};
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
#[case::wss_secure_proxy("", &[("HTTPS_PROXY", "https://proxy.local:8443")], "wss://api.example.com", "unsupported https")]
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

#[rstest]
#[case::tls("https://proxy.example:8443", true, 8443)]
#[case::default_tls("HTTPS://proxy.example", true, 443)]
#[case::cleartext("http://proxy.example:443", false, 443)]
#[case::implicit("proxy.example", false, 80)]
fn httpx_exchange_route(#[case] value: &str, #[case] secure: bool, #[case] port: u16) {
    let env = BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), value.to_owned()),
        ("NO_PROXY".to_owned(), "api.openai.com".to_owned()),
        ("ALL_PROXY".to_owned(), "http://fallback:81".to_owned()),
    ]);
    let policy = resolve_httpx(&env);
    let provider = Url::parse("https://api.openai.com/v1/moderations").unwrap();
    assert!(policy.route(&provider).is_none());
    let exchange = Url::parse("https://auth.openai.com/oauth/token").unwrap();
    let Some(ProxyRoute::Forward(server)) = policy.route(&exchange) else {
        panic!("expected an exchange proxy");
    };
    assert_eq!(server.host, "proxy.example");
    assert_eq!(server.port, port);
    assert_eq!(uses_tls(&policy, "https"), secure);
    assert_eq!(render(&policy, "http://example.org"), "fallback:81");
    assert!(policy.fallback.is_empty());
}

#[rstest]
#[case::socks("socks5://proxy.example", "unsupported socks5")]
#[case::bad_port("https://proxy.example:99999", "invalid all")]
#[case::bad_escape("https://user:%FF@proxy.example", "user:\u{fffd}@proxy.example:443")]
#[case::bad_user("http://%FF:pass@proxy.example", "\u{fffd}:pass@proxy.example:80")]
#[case::credentials("https://user:p%40ss@proxy.example", "user:p@ss@proxy.example:443")]
#[case::tab("https://127.0.\t0.1", "invalid all")]
#[case::newline("http://proxy.\nexample", "invalid all")]
#[case::username("https://user@proxy.example", "user:@proxy.example:443")]
#[case::password("https://:secret@proxy.example", ":secret@proxy.example:443")]
fn httpx_all_proxy(#[case] value: &str, #[case] expected: &str) {
    let env = BTreeMap::from([("ALL_PROXY".to_owned(), value.to_owned())]);
    let policy = resolve_httpx(&env);
    assert_eq!(render(&policy, "https://auth.openai.com"), expected);
}

#[rstest]
#[case::absent(None, None)]
#[case::empty(Some(""), None)]
#[case::custom(Some("/test/bundle.pem"), Some("/test/bundle.pem"))]
fn exchange_trust_bundle(#[case] path: Option<&str>, #[case] expected: Option<&str>) {
    let mut env = BTreeMap::from([("HTTPS_PROXY".to_owned(), "https://proxy.example".to_owned())]);
    if let Some(value) = path {
        env.insert("SSL_CERT_FILE".to_owned(), value.to_owned());
    }
    let policy = resolve_httpx(&env);
    let (ca_file, _) = httpx_settings(&policy).unwrap();
    assert_eq!(ca_file, expected);
}

#[rstest]
#[case::wildcard("api.openai.com, *")]
#[case::mount("https://")]
#[case::discarded("invalid:bad, *")]
#[case::discarded_ipv6_cidr("fd00::/8, *")]
fn httpx_removed_proxy(#[case] no_proxy: &str) {
    let policy = resolve_httpx(&BTreeMap::from([
        (
            "HTTPS_PROXY".to_owned(),
            "https://proxy.example:bad".to_owned(),
        ),
        ("NO_PROXY".to_owned(), no_proxy.to_owned()),
    ]));
    assert!(policy.primary.is_empty());
}

#[rstest]
#[case::ipv6_signed_tail("::1:+443", "https://[::1:443]", "invalid no")]
#[case::invalid_among_hosts("example.org, ::1:+443", "https://example.org", "invalid no")]
#[case::wildcard_discards("::1:+443, *", "https://example.org", "direct")]
#[case::ipv6_url_no_brackets("https://::1:443", "https://[::1]", "invalid no")]
#[case::brackets_no_scheme("[::1]:443", "https://[::1]", "invalid no")]
#[case::ipv6_cidr("fd00::/8", "https://[fd00::]", "invalid no")]
#[case::ipv6_single_host("2001:db8::1/128", "https://[2001:db8::1]", "invalid no")]
#[case::bad_port("example.org:bad", "https://example.org", "invalid no")]
#[case::mixed_port("example.org:99999bad", "https://example.org", "invalid no")]
#[case::bad_host("https://[bad]:99999", "https://example.org", "invalid no")]
#[case::missing_digits("example.org:-", "https://example.org", "invalid no")]
#[case::duplicate_port("example.org:1:99999", "https://example.org", "invalid no")]
#[case::extra_colon("example.org::99999", "https://example.org", "invalid no")]
#[case::invalid_before_path(
    "https://example.org:bad/path:99999",
    "https://example.org",
    "invalid no"
)]
#[case::double_sign("https://example.org:++443", "https://example.org", "invalid no")]
#[case::signed_without_number(
    "https://example.org:+/path:443",
    "https://example.org",
    "invalid no"
)]
#[case::invalid_separator("example.org:8__443", "https://example.org", "invalid no")]
#[case::leading_separator("example.org:+_443", "https://example.org", "invalid no")]
#[case::trailing_separator("example.org:443_", "https://example.org", "invalid no")]
#[case::control("example.org:8\t443", "https://example.org", "invalid no")]
#[case::invalid_ipv4("https://999.0.0.1", "https://example.org", "invalid no")]
#[case::ipv6_loopback("::1", "https://[::1]", "direct")]
#[case::ipv6_numeric_tail("::1:443", "https://[::1:443]", "direct")]
#[case::ipv6_is_not_a_port("::1:443", "https://[::1]", "proxy.local:3128")]
#[case::ipv6_scope("fe80::1%eth0", "https://[fe80::1]", "proxy.local:3128")]
#[case::ipv6_default("https://[::1]:443", "https://[::1]:8443", "direct")]
#[case::ipv6_followed_by_digits("https://[::1]8443", "https://[::1]:8443", "direct")]
#[case::ipv6_wrong_port("https://[::1]:8443", "https://[::1]", "proxy.local:3128")]
#[case::ipv6_userinfo("https://u:p@[::1]:+8443", "https://[::1]:8443", "direct")]
#[case::domain("example.org", "https://sub.example.org", "direct")]
#[case::domain_boundary("example.org", "https://notexample.org", "proxy.local:3128")]
#[case::subdomain(".example.org", "https://example.org", "proxy.local:3128")]
#[case::subdomain_match(".example.org", "https://sub.example.org", "direct")]
#[case::localhost("LOCALHOST", "https://x.localhost", "proxy.local:3128")]
#[case::localhost_exact("LOCALHOST", "https://localhost", "direct")]
#[case::idna_url(
    "https://b\u{fc}cher.example",
    "https://xn--bcher-kva.example",
    "direct"
)]
#[case::idna_wildcard("b\u{fc}cher.example", "https://xn--bcher-kva.example", "invalid no")]
#[case::exact_url("https://example.org", "https://sub.example.org", "proxy.local:3128")]
#[case::explicit_wildcard("https://*.example.org", "https://sub.example.org", "direct")]
#[case::wildcard_tie("https://*", "https://example.org", "proxy.local:3128")]
#[case::wildcard_with_port("https://:8443", "https://example.org:8443", "direct")]
#[case::uppercase_scheme("HTTPS://example.org:443", "https://example.org", "proxy.local:3128")]
#[case::other_scheme("http://example.org", "https://example.org", "proxy.local:3128")]
#[case::all_default("example.org:443", "https://example.org", "proxy.local:3128")]
#[case::empty_port("example.org:", "https://example.org:8443", "direct")]
#[case::separated_port("example.org:8_443", "https://example.org:8443", "direct")]
#[case::unicode_port("example.org:\u{ff18}443", "https://example.org:8443", "direct")]
#[case::whitespace_port("example.org: +8443 /path", "https://example.org:8443", "direct")]
#[case::any_host_port(":8443", "https://example.org:8443", "direct")]
#[case::ipv6("fd00::1", "https://[fd00::1]", "direct")]
#[case::ipv4_cidr("127.0.0.1/8", "https://127.0.0.1", "direct")]
#[case::maximum("example.org:65535", "https://example.org:65535", "direct")]
#[case::above_maximum("example.org:65536", "https://example.org:65535", "proxy.local:3128")]
#[case::wide("example.org:99999", "https://example.org", "proxy.local:3128")]
#[case::negative("example.org:-1", "https://example.org", "proxy.local:3128")]
#[case::any_host(":99999", "https://example.org", "proxy.local:3128")]
#[case::long_integer(
    "example.org:1234567890123456789012345678901234567890",
    "https://example.org",
    "proxy.local:3128"
)]
#[case::url(
    "https://example.org:99999/path",
    "https://example.org",
    "proxy.local:3128"
)]
#[case::signed_default(
    "https://auth.openai.com:+443",
    "https://auth.openai.com/oauth/token",
    "direct"
)]
#[case::colon_in_path(
    "https://example.org:99999/path:abc",
    "https://auth.openai.com/oauth/token",
    "proxy.local:3128"
)]
#[case::wide_same_host(
    "https://example.org:99999/path:abc",
    "https://example.org:65535",
    "proxy.local:3128"
)]
#[case::signed_nondefault("example.org:+08443", "https://example.org:8443", "direct")]
#[case::signed_wrong_port("example.org:+8443", "https://example.org:8444", "proxy.local:3128")]
#[case::negative_zero("https://example.org:-0", "https://example.org:0", "direct")]
#[case::signed_ipv6("https://[::1]:+8443/path:443", "https://[::1]:8443", "direct")]
#[case::query(
    "https://example.org:+8443?q=host:99999",
    "https://example.org:8443",
    "direct"
)]
#[case::fragment(
    "https://example.org:+65536#port:443",
    "https://example.org",
    "proxy.local:3128"
)]
#[case::wide_not_zero("example.org:65536", "https://example.org:0", "proxy.local:3128")]
#[case::negative_not_zero("example.org:-1", "https://example.org:0", "proxy.local:3128")]
#[case::unbracketed_ipv6("https://::1:+443", "https://[::1]", "invalid no")]
#[case::bracketed_signed("https://[::1]:+443", "https://[::1]", "direct")]
#[case::bad_literal("https://[::1:+443]", "https://[::1:443]", "invalid no")]
#[case::path_on_ipv6("::1:+443/path", "https://[::1:443]", "invalid no")]
#[case::signed_tail("2001:db8::1:-0", "https://[2001:db8::1]", "invalid no")]
#[case::bad_scope("::1%", "https://[::1]", "invalid no")]
#[case::repeated_scope("::1%lo%lo", "https://[::1]", "invalid no")]
#[case::unexpanded("0:0:0:0:0:0:0:1", "https://[::1]", "proxy.local:3128")]
#[case::upper_ipv6("FD00::1", "https://[fd00::1]", "proxy.local:3128")]
#[case::domain_userinfo("https://u:p@example.org:+443", "https://example.org", "direct")]
#[case::dot_ipv4("https://012.0.0.1", "https://10.0.0.1", "invalid no")]
#[case::numeric_host("https://127.1", "https://127.0.0.1", "proxy.local:3128")]
#[case::empty_entries(" , , ", "https://example.org", "proxy.local:3128")]
#[case::url_limit(&format!("https://example.org/{}", "a".repeat(65_516)), "https://example.org", "direct")]
#[case::url_too_long(&format!("https://example.org/{}", "a".repeat(65_517)), "https://example.org", "invalid no")]
#[case::wildcard_limit(&format!("example.org/{}", "a".repeat(65_517)), "https://example.org", "direct")]
#[case::wildcard_too_long(&format!("example.org/{}", "a".repeat(65_518)), "https://example.org", "invalid no")]
#[case::digit_limit(&format!("example.org:{}", "9".repeat(4300)), "https://example.org", "proxy.local:3128")]
#[case::too_many_digits(&format!("example.org:{}", "9".repeat(4301)), "https://example.org", "invalid no")]
#[case::uppercase_no_port("HTTPS://example.org", "https://example.org", "direct")]
#[case::uppercase_other_port("HTTPS://example.org:8443", "https://example.org:8443", "direct")]
#[case::negative_not_absolute("example.org:-1", "https://example.org:1", "proxy.local:3128")]
#[case::triple_dot("https://1...1", "https://example.org", "proxy.local:3128")]
#[case::mapped_ipv6("::ffff:c000:201", "https://[::ffff:c000:201]", "direct")]
#[case::bracket_in_name("https://[bad", "https://example.org", "proxy.local:3128")]
fn httpx_exclusion_route(#[case] exclusion: &str, #[case] target: &str, #[case] expected: &str) {
    let policy = resolve_httpx(&BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), PROXY.to_owned()),
        ("NO_PROXY".to_owned(), exclusion.to_owned()),
    ]));
    match policy.primary.get("no") {
        Some(ProxyRoute::Invalid { name }) => assert_eq!(format!("invalid {name}"), expected),
        None => assert_eq!(render(&policy, target), expected),
        Some(ProxyRoute::Forward(_) | ProxyRoute::Unsupported { .. }) => panic!("unexpected mount"),
    }
}

#[test]
fn mount_order_uses_destination() {
    let policy = resolve_httpx(&BTreeMap::from([
        ("HTTPS_PROXY".to_owned(), "https://proxy.example".to_owned()),
        ("HTTP_PROXY".to_owned(), "http://plain.example".to_owned()),
        (
            "ALL_PROXY".to_owned(),
            "https://fallback.example".to_owned(),
        ),
    ]));
    assert!(uses_tls(&policy, "https"));
    assert!(!uses_tls(&policy, "http"));
    assert!(uses_tls(&policy, "all"));
    assert_eq!(render(&policy, "https://example.org"), "proxy.example:443");
    assert_eq!(render(&policy, "http://example.org"), "plain.example:80");
    let plain = policy_from("", &[("HTTPS_PROXY", PROXY)]);
    assert!(!uses_tls(&plain, "https"));
}
