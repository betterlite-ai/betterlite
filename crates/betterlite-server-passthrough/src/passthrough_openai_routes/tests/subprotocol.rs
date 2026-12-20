use crate::passthrough_openai_routes::negotiated_subprotocol;
use crate::passthrough_openai_routes::testing::ScriptedSocket;

#[test]
fn subprotocol_takes_the_first_non_empty_entry() {
    let socket = ScriptedSocket::new("/", "", Some("realtime, chat"));
    assert_eq!(negotiated_subprotocol(&socket), Some("realtime".to_owned()));
}

#[test]
fn subprotocol_trims_and_drops_empty_pieces() {
    let socket = ScriptedSocket::new("/", "", Some(",  , realtime "));
    assert_eq!(negotiated_subprotocol(&socket), Some("realtime".to_owned()));
}

#[test]
fn subprotocol_is_none_without_a_header() {
    let socket = ScriptedSocket::new("/", "", None);
    assert_eq!(negotiated_subprotocol(&socket), None);
}

#[test]
fn subprotocol_is_none_for_an_empty_header() {
    let socket = ScriptedSocket::new("/", "", Some(" , "));
    assert_eq!(negotiated_subprotocol(&socket), None);
}
