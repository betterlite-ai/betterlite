use super::codecs::Mode;
mod wide;
use wide::Sci35;
struct OverflowDelta {
    residue: u128,
    magnitude: Sci35,
}
enum DeltaValue {
    Exact(u128),
    Overflow(Box<OverflowDelta>),
}
enum NumberResult {
    Complete { next: usize, delta: DeltaValue },
    Truncated,
    Malformed,
}
struct PunycodeDecoder {
    insertions: Vec<(usize, char)>,
    mode: Mode,
    bias_value: u32,
    ext_position: usize,
    previous_pos: Option<u128>,
    codepoint: u128,
}
pub(super) fn decode_punycode_text(body: &[u8], mode: Mode) -> Option<String> {
    let (base_bytes, extended) = punycode_parts(body);
    let base = decode_punycode_base(base_bytes, mode)?;
    let mut decoder = PunycodeDecoder {
        insertions: Vec::new(),
        mode,
        bias_value: 72_u32,
        ext_position: 0_usize,
        previous_pos: None,
        codepoint: 0x80_u128,
    };
    decoder.run(extended, base.len())?;
    assemble(base, decoder.insertions)
}

fn assemble(base: Vec<char>, insertions: Vec<(usize, char)>) -> Option<String> {
    if insertions.is_empty() {
        return Some(base.into_iter().collect());
    }
    let length = base.len().checked_add(insertions.len())?;
    let mut slots = vec![None; length];
    // With every slot free, each one-based Fenwick count equals its interval width.
    let mut free: Vec<_> = (0..=length).map(|end| end & end.wrapping_neg()).collect();
    // Undoing later insertions makes the original index a rank among the remaining slots.
    for (rank, codepoint) in insertions.into_iter().rev() {
        let slot = take_slot(&mut free, rank)?;
        *slots.get_mut(slot)? = Some(codepoint);
    }
    let mut basic = base.into_iter();
    slots
        .into_iter()
        .map(|slot| slot.or_else(|| basic.next()))
        .collect()
}

fn take_slot(free: &mut [usize], mut rank: usize) -> Option<usize> {
    let mut prefix = 0_usize;
    let mut step = 1_usize.checked_shl(free.len().checked_ilog2()?)?;
    while step > 0_usize {
        let end = prefix.checked_add(step)?;
        if let Some(count) = free.get_mut(end) {
            if let Some(remaining) = rank.checked_sub(*count) {
                prefix = end;
                rank = remaining;
            } else {
                // Only intervals containing the selected slot need their count decremented.
                *count = count.checked_sub(1_usize)?;
            }
        }
        step >>= 1_u32;
    }
    Some(prefix)
}

