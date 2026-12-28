#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_client_reuse::error::ClientReuseError;
use betterlite_redis::redis_client_reuse::transport::RedisCacheFamily;
use betterlite_redis::redis_connection_settings::model::nodes::StartupNodesInput;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::join;
use futures_util::{SinkExt as _, StreamExt as _};
use redis::{ValueCodec, from_redis_value};
use rstest::rstest;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Handle;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_util::codec::Framed;

use super::{manager, params, wiring};
use crate::coord_redis_boot::build::{
    REDIS_CLUSTER_NODES, build_from_live_environment, build_selected, build_usage_redis,
    client_environment, fallback_request, live_target, usage_request,
};
use crate::coord_redis_boot::error::CoordRedisError;
use crate::redis_cache_wiring::build::RedisCacheWiringError;

pub(super) async fn start_node(tasks: &mut JoinSet<()>, deny_ping: bool) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tasks.spawn(async move {
        let mut sessions = JoinSet::new();
        while let Ok((stream, _peer)) = listener.accept().await {
            sessions.spawn(serve(stream, port, deny_ping));
        }
        sessions.shutdown().await;
    });
    port
}

async fn serve(stream: TcpStream, port: u16, deny_ping: bool) {
    let mut frames = Framed::new(stream, ValueCodec::default());
    let slots = format!("*1\r\n*3\r\n:0\r\n:16383\r\n*2\r\n$9\r\n127.0.0.1\r\n:{port}\r\n");
    while let Some(Ok(frame)) = frames.next().await {
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        let reply = match args[0].as_str() {
            "PING" if deny_ping => b"-NOPERM PING is disabled\r\n".as_slice(),
            "PING" => b"+PONG\r\n".as_slice(),
            "CLUSTER" => slots.as_bytes(),
            "INFO" if deny_ping => b"$21\r\nredis_version:8.1.0\r\n\r\n",
            "INFO" => b"-ERR INFO disabled\r\n",
            _ => b"+OK\r\n",
        };
        if frames.send(reply.to_vec()).await.is_err() {
            break;
        }
    }
}

async fn withhold_first_ping(listener: TcpListener) {
    let (stream, _peer) = listener.accept().await.unwrap();
    let mut frames = Framed::new(stream, ValueCodec::default());
    loop {
        let frame = frames.next().await.unwrap().unwrap();
        let args = from_redis_value::<Vec<String>>(frame).unwrap();
        if args[0] == "PING" {
            break;
        }
        assert_eq!(args[0], "CLIENT");
        frames.send(b"+OK\r\n".to_vec()).await.unwrap();
    }
    // A timeout on a blocking task alone would leave this socket open.
    assert!(frames.next().await.is_none());
}

#[tokio::test]
async fn live_replacement_closes_a_stalled_first_ping() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#);
    let reader = manager(&[(REDIS_CLUSTER_NODES, &nodes)]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let config = params(r#"{"startup_nodes":[{"host":"cache","port":6379}]}"#);
    let wire = wiring();
    let build = build_usage_redis(&config, &wire, &secrets);
    let (result, ()) = timeout(
        Duration::from_secs(4),
        join(build, withhold_first_ping(listener)),
    )
    .await
    .expect("the replacement must time out and close its connection");
    assert!(matches!(
        result,
        Err(CoordRedisError::Build(RedisCacheWiringError::Connect(
            RedisCacheError::ClientReuse(ClientReuseError::Timeout(_))
        )))
    ));
}

fn replace_answer(reader: &RecordingReader, answer: &str) {
    assert!(
        reader
            .reads
            .lock()
            .unwrap()
            .iter()
            .any(|name| name == REDIS_CLUSTER_NODES)
    );
    let mut answers = reader.answers.lock().unwrap();
    answers.insert(REDIS_CLUSTER_NODES.to_owned(), answer.to_owned());
}

#[tokio::test]
async fn live_cluster_only_fallback_uses_three_independent_answers() {
    let first = r#"[{"host":"first","port":6379}]"#;
    let second = r#"[{"host":"second","port":6380}]"#;
    let reader = manager(&[(REDIS_CLUSTER_NODES, first)]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![REDIS_CLUSTER_NODES.to_owned()]),
        Arc::default(),
    );
    assert!(live_target(&secrets).await.unwrap());
    replace_answer(&reader, second);
    let (request, client) = fallback_request(&secrets).await.unwrap();
    assert_eq!(request.family, RedisCacheFamily::Cluster);
    assert_eq!(
        request.overrides.startup_nodes,
        Some(StartupNodesInput::Text(second.to_owned()))
    );
    replace_answer(&reader, "broken");
    let error = build_selected(request, client, &wiring(), &secrets)
        .await
        .err()
        .expect("malformed third answer must prevent construction");
    assert!(matches!(error, CoordRedisError::ClusterNodes { .. }));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 3]
    );
}

#[tokio::test]
async fn live_cluster_only_fallback_checks_presence_before_the_build() {
    let mut tasks = JoinSet::new();
    let port = start_node(&mut tasks, false).await;
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#);
    let reader = manager(&[(REDIS_CLUSTER_NODES, &nodes)]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![REDIS_CLUSTER_NODES.to_owned()]),
        Arc::default(),
    );
    let cache = build_from_live_environment(&wiring(), &secrets)
        .await
        .unwrap()
        .unwrap();
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 3]
    );
    tasks.shutdown().await;
}

