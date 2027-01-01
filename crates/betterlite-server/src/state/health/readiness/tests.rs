#![cfg(test)]

use std::io;
use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_prompts::arguments::json::Json as IndexInfo;
use rstest::rstest;
use tokio::io::{AsyncBufRead, AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::{CacheReport, Callbacks, ReadinessSources as _, Sources};
use crate::cache_settings_update::manager::{CacheParams, CacheReinit as _};
use crate::routes::tests::{empty_config, state_for};

#[rstest]
#[case::index("*2\r\n+index_name\r\n+health-index\r\n", true)]
#[case::failure("*1\r\n+invalid\r\n", false)]
#[tokio::test(flavor = "multi_thread")]
async fn readiness_reports_valkey_index(#[case] answer: &str, #[case] valid: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("redis://{}", listener.local_addr().unwrap());
    let (observed, mut commands) = mpsc::channel(1);
    let mut tasks = JoinSet::new();
    let reply: Arc<str> = Arc::from(answer);
    tasks.spawn(async move {
        let mut connections = JoinSet::new();
        while let Ok((stream, _address)) = listener.accept().await {
            let response = Arc::clone(&reply);
            let captured = observed.clone();
            connections.spawn(serve_index(stream, response, captured));
            while connections.try_join_next().is_some() {}
        }
    });
    let state = state_for(&empty_config());
    let settings = CacheParams::from([
        (
            String::from("type"),
            Json::Text(String::from("valkey-semantic")),
        ),
        (String::from("redis_url"), Json::Text(url)),
        (
            String::from("valkey_semantic_cache_index_name"),
            Json::Text(String::from("health-index")),
        ),
    ]);
    state.shared.cache_reinit.init_cache(&settings).unwrap();
    let sources = Sources {
        callbacks: Arc::new(Callbacks(Arc::clone(&state.shared.callbacks))),
        response_cache: Arc::clone(&state.shared.response_cache),
        redis_configured: false,
        usage: Arc::clone(&state.shared.cache_reinit.usage),
        router: Arc::clone(&state.shared.router),
        sso: Arc::clone(&state.auth_context_sources.sso),
    };
    assert!(!sources.redis_configured());
    let report = sources.cache_report().await.unwrap().unwrap();
    let CacheReport::Semantic {
        cache_type,
        index_info,
    } = report
    else {
        panic!("the installed Valkey cache must return index info");
    };
    assert_eq!(cache_type, "valkey-semantic");
    assert_eq!(commands.try_recv().unwrap(), ["FT.INFO", "health-index"]);
    if valid {
        assert_eq!(
            index_info,
            serde_json::from_str(r#"{"index_name":"health-index"}"#).unwrap()
        );
    } else {
        assert_eq!(
            index_info,
            IndexInfo::Text(String::from(
                "index does not exist - error: the FT.INFO reply from Valkey is malformed"
            ))
        );
    }
}

async fn serve_index(stream: TcpStream, answer: Arc<str>, captured: mpsc::Sender<Vec<String>>) {
    let (reader, mut writer) = stream.into_split();
    let mut buffered = BufReader::new(reader);
    while let Ok(Some(words)) = read_resp(&mut buffered).await {
        let response = match words.first().map(String::as_str) {
            Some("FT.INFO") => {
                captured.try_send(words).unwrap();
                answer.as_ref()
            }
            Some("PING") => "+PONG\r\n",
            Some("CLIENT") => "+OK\r\n",
            Some(_) | None => "-ERR unexpected fixture command\r\n",
        };
        if writer.write_all(response.as_bytes()).await.is_err() {
            return;
        }
    }
}

async fn read_resp<Reader>(reader: &mut Reader) -> io::Result<Option<Vec<String>>>
where
    Reader: AsyncBufRead + Unpin,
{
    let mut line = String::new();
    if reader.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let count: usize = line.trim_end().strip_prefix('*').unwrap().parse().unwrap();
    let mut words = Vec::with_capacity(count);
    for _ in 0..count {
        line.clear();
        reader.read_line(&mut line).await?;
        assert!(line.starts_with('$'));
        line.clear();
        reader.read_line(&mut line).await?;
        words.push(line.trim_end().to_owned());
    }
    Ok(Some(words))
}

#[tokio::test]
async fn readiness_observes_router_redis_attached_after_mount() {
    use crate::app::inference::router_completion::tests::install_router;
    use crate::budget_services::tests::support::redis_cache;
    use betterlite_redis_fixture::server::RedisFixture;

    let state = state_for(&empty_config());
    let mut sources = Sources {
        callbacks: Arc::new(Callbacks(Arc::clone(&state.shared.callbacks))),
        response_cache: Arc::clone(&state.shared.response_cache),
        redis_configured: true,
        usage: Arc::clone(&state.shared.cache_reinit.usage),
        router: Arc::clone(&state.shared.router),
        sso: Arc::clone(&state.auth_context_sources.sso),
    };
    assert!(sources.redis_configured());
    sources.redis_configured = false;
    assert!(!sources.redis_configured());
    assert!(install_router(&state, false));
    assert!(!sources.redis_configured());
    let fixture = RedisFixture::start().await.unwrap();
    let client = redis_cache(&fixture).await;
    *state.shared.cache_reinit.usage.lock().unwrap() = Some(Arc::clone(&client));
    assert!(sources.redis_configured());
    *state.shared.cache_reinit.usage.lock().unwrap() = None;
    assert!(!sources.redis_configured());
    let router = state.shared.router.get().unwrap();
    assert!(router.attach_redis(client));
    assert!(sources.redis_configured());
}
