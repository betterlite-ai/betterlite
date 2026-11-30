use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use tokio::net::TcpSocket;

pub struct ReservedPort {
    pub address: SocketAddr,
    pub socket: TcpSocket,
}

impl ReservedPort {
    // an explicit SO_REUSEADDR bind shares the port with this guard, while port 0 never gets it
    pub fn bind() -> io::Result<Self> {
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))?;
        Ok(Self {
            address: socket.local_addr()?,
            socket,
        })
    }
}

mod tests;
