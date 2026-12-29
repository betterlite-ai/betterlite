use regex::Regex;

use super::idna_label;

pub(super) fn proxy_label(label: &str, invalid: &Regex) -> Option<String> {
    let marks = ['\u{1b3a}', '\u{1b3c}', '\u{1b42}', '\u{1171e}'];
    if !label.contains(marks) {
        return idna_label(label, invalid);
    }
    // These Unicode 15.1 nonspacing marks became L. Check NFC pairs before substituting a stable NSM.
    let pairs = ["\u{1b3a}\u{1b35}", "\u{1b3c}\u{1b35}", "\u{1b42}\u{1b35}"];
    if pairs.iter().any(|&pair| label.contains(pair)) {
        return None;
    }
    idna_label(&label.replace(marks, "\u{1b00}"), invalid)?;
    punycode(label)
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
        let damped = delta.div_euclid(if index == 0 { 700 } else { 2 });
        let scaled = damped.checked_add(damped.div_euclid(length))?;
        bias = encode_delta(&mut output, delta, bias, scaled)?;
        previous = step;
        cursor = position.checked_add(1)?;
    }
    Some(output)
}

fn encode_delta(
    output: &mut String,
    delta: usize,
    bias: usize,
    mut scaled: usize,
) -> Option<usize> {
    let digits = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut value = delta;
    let mut weight = 36_usize;
    loop {
        let threshold = weight.saturating_sub(bias).clamp(1, 26);
        let Some(rest) = value.checked_sub(threshold) else {
            output.push(char::from(*digits.get(value)?));
            break;
        };
        let radix = 36_usize.checked_sub(threshold)?;
        let digit = threshold.checked_add(rest.rem_euclid(radix))?;
        output.push(char::from(*digits.get(digit)?));
        value = rest.div_euclid(radix);
        weight = weight.checked_add(36)?;
    }
    let mut base = 0_usize;
    while scaled > 455 {
        scaled = scaled.div_euclid(35);
        base = base.checked_add(36)?;
    }
    base.checked_add(scaled.checked_mul(36)?.div_euclid(scaled.checked_add(38)?))
}
