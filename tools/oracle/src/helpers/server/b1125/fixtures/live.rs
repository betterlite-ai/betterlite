use crate::OracleError;
use crate::websocket_driver::DriverError;
use crate::websocket_oracle::WebSocketCase;
use rcgen::generate_simple_self_signed;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

// LiteLLM's Live handler passes an SSL context even for a loopback provider, so its client needs wss.
pub(super) struct Live {
    listener: TcpListener,
    provider: SocketAddr,
    deadline: Duration,
}

pub(super) async fn bind(
    case: &WebSocketCase,
    provider: SocketAddr,
) -> Result<(String, Option<Live>), DriverError> {
    if !case.config.contains("__LIVE_PROVIDER__") {
        return Ok((format!("http://{provider}"), None));
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let base = format!("https://{}", listener.local_addr()?);
    let live = Live {
        listener,
        provider,
        deadline: Duration::from_secs(case.execution_seconds),
    };
    Ok((base, Some(live)))
}

pub(super) async fn serve(front: Option<Live>) -> Result<(), OracleError> {
    if let Some(live) = front {
        timeout(live.deadline, live.forward())
            .await
            .map_err(DriverError::Timeout)?
            .map_err(DriverError::Io)?;
    }
    Ok(())
}

impl Live {
    async fn forward(self) -> io::Result<()> {
        let identity = generate_simple_self_signed(vec![Ipv4Addr::LOCALHOST.to_string()])
            .map_err(io::Error::other)?;
        let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
        let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
            .map_err(io::Error::other)?;
        let acceptor = TlsAcceptor::from(Arc::new(server));
        let (socket, _peer) = self.listener.accept().await?;
        let mut client = acceptor.accept(socket).await?;
        let mut provider = TcpStream::connect(self.provider).await?;
        // A peer can drop TLS after the WebSocket close, which both transcript readers still verify.
        if let Err(error) = copy_bidirectional(&mut client, &mut provider).await {
            if !matches!(
                error.kind(),
                io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::BrokenPipe
            ) {
                return Err(error);
            }
            tracing::debug!(%error, "Live fixture socket closed");
        }
        Ok(())
    }
}
