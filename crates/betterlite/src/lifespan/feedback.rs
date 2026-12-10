use std::io::{self, Write};

use rand::RngExt as _;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};

const BOX_WIDTH: usize = 60;
const ADDRESS: &str = "https://github.com/BerriAI/litellm/issues/new";
const WHITE: &str = "\u{1b}[1;37m";
const RED: &str = "\u{1b}[1;31m";
const RESET: &str = "\u{1b}[0m";

// proxy_server.py's list_of_messages, in its order
const MESSAGES: [&str; 8] = [
    "'The thing I wish you improved is...'",
    "'A feature I really want is...'",
    "'The worst thing about this product is...'",
    "'This product would be better if...'",
    "'I don't like how this works...'",
    "'It would help me if you could add...'",
    "'This feature doesn't meet my needs because...'",
    "'I get frustrated when the product...'",
];

pub fn write_box(output: &mut dyn Write) -> io::Result<()> {
    output.write_all(box_text(chosen_message()).as_bytes())
}

#[must_use]
pub fn box_text(message: &str) -> String {
    let rule = format!("#{}#", "-".repeat(BOX_WIDTH));
    let blank = format!("#{}#", " ".repeat(BOX_WIDTH));
    let message_line = format!("# {} #", centered(message, BOX_WIDTH.saturating_sub(1)));
    let address_line = format!("# {} #", centered(ADDRESS, BOX_WIDTH.saturating_sub(1)));
    let mut text = String::from("\n");
    for line in [&rule, &blank, &message_line, &address_line, &blank, &rule] {
        text.push_str(WHITE);
        text.push_str(line);
        text.push_str(RESET);
        text.push('\n');
    }
    text.push('\n');
    text.push_str(" Thank you for using LiteLLM! - Krrish & Ishaan\n");
    text.push_str("\n\n\n");
    text.push_str(RED);
    text.push_str("Give Feedback / Get Help: ");
    text.push_str(ADDRESS);
    text.push_str(RESET);
    text.push('\n');
    text.push_str("\n\n");
    text
}

// Python's str.center: the odd margin goes on the left when the width is odd too
fn centered(text: &str, width: usize) -> String {
    let length = text.chars().count();
    let margin = width.saturating_sub(length);
    let left = (margin >> 1).saturating_add(margin & width & 1);
    let right = margin.saturating_sub(left);
    let left_padding = " ".repeat(left);
    let right_padding = " ".repeat(right);
    let mut padded = left_padding;
    padded.push_str(text);
    padded.push_str(&right_padding);
    padded
}

fn chosen_message() -> &'static str {
    let index = match StdRng::try_from_rng(&mut SysRng) {
        Ok(mut random) => random.random_range(0..MESSAGES.len()),
        Err(_) => 0,
    };
    MESSAGES.get(index).copied().unwrap_or(MESSAGES[0])
}
