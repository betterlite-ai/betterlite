use super::codecs::Mode;
mod wide;
use wide::{Sci35, overflow_bias};
struct OverflowDelta {
    residue: u128,
    bias: u32,
}
enum DeltaValue {
    Exact(u128),
    Overflow(Box<OverflowDelta>),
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
    assemble(base, decoder.insertions, || {})
}
pub(crate) fn assemble<F>(
    base: Vec<char>,
    insertions: Vec<(usize, char)>,
    mut on_step: F,
) -> Option<String>
where
    F: FnMut(),
{
    if insertions.is_empty() {
        return Some(base.into_iter().collect());
    }
    let length = base.len().checked_add(insertions.len())?;
    let mut slots = vec![None; length];
    let mut free: Vec<_> = (0..=length).map(|end| end & end.wrapping_neg()).collect();
    for (rank, codepoint) in insertions.into_iter().rev() {
        let slot = take_slot(&mut free, rank, &mut on_step)?;
        *slots.get_mut(slot)? = Some(codepoint);
    }
    let mut basic = base.into_iter();
    slots
        .into_iter()
        .map(|slot| slot.or_else(|| basic.next()))
        .collect()
}
fn take_slot<F>(free: &mut [usize], mut rank: usize, on_step: &mut F) -> Option<usize>
where
    F: FnMut(),
{
    let mut prefix = 0_usize;
    let mut step = 1_usize.checked_shl(free.len().checked_ilog2()?)?;
    while step > 0_usize {
        on_step();
        let end = prefix.checked_add(step)?;
        if let Some(count) = free.get_mut(end) {
            if let Some(remaining) = rank.checked_sub(*count) {
                prefix = end;
                rank = remaining;
            } else {
                *count = count.checked_sub(1_usize)?;
            }
        }
        step = step.div_euclid(2_usize);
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
    base.iter()
        .map(|&byte| match (mode, byte.is_ascii()) {
            (Mode::Replace, false) => Some(char::REPLACEMENT_CHARACTER),
            (Mode::Strict, false) => None,
            (Mode::Replace | Mode::Strict, true) => Some(char::from(byte)),
        })
        .collect()
}
impl PunycodeDecoder {
    fn run(&mut self, extended: &[u8], base_len: usize) -> Option<()> {
        while self.ext_position < extended.len() {
            let start = self.ext_position;
            let length = base_len
                .checked_add(self.insertions.len())?
                .checked_add(1_usize)?;
            let modulus = u128::try_from(length).ok()?;
            let Some((next, delta)) = decode_generalized(extended, start, self.bias_value, modulus)
            else {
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
        let insert_at = exact_total.map_or(overflow_modulo, |total| total.rem_euclid(modulus));
        let codepoint = match exact_total {
            Some(total) => self.advance_codepoint(total, modulus)?,
            None => self.recover_codepoint()?,
        };
        let index = usize::try_from(insert_at).ok()?;
        self.insertions.push((index, codepoint));
        self.previous_pos = Some(insert_at);
        self.bias_value = match delta {
            DeltaValue::Exact(value) => adapt(value, start == 0_usize, modulus),
            DeltaValue::Overflow(overflow) => overflow.bias,
        };
        self.ext_position = next;
        Some(())
    }
    fn advance_codepoint(&mut self, total: u128, modulus: u128) -> Option<char> {
        let Some(updated) = self.codepoint.checked_add(total.div_euclid(modulus)) else {
            return self.recover_codepoint();
        };
        // Python retains surrogate values in the running delta even when Rust cannot emit them.
        if (0xd800_u128..=0xdfff_u128).contains(&updated) {
            self.codepoint = updated;
            return self.mode.invalid();
        }
        let Some(ch) = u32::try_from(updated).ok().and_then(char::from_u32) else {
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
            let exact = previous.map_or(Some(exact_value), |prior| {
                prior
                    .checked_add(1_u128)
                    .and_then(|shifted| shifted.checked_add(exact_value))
            });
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
fn decode_generalized(
    extended: &[u8],
    start: usize,
    bias: u32,
    modulus: u128,
) -> Option<(usize, DeltaValue)> {
    let (mut result, mut weight, mut result_mod) = (Some(0_u128), Some(1_u128), 0_u128);
    let (mut weight_mod, mut step, mut position) = (1_u128.rem_euclid(modulus), 0_u32, start);
    let (mut result_sci, mut weight_sci) = (Sci35::ZERO, Sci35::ONE);
    loop {
        let raw = *extended.get(position)?;
        position = position.saturating_add(1_usize);
        let digit = punycode_digit(raw)?;
        let cutoff = 36_u32
            .saturating_mul(step.saturating_add(1_u32))
            .saturating_sub(bias)
            .clamp(1_u32, 26_u32);
        let term_mod = u128::from(digit)
            .wrapping_mul(weight_mod)
            .rem_euclid(modulus);
        result_mod = result_mod.wrapping_add(term_mod).rem_euclid(modulus);
        result_sci = result_sci.plus(weight_sci.mul_small(u128::from(digit)));
        result = add_term(result, weight, u128::from(digit));
        if digit < cutoff {
            let delta = match result {
                Some(value) => DeltaValue::Exact(value),
                None => DeltaValue::Overflow(Box::new(OverflowDelta {
                    residue: result_mod,
                    bias: overflow_bias(extended, start..position, bias, modulus, result_sci),
                })),
            };
            return Some((position, delta));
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
        (Some(_), None) | (None, Some(_)) | (None, None) => None,
    }
}
fn punycode_digit(byte: u8) -> Option<u32> {
    match byte {
        b'A'..=b'Z' | b'a'..=b'z' => Some(u32::from(byte.to_ascii_uppercase().checked_sub(b'A')?)),
        b'0'..=b'9' => u32::from(byte.checked_sub(b'0')?).checked_add(26_u32),
        _ => None,
    }
}
fn adapt(delta: u128, first: bool, numchars: u128) -> u32 {
    let divisor = if first { 700_u128 } else { 2_u128 };
    let mut scaled = delta.div_euclid(divisor);
    scaled = scaled.wrapping_add(scaled.div_euclid(numchars));
    let mut divisions = 0_u32;
    while scaled.checked_sub(456_u128).is_some() {
        scaled = scaled.div_euclid(35_u128);
        divisions = divisions.saturating_add(36_u32);
    }
    let tail = scaled
        .wrapping_mul(36_u128)
        .div_euclid(scaled.saturating_add(38_u128));
    divisions.saturating_add(u32::try_from(tail).unwrap_or_default())
}
