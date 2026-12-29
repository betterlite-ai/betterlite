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
#[case::invalid_scheme("user:pw@proxy.example/path://bad", "invalid all")]
#[case::bad_port("https://proxy.example:99999", "invalid all")]
#[case::bad_escape("https://user:%FF@proxy.example", "user:\u{fffd}@proxy.example:443")]
#[case::bad_user("http://%FF:pass@proxy.example", "\u{fffd}:pass@proxy.example:80")]
#[case::credentials("https://user:p%40ss@proxy.example", "user:p@ss@proxy.example:443")]
#[case::tab("https://127.0.\t0.1", "invalid all")]
#[case::newline("http://proxy.\nexample", "invalid all")]
#[case::username("https://user@proxy.example", "user:@proxy.example:443")]
#[case::password("https://:secret@proxy.example", ":secret@proxy.example:443")]
#[case::domain_user(
    r"https://DOMAIN\alice:pw@proxy.example:8443",
    r"DOMAIN\alice:pw@proxy.example:8443"
)]
#[case::authority(
    "https://us@er:pw:1@proxy.example/path@host:bad",
    "us@er:pw:1@proxy.example:443"
)]
#[case::empty_user("https://:@proxy.example", "proxy.example:443")]
#[case::ipv4_leading_zero("https://127.0.0.01", "invalid all")]
#[case::ipv4_overflow("https://256.0.0.1", "invalid all")]
#[case::ipv4("https://127.0.0.1", "127.0.0.1:443")]
#[case::ipv6("https://[::1]:+8443", "[::1]:8443")]
#[case::bad_ipv6("https://[bad]:8443", "invalid all")]
#[case::empty_host("https:///path", "invalid all")]
#[case::fullwidth("https://\u{ff50}roxy.example", "invalid all")]
#[case::symbol("https://\u{2603}.example", "invalid all")]
#[case::unnormalized("https://e\u{301}.example", "invalid all")]
#[case::idna("https://B\u{dc}CHER.example", "xn--bcher-kva.example:443")]
#[case::signed("https://proxy.example:+8443", "proxy.example:8443")]
#[case::separated("https://proxy.example: 8_443 ", "proxy.example:8443")]
#[case::maximum("https://proxy.example:65535", "proxy.example:65535")]
#[case::empty_port("https://proxy.example:", "proxy.example:443")]
#[case::zero("http://proxy.example:0", "proxy.example:0")]
#[case::bad_separator("https://proxy.example:1__2", "invalid all")]
#[case::malformed("https://proxy.example:bad", "invalid all")]
#[case::mixed_digits("https://proxy.example:+\u{ff18}_4\u{664}3", "proxy.example:8443")]
#[case::new_digits("https://proxy.example:\u{10d44}\u{10d44}\u{10d43}", "invalid all")]
#[case::negative("https://proxy.example:-1", "invalid all")]
#[case::negative_zero("https://proxy.example:-0", "proxy.example:0")]
#[case::empty_octet("https://1.2..3", "1.2..3:443")]
#[case::four_labels("https://one.two.three.example", "one.two.three.example:443")]
#[case::short_host("https://127.1", "127.1:443")]
#[case::ipv6_without_port("https://[::1]", "[::1]:443")]
#[case::extra_port("https://example.org:1:443", "invalid all")]
#[case::misplaced_bracket("https://proxy.example]", "invalid all")]
#[case::sign_only("https://proxy.example:+", "invalid all")]
#[case::root_dot("https://b\u{fc}cher.example.", "xn--bcher-kva.example.:443")]
#[case::mixed_labels(
    "https://xn--bcher-kva.\u{4f8b}\u{5b50}",
    "xn--bcher-kva.xn--fsqu00a:443"
)]
#[case::middle_dot("https://l\u{b7}l.example", "xn--ll-0ea.example:443")]
#[case::misplaced_dot("https://a\u{b7}b.example", "invalid all")]
#[case::scope("http://[fe80::1%eth0]:3128", "[fe80::1%eth0]:3128")]
#[case::empty_scope("http://[fe80::1%]", "invalid all")]
#[case::extra_scope("http://[fe80::1%eth0%zone]", "invalid all")]
#[case::greek("\u{375}\u{3b1}.example", "xn--wva4j.example:80")]
#[case::bad_greek("\u{375}a.example", "invalid all")]
#[case::hebrew("\u{5d0}\u{5f3}.example", "xn--4db4e.example:80")]
#[case::bad_hebrew("a\u{5f3}.example", "invalid all")]
#[case::japanese("\u{30fb}\u{65e5}.example", "xn--vek260n.example:80")]
#[case::bad_japanese("a\u{30fb}b.example", "invalid all")]
#[case::mixed_direction(
    "https://3proxy.\u{645}\u{62b}\u{627}\u{644}",
    "3proxy.xn--mgbh0fb:443"
)]
#[case::ideographic_zero("https://\u{3007}.example", "xn--w6j.example:443")]
#[case::tatweel("https://\u{645}\u{62b}\u{640}\u{627}\u{644}.example", "invalid all")]
#[case::unicode_scope("http://[fe80::1%\u{3bb}]:3128", "invalid all")]
fn httpx_all_proxy(#[case] value: &str, #[case] expected: &str) {
    let env = BTreeMap::from([("ALL_PROXY".to_owned(), value.to_owned())]);
    let policy = resolve_httpx(&env);
    assert_eq!(render(&policy, "https://auth.openai.com"), expected);
}

