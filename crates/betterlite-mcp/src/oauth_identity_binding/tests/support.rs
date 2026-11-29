use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Write as _};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::mcp_stored_contracts::JsonValue;
use chrono::{DateTime, Utc};
use secrecy::SecretString;
use tracing::subscriber::{DefaultGuard, set_default};

use crate::oauth_identity_binding::enforce::IdentityBinder;
use crate::oauth_identity_binding::jwks::IssuerJwks;
use crate::oauth_identity_binding::{
    ActiveUserEmail, CredentialReadError, IdentityClock, JsonFields, JsonGet, JsonGetError,
    StoredOAuthCredential, UserCredentialStore,
};
use crate::server_record::binding::{BindingMode, CallerField};
use crate::server_record::{MCPOAuthIdentityBinding, MCPServer};

pub(crate) const RSA_JWK: &str = concat!(
    r#"{"kty":"RSA","kid":"rsa-1","alg":"RS256","use":"sig","n":"x2HII2OVbb-AEXpFif8GM_l_P9alE6kB3rG3eU3vWV8Lg8kkFld7TK3cCpHd4u0Cocf4xnRrWgj18qOO5egnj8cRA6rLI0YeaRC8KZBfSnz0n7lA5k6WPCxhtTi1EDK-V6rSUdEpEwdmua0xDREusfFd13KQPeHJEb9O"#,
    r#"TNaw-gxHl9T9s_LQ_DMuJgkT0bMPNINjmxpWjL__p_X7LCT2QeGiOP5egl5f-4mELAT--7-8DofHI1V5mQOYgJNe9yz-JTH-kiDxSuvpjfaQyRPcKgz6olOurAoykjC5XQG6AwkTlsVfMF1pas0zj5-CDgi6wcJHuesl-9UCWLhmjONKYQ","e":"AQAB"}"#
);
pub(crate) const EC_JWK: &str = r#"{"kty":"EC","kid":"ec-1","crv":"P-256","use":"sig","x":"ClNX6leLxj-TWsDW00uGkWEtBsux48mA337av3SUF2Q","y":"L9kPOWOeJnmgvV7vFVNmhbarOmmpnDIjsed7ELPpH8U"}"#;
pub(crate) const RSA_PS_JWK: &str = concat!(
    r#"{"kty":"RSA","kid":"rsa-ps","alg":"PS256","use":"sig","n":"ztGNPwsOX2qizUExkmSaMBizOXuR3fpUNxMalKO3w7jbz0Q7V7qhwwLxsU6zHYzHJQvCcdA6C_TzGV0sm8SBsDO8kyMJWb8j1MVWGFXnGYNJkhnBJAlhoxKhcNhTyt1hHh5SU25XFnostWGBP1SugEWR6wjY6LFARuUpKrHFR_ad_AyADheH0RdhMLGeTylrWdEYadZKVg-E35bLWO-I"#,
    r#"yGmFY9J1NY_8gmrhoL7MY1YvR9501nTI-2ipTw1bIWRKGkV0FBltmZ4o8b7Rk7PZYnnw1hUpEOcpnZ7cbCXmhUgUbikcbKQC5A8Pm4XADq61Gu-2L_phtiWLfZrlzxO_gw","e":"AQAB"}"#
);
pub(crate) const EC384_JWK: &str = r#"{"kty":"EC","kid":"ec-384","crv":"P-384","use":"sig","x":"4TZUZuTiOErdoVHH7fX65W7ca-dj5FA6ubzCmub2lv2-BOP8JWThY7wzMIdelicS","y":"DjGqAUfdi3tjq-VPYrgrQoKtmFGWr-Kl3CYFqYG2EYUAF2PD6VcHzSYLnNOq6A1p"}"#;

