#![cfg(test)]

use std::net::TcpListener;

use betterlite_test_ports::reserved_port::ReservedPort;

#[test]
fn a_reserved_gateway_port_binds_a_listener_while_the_guard_lives() {
    let reserved = ReservedPort::bind().unwrap();
    assert!(reserved.address.port() > 1);
    let _listener = TcpListener::bind(reserved.address).unwrap();
}
