#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_server_mcp::mcp::outbound_credentials::TokenKey;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::chain::RedisChain as _;
use betterlite_server_mcp::mcp::outbound_credentials::per_user_oauth_store::lazy::RedisAvailability as _;
use betterlite_server_mcp::mcp::outbound_credentials::sso_assertion_refresher::store::CoordinatorFactory as _;
use betterlite_server_ops::redis_cache_wiring::build::RedisCacheRequest;
use redis::{from_redis_value, parse_redis_value};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

use crate::app::mcp::core::McpCore;
use crate::app::mcp::identity::McpIdentity;
use crate::app::mcp::tokens::McpTokens;
use crate::routes::tests::{empty_config, executor_and_shared};
use crate::shared_ports::tests::support::{overrides, wiring};

type Commands = Arc<Mutex<Vec<Vec<String>>>>;

async fn respond(stream: TcpStream, commands: Commands) {
    let (reader, mut writer) = stream.into_split();
    let mut buffer = BufReader::new(reader);
    let mut frame = Vec::new();
    while buffer
        .read_until(b'\n', &mut frame)
        .await
        .unwrap_or_default()
        > 0
    {
        let Ok(parsed) = parse_redis_value(&frame) else {
            continue;
        };
        let args = from_redis_value::<Vec<String>>(parsed).unwrap();
        frame.clear();
        let reply = match args.first().map(String::as_str) {
            Some("GET") => "$-1\r\n",
            Some("EVAL" | "DEL") => ":1\r\n",
            Some("PING") => "+PONG\r\n",
            _ => "+OK\r\n",
        };
        commands.lock().unwrap().push(args);
        if writer.write_all(reply.as_bytes()).await.is_err() {
            break;
        }
    }
}

pub(in crate::app::mcp::tokens) async fn fake_cache(
    tasks: &mut JoinSet<()>,
) -> (RedisCache, Commands) {
    let socket = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = socket.local_addr().unwrap().port();
    let commands = Commands::default();
    let recorded = Arc::clone(&commands);
    tasks.spawn(async move {
        let mut clients = JoinSet::new();
        while let Ok((stream, _address)) = socket.accept().await {
            clients.spawn(respond(stream, Arc::clone(&recorded)));
        }
    });
    let request = RedisCacheRequest {
        overrides: overrides(port),
        family: RedisCacheFamily::Standalone,
        namespace: Some("gateway".to_owned()),
        redis_flush_size: None,
    };
    let env = BTreeMap::<String, String>::new();
    let cache = wiring().build(request, &env).await.unwrap();
    (cache, commands)
}

#[tokio::test]
async fn both_tiers_must_be_present_on_each_build() {
    let config = empty_config();
    let (_executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let core = McpCore::build(&config, &shared);
    let identity = McpIdentity::build(&core, &config, &shared);
    let ports = McpTokens::build(&core, &identity, &shared);
    let runtime = &ports.assertions.factory;
    assert!(!runtime.is_available());
    assert!(runtime.parts().is_none());
    assert!(runtime.coordinator().is_none());
    let mut tasks = JoinSet::new();
    let (redis, _commands) = fake_cache(&mut tasks).await;
    let client = Arc::new(redis);
    shared
        .cache
        .attach_redis_cache(Some(Arc::clone(&client)), None);
    assert!(runtime.parts().is_none());
    *shared.cache_reinit.usage.lock().unwrap() = Some(Arc::clone(&client));
    assert!(runtime.is_available());
    assert!(runtime.parts().is_some());
    assert!(runtime.coordinator().is_some());
    shared.redis.usage = Some(client);
    *shared.cache_reinit.usage.lock().unwrap() = None;
    let ready = McpTokens::build(&core, &identity, &shared);
    let startup = &ready.assertions.factory;
    assert!(startup.parts().is_some());
    *shared.cache.redis_cache.write().unwrap() = None;
    assert!(startup.parts().is_none());
    assert!(startup.coordinator().is_none());
    assert!(!startup.is_available());
}

#[tokio::test]
async fn locks_use_the_shared_clients_namespace() {
    let config = empty_config();
    let (_executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let core = McpCore::build(&config, &shared);
    let mut tasks = JoinSet::new();
    let (redis, commands) = fake_cache(&mut tasks).await;
    shared.redis.usage = Some(Arc::new(redis));
    shared
        .cache
        .attach_redis_cache(shared.redis.usage.clone(), None);
    let identity = McpIdentity::build(&core, &config, &shared);
    let ports = McpTokens::build(&core, &identity, &shared);
    let runtime = &ports.assertions.factory;
    let parts = runtime.parts().unwrap();
    let key = TokenKey {
        user_id: "amy".to_owned(),
        server_id: "docs".to_owned(),
    };
    parts
        .coordinator
        .run(
            key,
            Box::new(|| Box::pin(async { Ok(None) })),
            Box::new(|| Box::pin(async { panic!("unexpected contention") })),
        )
        .await
        .unwrap();
    let recorded = commands.lock().unwrap();
    let lock = recorded.iter().find(|call| call[0] == "SET").unwrap();
    assert_eq!(lock[1], "gateway:mcp:refresh_lock:amy:docs");
    assert!(
        recorded
            .iter()
            .any(|call| call[0] == "EVAL" && call[3] == lock[1])
    );
}