pub(crate) const TOKEN_RSA: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.qxzH8SeJGwTbHs2SaMMIXQVVqM74haVn7PmWnB6qdqvHUkeVYKfVnN54DtDMMBHGhqAToO7Gh2K7tz1rSr82Em86PAoqLkKtqHixZDG5eKkkZMQt9ZE1SKYfyOePTnSuViSxpQqYfFpT6hDUAdlos80aX1tt5T9X9Ywjh_JJLi9-QilTFZJs1vK9VFYXdQHcrdUcZVZJW6_HTZC7i02vH4IoDAo_bAnKqngx_Mphvx5d7iqRh_wPo38T2apio9qft6EimAFp1STnO7XUkW9_ukEnNS-KvSq8cc7vL_mCC3wDayfYkfDC7N7RgShEXbY_WpcJogLdYjnayidjJDpbrg";
pub(crate) const TOKEN_RSA_PLAIN: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlfQ.FI_a3leNgk0gdo69acsjKYwJJEVCMNZhpiy8lxz8awG1-Ob4vuMrmxApjM-bjm_TkNj6h3TPt66dCHzzzgemBoGtvnjPeCQ-tLPAcNPmUCtM84pFIhg4VeINNquIy7K55BLDozzm2LLBWEwpVblQv3jDMOWl4emjGpwqhro_0Ip6QOYWlJ8hsF8xrhjjNWUS7ljCu1bZf76zkVNkghONTtQBmerJJxkwEuhVsCO9Ny7HCpvjsSYQnrIIn0y7G7IBU9kv0eq_TyelKJ_l7TVBqzuF3rD0AK7FoN-vDkKXhP602hBrFfKU0Fjp7K7HzQOot4XvERzYMOssgaRDr2rLYg";
pub(crate) const TOKEN_EC: &str = "eyJhbGciOiJFUzI1NiIsImtpZCI6ImVjLTEiLCJ0eXAiOiJKV1QifQ.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.YGDsN31X__2wZxHQNNMtuED8GJ8LkvPSKTdbPRMJA5QP5FTklcvOc6bg7lk5jLhBIrpNYUKdAzdircGjw_XwIw";
pub(crate) const TOKEN_PS256: &str = "eyJhbGciOiJQUzI1NiIsImtpZCI6InJzYS1wcyIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.sxRLGO9U131sSeiBJ2EAd7uORjnYMf2Qo4vaP1D62WbNPkykM76ahn1Rs7jzNix6vzrM2obeCk2zq0zM4DukPtu1FEoII7KsZdYRpY7NSziSOhHL-3hodWC3BUmSHSh0PwqaTzZbzgk3f47__nHZTjGU5q15eLgRJPIy9uzaGxrpIXylp3ZVVQgaWfmOqvfCG2jqrrDo83JzdcjuuR-4bZUFRCTlfZtuHwP5MPdLEzeKKUnLCQd4KE9bOwoM0yY7OATDtJuuozjkzTVH84VVLrtEByMHScNtDjQ83XPt3nFUXu68hPLtKwGXdkeh8chKllzoazcjRjPQHBuhlUlBsA";
pub(crate) const TOKEN_ES384: &str = "eyJhbGciOiJFUzM4NCIsImtpZCI6ImVjLTM4NCIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.QzZZdKd44t6AEZ4QsEnLGwPS3q7Eoag7NbGz32L5vNZpC-ZP4H_y877gaWfOoC1l1TWsGMX4EAlpHntU0vcv2gTS9auXdyfT75koBRe0PdpQ6eZGPjcxi1tTmkvkGJ4Y";
pub(crate) const TOKEN_RSA_NO_KID: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.crVrK4md2betV_mpluMwuafUyibqii9thzsXSO9WKezkGd2OghgBkqS9L4eYdylZQZuHBLSKWmtPwnhoVQCkT5jsT1VHHMMH6ztOuvMZGqteqST4Wj__ghdE3ThiEWemHevAeqiv5cp1LI_s1VURiB0ASSpeZ4DTf-8GueEhIIijZgNkLDtJqQN4IqBMShuuAmAbqdzR0mr6MprCg3f9hRbchwUwe8TKQYnJpAM-dyQv-2irkMDBnR4m0FxEv6qnIlBbVfH8ZJvMSSsZWG8p6d52h-JMulscabjLb1Y4zoN22_Lib3ilbLenP_NbqQrGKRa3WiQnOxuWftDoUxNYMg";
pub(crate) const TOKEN_RSA_UNKNOWN_KID: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6Im1pc3NpbmciLCJ0eXAiOiJKV1QifQ.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.EJSIcema8w_FPOGRvKf8NMOr6quDFc-cgbuXzGdwwY8nWqUkRpyT1HW1FQOR0Nro03Acm-_hxLhv56p3M6RtjAFG5Sa0-keY4Y39DJPDBmIjR_5YPg9HEsGzQMtUfAJlirXKzenruaLFCHbiL7Ug2klVFKwIReGOosTfbcMzNWJl3sPTsMwel8YYc4G6hsfql_s0avqekBE5tgf_UfT3LEZkTYBe7CcpjKQRtMo0x6LOBsxUgoO72j-FrsC2AO9UNJQJfh5WPPKgN90fAmcxw0iMe3uw4dkA_uGRy7cKIs_Kndjb0HwRA3xELE6_A2kqctYqYqDwl2OIMA2Ff067Rw";
pub(crate) const TOKEN_RSA_EXPIRED: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6MSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.h_cuaU4dc2JAw8ptzW2Jles97M5G0t17LzGA-4o7PGQyjRKjEhdYZ8thV27QAjJ7Orh5llHMzJiLWXY5dhTeNbqFi5BmbeL80Lncx9StkLlk5SjQiwheT22E_m7VBseB6CAM3QosY_06AuKANHVZSHoIUpc6EYuHZetxF3AjtlaCKFmUjVBFjn8kZeu167tw2niXcTr0YbN8KSWxr_Pv30cEnciwQjveCKJXze1mx1Cmjo7VfGvGJu9szhSez_D64yqlqHUD0ObL480ptTTDGsXLbOgj3ufaNKT_bxCl97aKSJ3FagIvsmbAnMHEemJtHNz3-enC_c0NqFn7Y1vvoA";
pub(crate) const TOKEN_RSA_WRONG_ISSUER: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL290aGVyLmV4YW1wbGUiLCJhdWQiOiJjbGllbnQtMSIsInN1YiI6InVzZXItMSIsImlhdCI6MTcwMDAwMDAwMCwiZXhwIjo5OTk5OTk5OTk5LCJlbWFpbCI6ImFAYi5jIiwiZW1haWxfdmVyaWZpZWQiOnRydWUsIm5vbmNlIjoibm9uY2UtMSJ9.sazpgdztrujutr0r3VlX3jj_5uUQkSLUzInR2u9I9kRuDMWhu90B3EQxwd1ZsZ8PDs9-u1yoGjtOa6mTAEUgEj8qYXFNOSzDLJiZMObCo2jFAp1Tk8noE47tqvKDVS_ZO3TzGLPKB9dm7xHUJl61h7fPvT1zA87q16fPVTa8-RQt_56JfpKlIRSXcTsPmGtxEHd7eH5lS5UHBkAScT9hv_teVpJILvWjdsKFGDJwLLh5xdEsRTEsN1Yt0vNnPm-ZtuYp9ZnJ6Qzs5uzuV1oj6kx4lFLEB-Mry5RtGymdnpC6MhTAoIYhNbnx3LJVBIlMGMoOVrodjNOSoWvk0T1S3w";
pub(crate) const TOKEN_RSA_WRONG_AUDIENCE: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoib3RoZXItY2xpZW50Iiwic3ViIjoidXNlci0xIiwiaWF0IjoxNzAwMDAwMDAwLCJleHAiOjk5OTk5OTk5OTksImVtYWlsIjoiYUBiLmMiLCJlbWFpbF92ZXJpZmllZCI6dHJ1ZSwibm9uY2UiOiJub25jZS0xIn0.nlx18BwtHenEUKLP1OQ2ALJCE7QkvaQIHdApWy4jE9Fok1LEBfLBzYu5UNemrqDsf7zsTJcir_OrpNjesOvqTQV9Ml1TwTDaIRQ7WQ9OYIsosyqDGXPZF12IUn0FTAneEsA_wST22AXQhL3IbbfyeTb4L6BzCzinHpjnwxCaJK696oDQSmmNHdz78DlNuEELmT8rhABwJZ5zjiTGoDRvRVwp2xmmNXvihXzyrxetUvEl-TycKRDLYBQWewEAkCT26KNlCC-yyJ9VOpLVnJxmN3FoE4fPqCsZUr0L_UIOZpVXhVyt_NkIrykwRH-bwJdzA91KGejLNHnm3PN2O-UfYQ";
pub(crate) const TOKEN_RSA_AUDIENCE_LIST: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjpbIm90aGVyLWNsaWVudCIsImNsaWVudC0xIl0sInN1YiI6InVzZXItMSIsImlhdCI6MTcwMDAwMDAwMCwiZXhwIjo5OTk5OTk5OTk5LCJlbWFpbCI6ImFAYi5jIiwiZW1haWxfdmVyaWZpZWQiOnRydWUsIm5vbmNlIjoibm9uY2UtMSJ9.fQQXaYYOcObNGjqN0eTRT_xPRFCsdrvvK7RxT6OO2TevvLq2A_0EVtxwKCGWnBXjucyzHRvXRtTO485kGjXnMQ3ldzafBeHg_fmWZFUI7LROb_WcpD928nmfRQvOkrP7czj5x0RRjVvdxHSmeB9If6sJlz7NvIsOl7DQlXeKNPiKjls7QtNf-fNmdGr9Q2Md2Z4Ctio4MEgHPgSIe7SvKrGdMCP8FBRv3eOWr8Z8vlU2MBJ_O5Yg9tZZZPTOxR3kiCr54nOJidRLVMgtlRQLtK1IMdruV31-1TwVgCGWCZdy5TRWgWfiLEdx2hHDrHoKu5RTkB_gzvl8sRihsewapQ";
pub(crate) const TOKEN_RSA_MISSING_SUB: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.s5JR-f8eQzqY92wReB9gdo-MGT7Drq2ITd_UAjb9kv-6zuWrS6EWzrCxiFR7YFMfBU9u3ozq7I_IcMENNU2WqzeEPuu3cRqtgfXImaVdjY8K9UK_4TjrlFr6NQz1sIrxtMKYVcZ1AOetPprb83lf5BX4S0E77ZZr7q9pK3ND8FXAqoZORh4T8ATkTuqtY342-eHlyM0hSXtCXEZ8Pspz3oIfo4uqQkM0Bicqa6DtQL578MnPAB902GQdlTYTYp_qnMbJ4HQULNjDFqW22jaICiDWiEzgDQPqXQXM8PTP8uoulx0V6gsZznwUp8pacxho0trJ7vsaJXz2BX-lGgK2-Q";
pub(crate) const TOKEN_RSA_EMAIL_UNVERIFIED: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjpmYWxzZSwibm9uY2UiOiJub25jZS0xIn0.tz_TDtvDwvZuB0msit0N_ruCgxUNlG0-SS5sc7N1mCPZSil33WkD_398WFAkn7Qsk4EPlig9ctw1KoOP0dd8BGRrsPeEUITSxbAy7tEm38sovZTcEC7tgEa30c6maNbxxgF-jtGfjbLDad9TaCwTAt-zIqTk62L0uR7tV_RGpQmG1IawnsqS3Ab0MKw9G3KI7hDk5ZsVfM8fUKXvqvr_aP9UplyUf84-nS4luKQ_4QeMe7Ju9duL0ttDS8riTiC2uAsxU8qr2aUXrLUvWeAnCpDPd7MyeMYf8d_1ifg62up8jciyLECNal8xS7Y6562VBU4IpPjiDwgxevMtOdrdNQ";
pub(crate) const TOKEN_RSA_EMAIL_STRING: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjoidHJ1ZSIsIm5vbmNlIjoibm9uY2UtMSJ9.Jieu0SljAQzw8gOxH1M4D3SLsMTl3ww4vOS0_SPjUOVs6jjg-vV6O9Ff9AbaGJ34KiYoRPXOmNQr501R269as11XGV0eY6i2WJkkBierUdTykiq8T4p1rgbdnX0XPiS-T7TQdMw8eGFDbQrZJCgpN_UlSWrXvKIrfX_XV_pj52vF6Ct0_CzndZ62wdWVk5cI_13j3sLQyj3j47nlzJJF_eDDancvG0XZxmGz78ope-8AS_AgmgRNBnRK5Vcblqz5hhCV_38LoE0eirHJF3T6oW9-eBtSXdLJiR6r1xDBSmLxFqMRijLHu7wCkJnorVnLpZAzwPcZ442du-La-acpyA";
pub(crate) const TOKEN_RSA_OTHER_EMAIL: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJvdGhlckBiLmMiLCJlbWFpbF92ZXJpZmllZCI6dHJ1ZSwibm9uY2UiOiJub25jZS0xIn0.Zj7Pa5WsUxEpsio2osoK8APVa_sqM56Ft4deW9GaWUPX59il1wkph9gELO4ka35WkeFb4kKfuM1U7bva4W7Fi-vjS_i_idUM_4QyykGI_wao65NuBM4gFqqV9c0_HsYB8e3rTBg9ZWix1FS-1uDWNybwG454outtvSBVunV76__xBN9syzOeIo7g7HaocdSiWBPeNT5DTEKPEVvtci31dJl57WQXejD9NnqNOi70SPwfyKqQNzxJr_curExrIWItpDmuqH_YS0IWm9y03Vc0Mxrce5dTrn0wvmmiDRGoGgbYK2VibnHkSNU3t4PHQtEhZxRrYuCgQDxEGsaMXqgBZw";
pub(crate) const TOKEN_HS256: &str = "eyJhbGciOiJIUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.Yf0brbRIoUoTqxgXbtHzReg9Wf2Ruw_EhY7Iz9Scp8A";
pub(crate) const TOKEN_NONE: &str = concat!(
    "eyJhbGciOiJub25lIiwidHlwIjoiSldUIn0.eyJpc3MiOiJo",
    "dHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ."
);
pub(crate) const TOKEN_RSA_WRONG_KEY: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImVjLTEiLCJ0eXAiOiJKV1QifQ.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.FDgWzts1pZVTtlrCDFuZwkvrtnbi70fIL8Hh6xegvSHputPHDGiq5uuWEvIz8juFfvBXk5Aym0ZjnjGWNXZikq68akvCvI2uE9FZy5NliZ9PysFupCMaK1fqlNey19OjXtp3gXzcaA0iTVc5BTAGMBd4r1R6hLF4zQP-sTDFOVZlbu-V3P7iT-vzFLBAtZu8Y6j0XfWOi127Bc63foTKdrlV5pSOxCwPrpSVYdk8k9ltCNwfnTmBsCfsEZNXsmzXuTWPeXfneGuCFnf4MrwPI2rKkAyHWisq3RLN6eUKFitw81AQUxXGfhoGABH76gMiiKbWvONpDAHW_TbY8_Px6g";
pub(crate) const TOKEN_RSA_BAD_SIGNATURE: &str = "eyJhbGciOiJSUzI1NiIsImtpZCI6InJzYS0xIiwidHlwIjoiSldUIn0.eyJpc3MiOiJodHRwczovL2lzc3Vlci5leGFtcGxlIiwiYXVkIjoiY2xpZW50LTEiLCJzdWIiOiJ1c2VyLTEiLCJpYXQiOjE3MDAwMDAwMDAsImV4cCI6OTk5OTk5OTk5OSwiZW1haWwiOiJhQGIuYyIsImVtYWlsX3ZlcmlmaWVkIjp0cnVlLCJub25jZSI6Im5vbmNlLTEifQ.AxzH8SeJGwTbHs2SaMMIXQVVqM74haVn7PmWnB6qdqvHUkeVYKfVnN54DtDMMBHGhqAToO7Gh2K7tz1rSr82Em86PAoqLkKtqHixZDG5eKkkZMQt9ZE1SKYfyOePTnSuViSxpQqYfFpT6hDUAdlos80aX1tt5T9X9Ywjh_JJLi9-QilTFZJs1vK9VFYXdQHcrdUcZVZJW6_HTZC7i02vH4IoDAo_bAnKqngx_Mphvx5d7iqRh_wPo38T2apio9qft6EimAFp1STnO7XUkW9_ukEnNS-KvSq8cc7vL_mCC3wDayfYkfDC7N7RgShEXbY_WpcJogLdYjnayidjJDpbrg";