fn punycode_parts(body: &[u8]) -> (&[u8], &[u8]) {
    let Some(split) = body.iter().rposition(|&byte| byte == b'-') else {
        return (&[], body);
    };
    let base = body.get(..split).unwrap_or_default();
    let extended = body
        .get(split.saturating_add(1_usize)..)
        .unwrap_or_default();
    (base, extended)
}
fn decode_punycode_base(base: &[u8], mode: Mode) -> Option<Vec<char>> {
    let mut chars = Vec::with_capacity(base.len());
    for &byte in base {
        if byte.is_ascii() {
            chars.push(char::from(byte));
            continue;
        }
        match mode {
            Mode::Strict => return None,
            Mode::Replace => chars.push(char::REPLACEMENT_CHARACTER),
        }
    }
    Some(chars)
}
impl PunycodeDecoder {
    fn run(&mut self, extended: &[u8], base_len: usize) -> Option<()> {
        while self.ext_position < extended.len() {
            let start = self.ext_position;
            let length = base_len
                .checked_add(self.insertions.len())?
                .checked_add(1_usize)?;
            let modulus = u128::try_from(length).ok()?;
            let outcome = decode_generalized(extended, start, self.bias_value, modulus);
            let NumberResult::Complete { next, delta } = outcome else {
                return match self.mode {
                    Mode::Replace => Some(()),
                    Mode::Strict => None,
                };
            };
            self.apply(start, next, delta, modulus)?;
        }
        Some(())
    }
    fn apply(&mut self, start: usize, next: usize, delta: DeltaValue, modulus: u128) -> Option<()> {
        let (exact_total, overflow_modulo) = total_position(self.previous_pos, &delta, modulus);
        let insert_at = match exact_total {
            Some(total) => total.rem_euclid(modulus),
            None => overflow_modulo,
        };
        let codepoint = match exact_total {
            Some(total) => self.advance_codepoint(total, modulus)?,
            None => self.recover_codepoint()?,
        };
        let index = usize::try_from(insert_at).ok()?;
        self.insertions.push((index, codepoint));
        self.previous_pos = Some(insert_at);
        self.bias_value = match delta {
            DeltaValue::Exact(value) => adapt(value, start == 0_usize, modulus),
            DeltaValue::Overflow(overflow) => {
                overflow.magnitude.adapt_bias(start == 0_usize, modulus)
            }
        };
        self.ext_position = next;
        Some(())
    }
    fn advance_codepoint(&mut self, total: u128, modulus: u128) -> Option<char> {
        let increment = total.div_euclid(modulus);
        let Some(updated) = self.codepoint.checked_add(increment) else {
            return self.recover_codepoint();
        };
        if updated > 0x10FFFF_u128 {
            return self.recover_codepoint();
        }
        let Some(code) = u32::try_from(updated).ok() else {
            return self.recover_codepoint();
        };
        let Some(ch) = char::from_u32(code) else {
            return self.recover_codepoint();
        };
        self.codepoint = updated;
        Some(ch)
    }
    const fn recover_codepoint(&mut self) -> Option<char> {
        match self.mode {
            Mode::Replace => {
                self.codepoint = 0x3F_u128;
                Some('?')
            }
            Mode::Strict => None,
        }
    }
}
fn total_position(
    previous: Option<u128>,
    delta: &DeltaValue,
    modulus: u128,
) -> (Option<u128>, u128) {
    let offset = previous.map_or(0_u128, |value| value.saturating_add(1_u128));
    match delta {
        DeltaValue::Exact(value) => {
            let exact_value = *value;
            let exact = match previous {
                None => Some(exact_value),
                Some(prior) => prior
                    .checked_add(1_u128)
                    .and_then(|shifted| shifted.checked_add(exact_value)),
            };
            let residue = offset
                .wrapping_add(exact_value.rem_euclid(modulus))
                .rem_euclid(modulus);
            (exact, residue)
        }
        DeltaValue::Overflow(overflow) => (
            None,
            offset.wrapping_add(overflow.residue).rem_euclid(modulus),
        ),
    }
}
fn decode_generalized(extended: &[u8], start: usize, bias: u32, modulus: u128) -> NumberResult {
    let mut result = Some(0_u128);
    let mut weight = Some(1_u128);
    let mut result_sci = Sci35::ZERO;
    let mut weight_sci = Sci35::ONE;
    let mut result_mod = 0_u128;
    let mut weight_mod = 1_u128.rem_euclid(modulus);
    let mut step = 0_u32;
    let mut position = start;
    loop {
        let Some(&raw) = extended.get(position) else {
            return NumberResult::Truncated;
        };
        position = position.saturating_add(1_usize);
        let Some(digit) = punycode_digit(raw) else {
            return NumberResult::Malformed;
        };
        let cutoff = 36_u32
            .saturating_mul(step.saturating_add(1_u32))
            .saturating_sub(bias)
            .clamp(1_u32, 26_u32);
        let amount = u128::from(digit);
        let term_mod = amount.wrapping_mul(weight_mod).rem_euclid(modulus);
        result_mod = result_mod.wrapping_add(term_mod).rem_euclid(modulus);
        result_sci = result_sci.plus(weight_sci.mul_small(amount));
        result = add_term(result, weight, amount);
        if digit < cutoff {
            return complete_delta(result, result_mod, result_sci, position);
        }
        let multiplier = u128::from(36_u32.saturating_sub(cutoff));
        weight_mod = weight_mod.wrapping_mul(multiplier).rem_euclid(modulus);
        weight = weight.and_then(|value| value.checked_mul(multiplier));
        weight_sci = weight_sci.mul_small(multiplier);
        step = step.saturating_add(1_u32);
    }
}
fn add_term(result: Option<u128>, weight: Option<u128>, amount: u128) -> Option<u128> {
    match (result, weight) {
        (Some(left), Some(right)) => amount
            .checked_mul(right)
            .and_then(|term| left.checked_add(term)),
        (Some(left), None) if amount == 0_u128 => Some(left),
        (Some(_left), None) | (None, _right) => None,
    }
}
fn complete_delta(
    result: Option<u128>,
    residue: u128,
    magnitude: Sci35,
    next: usize,
) -> NumberResult {
    let delta = match result {
        Some(value) => DeltaValue::Exact(value),
        None => DeltaValue::Overflow(Box::new(OverflowDelta { residue, magnitude })),
    };
    NumberResult::Complete { next, delta }
}
fn punycode_digit(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' | b'a'..=b'z' => {
            let upper = byte.to_ascii_uppercase();
            let offset = upper.checked_sub(b'A')?;
            Some(u32::from(offset))
        }
        b'0'..=b'9' => {
            let offset = byte.checked_sub(b'0')?;
            u32::from(offset).checked_add(26_u32)
        }
        _ => None,
    }
}
fn adapt(delta: u128, first: bool, numchars: u128) -> u32 {
    let mut scaled = if first {
        delta.div_euclid(700_u128)
    } else {
        delta.div_euclid(2_u128)
    };
    scaled = scaled.wrapping_add(scaled.div_euclid(numchars));
    let mut divisions = 0_u32;
    while scaled.checked_sub(456_u128).is_some() {
        scaled = scaled.div_euclid(35_u128);
        divisions = divisions.saturating_add(36_u32);
    }
    let numerator = scaled.wrapping_mul(36_u128);
    let denominator = scaled.saturating_add(38_u128);
    let tail = numerator.div_euclid(denominator);
    let rounded = u32::try_from(tail).unwrap_or_default();
    divisions.saturating_add(rounded)
}
