use std::collections::BTreeMap;
use std::io::{self, Write};

use crate::terminal_styling::{color, supports_color};

pub(crate) const RED: &str = "\x1b[1;31m";
pub(crate) const GREEN: &str = "\x1b[1;32m";
pub(crate) const YELLOW: &str = "\x1b[1;33m";

#[must_use]
pub(crate) fn line(code: &str, text: &str, environment: &BTreeMap<String, String>) -> String {
    color(code, text, supports_color(environment))
}

pub(crate) fn write_line<W>(
    writer: &mut W,
    code: &str,
    text: &str,
    environment: &BTreeMap<String, String>,
) -> io::Result<()>
where
    W: Write + ?Sized,
{
    writeln!(writer, "{}", line(code, text, environment))
}