#[rstest]
#[case::nodes(r#"[{"host":"seed","port":6379}]"#, Some("malformed"))]
#[case::empty("[]", Some("malformed"))]
#[case::no_replacement("[]", None)]
#[tokio::test]
async fn live_client_cluster_discovered_after_a_miss_requires_recheck(
    #[case] nodes: &str,
    #[case] replacement: Option<&str>,
) {
    let reader = manager(&[]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![REDIS_CLUSTER_NODES.to_owned()]),
        Arc::default(),
    );
    let request = usage_request(&params(r#"{"host":"cache"}"#), &secrets)
        .await
        .unwrap();
    assert_eq!(request.family, RedisCacheFamily::Standalone);
    replace_answer(&reader, nodes);
    let client = client_environment(&request, &secrets, Vec::new())
        .await
        .unwrap();
    if let Some(answer) = replacement {
        replace_answer(&reader, answer);
    } else {
        reader.answers.lock().unwrap().clear();
    }
    let result = build_selected(request, client, &wiring(), &secrets).await;
    assert!(matches!(
        (replacement, result),
        (Some(_), Err(CoordRedisError::ClusterNodes { .. }))
            | (None, Err(CoordRedisError::MissingTarget))
    ));
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 3]
    );
}

#[tokio::test]
async fn live_late_cluster_refresh_preserves_the_standalone_cache_family() {
    let mut tasks = JoinSet::new();
    let stale = RefusedPort::bind().unwrap();
    let first = stale.address.port();
    let second = start_node(&mut tasks, false).await;
    let reader = manager(&[]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![REDIS_CLUSTER_NODES.to_owned()]),
        Arc::default(),
    );
    let request = usage_request(&params(r#"{"host":"cache"}"#), &secrets)
        .await
        .unwrap();
    replace_answer(
        &reader,
        &format!(r#"[{{"host":"127.0.0.1","port":{first}}}]"#),
    );
    let client = client_environment(&request, &secrets, Vec::new())
        .await
        .unwrap();
    replace_answer(
        &reader,
        &format!(r#"[{{"host":"127.0.0.1","port":{second}}}]"#),
    );
    let cache = build_selected(request, client, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert_eq!(
        cache.transport.settings.startup_nodes.as_ref().unwrap()[0].port,
        i64::from(second)
    );
    assert!(cache.admin.ping(None).await.unwrap());
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 4]
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_unreachable_sync_replacement_fails_despite_a_working_original() {
    let mut tasks = JoinSet::new();
    let port = start_node(&mut tasks, false).await;
    let refused = RefusedPort::bind().unwrap();
    let replacement = refused.address.port();
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#);
    let reader = manager(&[(REDIS_CLUSTER_NODES, &nodes)]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let config = params(r#"{"host":"cache"}"#);
    let original = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert!(original.admin.ping(None).await.unwrap());
    let request = usage_request(&config, &secrets).await.unwrap();
    let client = client_environment(&request, &secrets, Vec::new())
        .await
        .unwrap();
    replace_answer(
        &reader,
        &format!(r#"[{{"host":"127.0.0.1","port":{replacement}}}]"#),
    );
    let failure = build_selected(request, client, &wiring(), &secrets)
        .await
        .err()
        .expect("an unreachable sync cluster must fail before INFO");
    assert!(matches!(failure, CoordRedisError::Build(_)));
    assert!(original.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_late_cluster_survives_a_missing_replacement() {
    let mut tasks = JoinSet::new();
    let port = start_node(&mut tasks, false).await;
    let reader = manager(&[]);
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![REDIS_CLUSTER_NODES.to_owned()]),
        Arc::default(),
    );
    let request = usage_request(&params(r#"{"host":"127.0.0.1"}"#), &secrets)
        .await
        .unwrap();
    replace_answer(
        &reader,
        &format!(r#"[{{"host":"127.0.0.1","port":{port}}}]"#),
    );
    let client = client_environment(&request, &secrets, Vec::new())
        .await
        .unwrap();
    reader.answers.lock().unwrap().clear();
    let cache = build_selected(request, client, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.transport.family, RedisCacheFamily::Standalone);
    assert!(cache.transport.settings.startup_nodes.is_none());
    assert_eq!(cache.transport.settings.host.as_deref(), Some("127.0.0.1"));
    let admin = Arc::clone(&cache.admin);
    assert!(
        Handle::current()
            .spawn_blocking(move || admin.sync_ping(None))
            .await
            .unwrap()
            .unwrap()
    );
    assert_eq!(
        reader.reads.lock().unwrap().as_slice(),
        [REDIS_CLUSTER_NODES; 4]
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn live_replacement_allows_topology_discovery_without_ping_permission() {
    let mut tasks = JoinSet::new();
    let original = start_node(&mut tasks, false).await;
    let replacement = start_node(&mut tasks, true).await;
    let nodes = format!(r#"[{{"host":"127.0.0.1","port":{replacement}}}]"#);
    let reader = manager(&[(REDIS_CLUSTER_NODES, &nodes)]);
    let secrets = live_with_reader(reader, None, Arc::default());
    let config = params(&format!(
        r#"{{"startup_nodes":[{{"host":"127.0.0.1","port":{original}}}]}}"#
    ));
    let cache = build_usage_redis(&config, &wiring(), &secrets)
        .await
        .unwrap();
    assert_eq!(cache.redis_major_version, 8);
    assert!(cache.admin.ping(None).await.unwrap());
    tasks.shutdown().await;
}
