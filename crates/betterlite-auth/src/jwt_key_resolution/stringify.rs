use betterlite_paths::paths::Document;

// str(claim_value): a string stays raw, and every other JSON type takes Python's repr.
pub fn python_str(value: &Document) -> String {
    match value.json.as_str() {
        Some(text) => text.to_owned(),
        None => python_repr(value),
    }
}

fn python_repr(value: &Document) -> String {
    if value.json.is_null() {
        return "None".to_owned();
    }
    if let Some(flag) = value.json.as_bool() {
        return String::from(if flag { "True" } else { "False" });
    }
    if let Some(text) = value.json.as_str() {
        return python_string(text);
    }
    if let Some(items) = value.json.as_array() {
        let rendered: Vec<String> = items
            .iter()
            .map(|item| python_repr(&Document { json: item.clone() }))
            .collect();
        return format!("[{}]", rendered.join(", "));
    }
    if let Some(fields) = value.json.as_object() {
        let rendered: Vec<String> = fields
            .iter()
            .map(|(name, item)| {
                let rendered_item = python_repr(&Document { json: item.clone() });
                format!("{}: {rendered_item}", python_string(name))
            })
            .collect();
        return format!("{{{}}}", rendered.join(", "));
    }
    python_number(value)
}

// Python prints an int as its digits and a float with repr's fixed/scientific switch.
fn python_number(value: &Document) -> String {
    let text = value.json.to_string();
    if !text.contains(['.', 'e', 'E']) {
        return text;
    }
    value.json.as_f64().map_or(text, python_float)
}

// repr(float): shortest round-trip digits, fixed for exponents -4..16 and scientific outside, with a signed two-digit exponent.
fn python_float(value: f64) -> String {
    if value == 0.0_f64 {
        return if value.is_sign_negative() {
            "-0.0".to_owned()
        } else {
            "0.0".to_owned()
        };
    }
    let scientific = format!("{:e}", value.abs());
    let (mantissa, exponent_text) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let digits: String = mantissa.chars().filter(|character| *character != '.').collect();
    let exponent: i32 = exponent_text.parse().unwrap_or(0);
    let mut rendered = String::with_capacity(digits.len() + 8);
    if value.is_sign_negative() {
        rendered.push('-');
    }
    if (-4..16).contains(&exponent) {
        push_fixed(&mut rendered, &digits, exponent);
    } else {
        push_scientific(&mut rendered, &digits, exponent);
    }
    rendered
}

fn push_fixed(rendered: &mut String, digits: &str, exponent: i32) {
    if exponent < 0 {
        let zeros = usize::try_from(-exponent).unwrap_or(0).saturating_sub(1);
        rendered.push_str("0.");
        rendered.push_str(&"0".repeat(zeros));
        rendered.push_str(digits);
        return;
    }
    let whole = usize::try_from(exponent).unwrap_or(0).saturating_add(1);
    let mut characters = digits.chars();
    for _ in 0..whole {
        if let Some(character) = characters.next() {
            rendered.push(character);
        } else {
            rendered.push('0');
        }
    }
    rendered.push('.');
    let fraction: String = characters.collect();
    if fraction.is_empty() {
        rendered.push('0');
    } else {
        rendered.push_str(&fraction);
    }
}

fn push_scientific(rendered: &mut String, digits: &str, exponent: i32) {
    let mut characters = digits.chars();
    if let Some(first) = characters.next() {
        rendered.push(first);
    }
    let rest: String = characters.collect();
    if !rest.is_empty() {
        rendered.push('.');
        rendered.push_str(&rest);
    }
    rendered.push('e');
    rendered.push(if exponent < 0 { '-' } else { '+' });
    rendered.push_str(&format!("{:02}", exponent.unsigned_abs()));
}

// repr(str): CPython picks the quote that needs fewer escapes and always escapes control characters.
fn python_string(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut rendered = String::with_capacity(text.len() + 2);
    rendered.push(quote);
    for character in text.chars() {
        match character {
            '\\' => rendered.push_str("\\\\"),
            '\n' => rendered.push_str("\\n"),
            '\r' => rendered.push_str("\\r"),
            '\t' => rendered.push_str("\\t"),
            escaped if escaped == quote => {
                rendered.push('\\');
                rendered.push(escaped);
            }
            control if control.is_control() => {
                rendered.push_str(&format!("\\x{:02x}", u32::from(control)));
            }
            plain => rendered.push(plain),
        }
    }
    rendered.push(quote);
    rendered
}