pub(crate) const PROOF_MAIN: &str =
    "3e7b1df004bfda7c8bcb86daca85f2ba3edb47214aec5b26f081b80433cedce2";
pub(crate) const PROOF_OTHER_USER: &str =
    "7a9304b81c59d98c96822db86d9d422ae505786e54b19fa8a89e742566ce25fb";
pub(crate) const PROOF_OTHER_SERVER: &str =
    "e23478a703ffd21d37a16ac3587f1adaae67c60cdd5ed38a017206df35ede8fe";
pub(crate) const PROOF_WORKED: &str =
    "5e2bbdb7592fc8ba4c214ab0fcb4cdbaf7a56d569427820a457dcc30e7888fd9";
pub(crate) const PROOF_NON_ASCII: &str =
    "97d3a5811662bbcbf8be14d3be5c1e0a6f3b90a4aeb5cdf7a900863ab5201d8e";
pub(crate) const PROOF_CASEFOLD: &str =
    "b2430e36d950e084205aa1e43b1948bf3369c777f511df7fb57f5d3a186e7ea1";
pub(crate) const PROOF_SUB: &str =
    "5c622160f612f22733e58d9b95dbd9ffb8dfe2a1c91eb4d305986a4daf9d1b99";
pub(crate) const PROOF_DEL: &str =
    "c1fb3c21e061653e1f9a6bf154750db7d1ce78642bbea32d52209da191b1c0f1";
