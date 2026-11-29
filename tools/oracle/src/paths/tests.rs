#![cfg(test)]

use std::net::TcpListener;

use crate::paths::free_port;

#[test]
fn a_reserved_gateway_port_binds_a_listener_while_the_guard_lives() {
    let reserved = free_port().unwrap();
    assert!(reserved.address.port() > 1);
    let _listener = TcpListener::bind(reserved.address).unwrap();
}