fn forwards_https(value: String) -> bool {
    let env = BTreeMap::from([("HTTPS_PROXY".to_owned(), value)]);
    let policy = resolve_httpx(&env);
    matches!(policy.primary.get("https"), Some(ProxyRoute::Forward(_)))
}

#[rstest]
#[case::exact(53, true)]
#[case::over(54, false)]
fn encoded_proxy_domain(#[case] count: usize, #[case] valid: bool) {
    let label = "a".repeat(63);
    let tail = "b".repeat(count);
    let value = format!("https://{label}.{label}.{label}.{tail}.\u{3007}.");
    assert_eq!(forwards_https(value), valid);
}

#[rstest]
#[case::long_user(12_000, "", "", false)]
#[case::exact(10_920, "ab", ":+00443", true)]
#[case::over(10_920, "abc", "", false)]
#[case::port_exact(10_920, "", ":+001", true)]
#[case::port_over(10_920, "", ":10", false)]
#[case::escaped(10_920, ";", "", false)]
fn encoded_proxy_authority(
    #[case] count: usize,
    #[case] suffix: &str,
    #[case] port: &str,
    #[case] valid: bool,
) {
    let username = "\u{3bb}".repeat(count);
    let value = format!("https://{username}{suffix}@proxy.example{port}");
    assert_eq!(forwards_https(value), valid);
}

#[rstest]
#[case::escaped_parent("/%2e%2e", "invalid https")]
#[case::mixed_parent("/.%2E", "invalid https")]
#[case::literal_parent("/..", "u:p@proxy.example:443")]
#[case::literal_dot("/.", "invalid https")]
fn proxy_path_segments(#[case] tail: &str, #[case] expected: &str) {
    let text = "\u{3bb}".repeat(12_000);
    let value = format!("https://u:p@proxy.example/{text}{tail}");
    let env = BTreeMap::from([("HTTPS_PROXY".to_owned(), value)]);
    assert_eq!(
        render(&resolve_httpx(&env), "https://auth.openai.com"),
        expected
    );
}

#[rstest]
#[case::boundary(0x0001_0000, "proxy.example:443")]
#[case::too_long(0x0001_0001, "invalid https")]
fn proxy_url_character_limit(#[case] length: usize, #[case] expected: &str) {
    let prefix = "https://proxy.example/";
    let path = "\u{3bb}".repeat(length.saturating_sub(prefix.len()));
    let value = format!("{prefix}{path}");
    let policy = resolve_httpx(&BTreeMap::from([("HTTPS_PROXY".to_owned(), value)]));
    assert_eq!(render(&policy, "https://auth.openai.com"), expected);
}

#[rstest]
#[case::plain("", "/", 12_000, "proxy.example:443")]
#[case::path("u:p@", "/", 12_000, "invalid https")]
#[case::query("u:p@", "?", 12_000, "invalid https")]
#[case::fragment("u:p@", "#", 12_000, "invalid https")]
#[case::empty_user(":@", "/", 12_000, "proxy.example:443")]
#[case::exact("u:p@", "/abc", 10_922, "u:p@proxy.example:443")]
#[case::over("u:p@", "/abcd", 10_922, "invalid https")]
#[case::dot_normalized("u:p@", "/./abc", 10_922, "u:p@proxy.example:443")]
fn encoded_proxy_component(
    #[case] user: &str,
    #[case] delimiter: &str,
    #[case] count: usize,
    #[case] expected: &str,
) {
    let text = "\u{3bb}".repeat(count);
    let value = format!("https://{user}proxy.example{delimiter}{text}");
    let env = BTreeMap::from([("HTTPS_PROXY".to_owned(), value)]);
    assert_eq!(
        render(&resolve_httpx(&env), "https://auth.openai.com"),
        expected
    );
}

#[rstest]
#[case::boundary(4300, "proxy.example:0")]
#[case::too_long(4301, "invalid https")]
fn proxy_port_digit_limit(#[case] digits: usize, #[case] expected: &str) {
    let port = "0".repeat(digits);
    let value = format!("https://proxy.example:{port}");
    let policy = resolve_httpx(&BTreeMap::from([("HTTPS_PROXY".to_owned(), value)]));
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
    let (ca_file, _, _) = httpx_settings(&policy).unwrap();
    assert_eq!(ca_file, expected);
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