pub(crate) const PROOF_STALE_PRINCIPAL: &str =
    "96b1c800d5bef7ce1cf70f0254ba351577c21cbfe009f1aba44e1ff15015de84";
pub(crate) const PROOF_AUDIT: &str =
    "147486211d0325885546aaa211f3da40f2485505309c8ec274071e7be201da5e";
pub(crate) const PROOF_SUB_OTHER: &str =
    "7c348399fc6c5d5cde9f7fedda5744ad12a0203739e1a5903413bc4add25e080";

pub(crate) const PROOF_NON_ASCII_TEXT: &str = r#"["oidc-nonce-v1", "srv-\ud83d\ude00", "u\u00e9", "a@b.c", {"audiences": ["cl\u00e9-1", "\ud83d\ude00"], "caller_field": "user_email", "issuer": "https://issuer.example/\u00e9\ud83d\ude00", "jwks_url": null, "mode": "audit", "principal_claim": "email", "require_email_verified": false}]"#;
pub(crate) const PROOF_DEL_TEXT: &str = r#"["oidc-nonce-v1", "srv", "u\u007f1", "a\u007f@b.c", {"audiences": ["client-1"], "caller_field": "user_email", "issuer": "https://issuer.example", "jwks_url": "https://issuer.example/jwks", "mode": "enforce", "principal_claim": "email", "require_email_verified": true}]"#;

