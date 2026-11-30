#![cfg(test)]

use std::io;

use tokio::net::{TcpListener, TcpSocket, TcpStream};

use crate::reserved_port::ReservedPort;

#[tokio::test]
async fn a_server_binds_and_serves_the_reserved_address_while_the_guard_lives() {
    let reserved = ReservedPort::bind().unwrap();
    let listener = TcpListener::bind(reserved.address).await.unwrap();
    let client = TcpStream::connect(reserved.address).await.unwrap();
    let (accepted, _peer) = listener.accept().await.unwrap();
    assert_eq!(accepted.peer_addr().unwrap(), client.local_addr().unwrap());
}

#[tokio::test]
async fn the_port_stays_held_after_the_server_closes() {
    let reserved = ReservedPort::bind().unwrap();
    {
        let listener = TcpListener::bind(reserved.address).await.unwrap();
        let _client = TcpStream::connect(reserved.address).await.unwrap();
        let _accepted = listener.accept().await.unwrap();
    }
    let connect_error = TcpStream::connect(reserved.address).await.unwrap_err();
    assert_eq!(connect_error.kind(), io::ErrorKind::ConnectionRefused);
    let bind_error = TcpSocket::new_v4()
        .unwrap()
        .bind(reserved.address)
        .unwrap_err();
    assert_eq!(bind_error.kind(), io::ErrorKind::AddrInUse);
}
