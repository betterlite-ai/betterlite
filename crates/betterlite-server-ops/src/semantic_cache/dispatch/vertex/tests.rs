#![cfg(test)]

use super::{Cl100k, Counter, TextTokenCounter as _};

#[test]
fn vertex_counter_counts_the_text() {
    let counter = Counter(Cl100k::new().unwrap());
    assert_eq!(
        counter
            .count_text("gemini-embedding-2-preview", "hello there world")
            .unwrap(),
        3_u32
    );
}