pub(crate) fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn claims(entries: &[(&str, &str)]) -> JsonFields {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), json(value)))
        .collect()
}

pub(crate) fn rsa_keys() -> Vec<JsonValue> {
    vec![json(RSA_JWK)]
}

pub(crate) fn ec_keys() -> Vec<JsonValue> {
    vec![json(EC_JWK)]
}

pub(crate) fn rsa_ps_keys() -> Vec<JsonValue> {
    vec![json(RSA_PS_JWK)]
}

pub(crate) fn ec384_keys() -> Vec<JsonValue> {
    vec![json(EC384_JWK)]
}

pub(crate) fn jwks_document(keys: &[JsonValue]) -> JsonValue {
    serde_json::from_value(serde_json::json!({ "keys": keys })).unwrap()
}

pub(crate) fn binding_with_mode(mode: BindingMode) -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        mode,
        issuer: "https://issuer.example".to_owned(),
        jwks_url: Some("https://issuer.example/jwks".to_owned()),
        audiences: vec!["client-1".to_owned()],
        principal_claim: "email".to_owned(),
        caller_field: CallerField::UserEmail,
        require_email_verified: true,
    }
}

pub(crate) fn main_binding() -> MCPOAuthIdentityBinding {
    binding_with_mode(BindingMode::Enforce)
}

