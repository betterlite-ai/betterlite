use regex::Regex;

use super::idna_label;

const DIGITS: &str = "abcdefghijklmnopqrstuvwxyz0123456789";

pub(super) fn proxy_label(raw: &str, invalid: &Regex) -> Option<String> {
    // ICU rejects some valid A-labels before exposing the Unicode text to our bidi checks.
    let decoded = raw.strip_prefix("xn--").and_then(decode);
    let label = decoded.as_deref().unwrap_or(raw);
    let balinese = ['\u{1b3a}', '\u{1b3c}', '\u{1b42}'];
    if !label.contains(balinese) && !label.contains('\u{1171e}') {
        return idna_label(raw, invalid);
    }
    // The Unicode 15.1 bidi substitute hides non-NFC pairs, so check the original text.
    let pairs = ["\u{1b3a}\u{1b35}", "\u{1b3c}\u{1b35}", "\u{1b42}\u{1b35}"];
    (!pairs.iter().any(|&pair| label.contains(pair))).then_some(())?;
    let joining = label.replace(balinese, "\u{1b00}");
    idna_label(&joining.replace('\u{1171e}', "\u{1b00}"), invalid)?;
    // Unlike the Balinese marks, U+1171E stops joining. Use a nonjoining letter of either direction.
    if label.contains('\u{200c}') {
        ["q", "\u{5d0}"]
            .into_iter()
            .find_map(|letter| idna_label(&joining.replace('\u{1171e}', letter), invalid))?;
    }
    let encoded = punycode(label)?;
    (raw == label || raw == encoded).then_some(encoded)
}

fn decode(input: &str) -> Option<String> {
    let (base, suffix) = input.rsplit_once('-').unwrap_or(("", input));
    let mut points: Vec<_> = base.chars().collect();
    let mut digits = suffix.bytes().peekable();
    let (mut code, mut index, mut bias) = (128_usize, 0_usize, 72_usize);
    while digits.peek().is_some() {
        let start = index;
        let (mut weight, mut step) = (1_usize, 36_usize);
        loop {
            let digit = DIGITS.find(char::from(digits.next()?))?;
            index = index.checked_add(weight.checked_mul(digit)?)?;
            let threshold = step.saturating_sub(bias).clamp(1, 26);
            if digit < threshold {
                break;
            }
            weight = weight.checked_mul(36_usize.checked_sub(threshold)?)?;
            step = step.checked_add(36)?;
        }
        let length = points.len().checked_add(1)?;
        bias = adapt(index.checked_sub(start)?, length, start == 0)?;
        code = code.checked_add(index.div_euclid(length))?;
        let position = index.rem_euclid(length);
        points.insert(position, char::from_u32(u32::try_from(code).ok()?)?);
        index = position.checked_add(1)?;
    }
    Some(points.into_iter().collect())
}

// RFC 3492 encodes insertion distances in code point order, retaining the original marks.
fn punycode(label: &str) -> Option<String> {
    let mut output = String::from("xn--");
    output.extend(label.chars().filter(char::is_ascii));
    let basic = output.len().checked_sub(4)?;
    if basic != 0 {
        output.push('-');
    }
    let mut points: Vec<_> = label.char_indices().collect();
    points.sort_by_key(|&(_, ch)| ch);
    let (mut previous, mut cursor, mut bias) = (128_usize, 0_usize, 72_usize);
    for (index, (offset, ch)) in points.into_iter().skip(basic).enumerate() {
        let length = basic.checked_add(index)?.checked_add(1)?;
        let prefix = label.get(..offset)?;
        let position = prefix.chars().filter(|&value| value <= ch).count();
        let step = usize::try_from(u32::from(ch)).ok()?;
        let distance = step.checked_sub(previous)?.checked_mul(length)?;
        let delta = distance.checked_add(position)?.checked_sub(cursor)?;
        emit(&mut output, delta, bias)?;
        bias = adapt(delta, length, index == 0)?;
        previous = step;
        cursor = position.checked_add(1)?;
    }
    Some(output)
}

fn emit(buf: &mut String, mut value: usize, bias: usize) -> Option<()> {
    let mut weight = 36_usize;
    loop {
        let threshold = weight.saturating_sub(bias).clamp(1, 26);
        let Some(rest) = value.checked_sub(threshold) else {
            buf.push(char::from(*DIGITS.as_bytes().get(value)?));
            return Some(());
        };
        let radix = 36_usize.checked_sub(threshold)?;
        let digit = threshold.checked_add(rest.rem_euclid(radix))?;
        buf.push(char::from(*DIGITS.as_bytes().get(digit)?));
        value = rest.div_euclid(radix);
        weight = weight.checked_add(36)?;
    }
}

fn adapt(delta: usize, length: usize, first: bool) -> Option<usize> {
    let damped = delta.div_euclid(if first { 700 } else { 2 });
    let mut scaled = damped.checked_add(damped.div_euclid(length))?;
    let mut base = 0_usize;
    while scaled > 455 {
        scaled = scaled.div_euclid(35);
        base = base.checked_add(36)?;
    }
    base.checked_add(scaled.checked_mul(36)?.div_euclid(scaled.checked_add(38)?))
}
