#![cfg(test)]

use super::{Counter, TextTokenCounter as _};

#[test]
fn vertex_counter_returns_precomputed_usage() {
    let counter = Counter(3);
    assert_eq!(
        counter
            .count_text("gemini-embedding-2-preview", "hello there world")
            .unwrap(),
        3_u32
    );
}