pub(crate) fn audit_binding() -> MCPOAuthIdentityBinding {
    binding_with_mode(BindingMode::Audit)
}

pub(crate) fn sub_binding() -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        principal_claim: "sub".to_owned(),
        caller_field: CallerField::UserId,
        ..binding_with_mode(BindingMode::Enforce)
    }
}

pub(crate) fn worked_binding() -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        mode: BindingMode::Enforce,
        issuer: "https://i".to_owned(),
        jwks_url: None,
        audiences: vec!["x".to_owned()],
        principal_claim: "email".to_owned(),
        caller_field: CallerField::UserId,
        require_email_verified: true,
    }
}

pub(crate) fn non_ascii_binding() -> MCPOAuthIdentityBinding {
    MCPOAuthIdentityBinding {
        mode: BindingMode::Audit,
        issuer: "https://issuer.example/\u{e9}\u{1f600}".to_owned(),
        jwks_url: None,
        audiences: vec!["cl\u{e9}-1".to_owned(), "\u{1f600}".to_owned()],
        principal_claim: "email".to_owned(),
        caller_field: CallerField::UserEmail,
        require_email_verified: false,
    }
}

pub(crate) fn now() -> DateTime<Utc> {
    DateTime::from_timestamp(1_800_000_000, 0).unwrap()
}

pub(crate) fn clock() -> IdentityClock {
    Arc::new(now)
}

pub(crate) fn server(server_id: &str, oauth_binding: Option<MCPOAuthIdentityBinding>) -> MCPServer {
    let value = serde_json::json!({
        "server_id": server_id,
        "name": "Server",
        "transport": "http",
        "auth_type": "oauth2",
        "oauth2_flow": "authorization_code",
        "oauth_identity_binding": oauth_binding,
    });
    serde_json::from_value(value).unwrap()
}

#[derive(Clone, Default)]
pub(crate) struct FakeJsonGet {
    requests: Arc<Mutex<Vec<String>>>,
    replies: Arc<Mutex<VecDeque<Result<JsonValue, String>>>>,
}

impl FakeJsonGet {
    pub(crate) fn scripted(replies: Vec<Result<JsonValue, String>>) -> Self {
        Self {
            requests: Arc::default(),
            replies: Arc::new(Mutex::new(replies.into())),
        }
    }

    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl JsonGet for FakeJsonGet {
    fn get_json(&self, url: &str) -> impl Future<Output = Result<JsonValue, JsonGetError>> + Send {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(url.to_owned());
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front();
        let result = match reply {
            Some(Ok(document)) => Ok(document),
            Some(Err(message)) => Err(JsonGetError { message }),
            None => Err(JsonGetError {
                message: format!("no scripted reply for {url}"),
            }),
        };
        async move { result }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeUsers {
    pub email: Option<String>,
}

impl ActiveUserEmail for FakeUsers {
    fn active_user_email(&self, _user_id: &str) -> impl Future<Output = Option<String>> + Send {
        let email = self.email.clone();
        async move { email }
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeStore {
    pub credential: Option<StoredOAuthCredential>,
    pub error: Option<String>,
}

impl UserCredentialStore for FakeStore {
    fn oauth_credential(
        &self,
        _user_id: &str,
        _server_id: &str,
    ) -> impl Future<Output = Result<Option<StoredOAuthCredential>, CredentialReadError>> + Send
    {
        let result = match &self.error {
            Some(message) => Err(CredentialReadError {
                message: message.clone(),
            }),
            None => Ok(self.credential.clone()),
        };
        async move { result }
    }
}

pub(crate) fn stored(refresh_token: &str, proof: &str) -> StoredOAuthCredential {
    StoredOAuthCredential {
        refresh_token: Some(SecretString::from(refresh_token)),
        identity_binding_proof: Some(proof.to_owned()),
    }
}

pub(crate) type FakeBinder = IdentityBinder<FakeJsonGet, FakeUsers, FakeStore>;

pub(crate) fn binder(
    replies: Vec<Result<JsonValue, String>>,
    users: FakeUsers,
    store: FakeStore,
) -> FakeBinder {
    IdentityBinder::new(
        IssuerJwks::new(FakeJsonGet::scripted(replies), clock()),
        users,
        store,
        clock(),
    )
}

#[derive(Clone, Default)]
pub(crate) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    pub(crate) fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .unwrap()
    }
}

impl io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn capture() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .finish();
    (captured, set_default(subscriber))
}
