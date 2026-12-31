use std::fmt;
use std::str::Bytes;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Deserializer as JsonReader;
use serde_json::value::RawValue;
use thiserror::Error;

mod tests;

// B10649's text limits, charged here on the raw JSON before anything decodes a collection
const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 65_536;
const DROPS: &str = "additional_drop_params";
const ALLOWED: &str = "allowed_openai_params";
const SCOPES: &str = "provider_specific_header";

#[derive(Debug, Error)]
pub enum CollectionError {
    #[error("{field} exceeds 256 entries or 64 KiB")]
    Oversized { field: &'static str },
}

// a completion body holds the request fields at its top level, the native text call in its arguments
#[derive(Debug, Clone, Copy)]
pub enum Layout {
    Body,
    Envelope,
}

// Unrelated values are skipped without recursion, so a scan error is a syntax error the typed decoders stop at too.
pub fn check_collections(json: &[u8], layout: Layout) -> Result<(), CollectionError> {
    let place = match layout {
        Layout::Body => Place::Body,
        Layout::Envelope => Place::Envelope,
    };
    let mut tally = Tally::default();
    let scanned = Scan(place, &mut tally).deserialize(&mut JsonReader::from_slice(json));
    match (tally.overflow, scanned) {
        (Some(field), _) => Err(CollectionError::Oversized { field }),
        (None, Ok(()) | Err(_)) => Ok(()),
    }
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Key {
    AdditionalDropParams,
    AllowedOpenaiParams,
    ProviderSpecificHeader,
    Arguments,
    CustomLlmProvider,
    ExtraHeaders,
    #[serde(other)]
    Other,
}

// the entries and bytes each collection has used over the whole request, repeated keys included
#[derive(Default)]
struct Tally {
    field: &'static str,
    drops: (usize, usize),
    allowed: (usize, usize),
    scopes: (usize, usize),
    overflow: Option<&'static str>,
}

impl Tally {
    fn charge<E: de::Error>(&mut self, entries: usize, bytes: usize) -> Result<(), E> {
        let used = match self.field {
            DROPS => &mut self.drops,
            ALLOWED => &mut self.allowed,
            _ => &mut self.scopes,
        };
        *used = (used.0.saturating_add(entries), used.1.saturating_add(bytes));
        if used.0 <= MAX_ENTRIES && used.1 <= MAX_BYTES {
            return Ok(());
        }
        self.overflow = Some(self.field);
        Err(E::custom("a text collection passed its limit"))
    }
}

// a list item counts as an entry before it is read, and a name, provider or header counts its decoded bytes
#[derive(Clone, Copy)]
enum Place {
    Body,
    Envelope,
    Names,
    Scopes,
    Name,
    Scope,
    Headers,
    Text,
    Skip,
}

impl Place {
    const fn item(self) -> Self {
        match self {
            Self::Names => Self::Name,
            Self::Scopes => Self::Scope,
            Self::Body
            | Self::Envelope
            | Self::Name
            | Self::Scope
            | Self::Headers
            | Self::Text
            | Self::Skip => Self::Skip,
        }
    }
}

struct Scan<'tally>(Place, &'tally mut Tally);

// ast-grep-ignore: no-custom-serde
impl<'de> DeserializeSeed<'de> for Scan<'_> {
    type Value = ();

    // ast-grep-ignore: no-custom-serde
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        let Self(place, tally) = self;
        if matches!(place, Place::Skip) {
            return IgnoredAny::deserialize(deserializer).map(|IgnoredAny| ());
        }
        tally.charge::<D::Error>(usize::from(matches!(place, Place::Name | Place::Scope)), 0)?;
        if matches!(place, Place::Name | Place::Text) {
            // the borrowed raw text keeps serde_json from decoding an escaped string into its buffer
            let raw = <&RawValue>::deserialize(deserializer)?;
            return tally.charge(0, raw.get().strip_prefix('"').map_or(0, decoded_len));
        }
        deserializer.deserialize_any(Scan(place, tally))
    }
}

// ast-grep-ignore: no-custom-serde
impl<'de> Visitor<'de> for Scan<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }
    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        Ok(())
    }
    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        Ok(())
    }
    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        Ok(())
    }
    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        Ok(())
    }
    fn visit_str<E: de::Error>(self, _: &str) -> Result<(), E> {
        Ok(())
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let item = self.0.item();
        while seq.next_element_seed(Scan(item, &mut *self.1))?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Self(place, tally) = self;
        if matches!(place, Place::Headers) {
            while map.next_key_seed(Scan(Place::Text, &mut *tally))?.is_some() {
                map.next_value_seed(Scan(Place::Text, &mut *tally))?;
            }
            return Ok(());
        }
        // one scope given alone is still one entry
        let alone = matches!(place, Place::Scopes);
        tally.charge::<A::Error>(usize::from(alone), 0)?;
        fields(map, if alone { Place::Scope } else { place }, tally)
    }
}

// a request's or a scope's fields, each value read in the place its key gives it
fn fields<'de, A: MapAccess<'de>>(mut map: A, at: Place, sum: &mut Tally) -> Result<(), A::Error> {
    while let Some(key) = map.next_key::<Key>()? {
        let (field, inner) = match (key, at) {
            (Key::AdditionalDropParams, Place::Body | Place::Envelope) => (DROPS, Place::Names),
            (Key::AllowedOpenaiParams, Place::Body | Place::Envelope) => (ALLOWED, Place::Names),
            (Key::ProviderSpecificHeader, Place::Body | Place::Envelope) => (SCOPES, Place::Scopes),
            (Key::Arguments, Place::Envelope) => (sum.field, Place::Body),
            (Key::CustomLlmProvider, Place::Scope) => (sum.field, Place::Text),
            (Key::ExtraHeaders, Place::Scope) => (sum.field, Place::Headers),
            _ => (sum.field, Place::Skip),
        };
        sum.field = field;
        map.next_value_seed(Scan(inner, &mut *sum))?;
    }
    Ok(())
}

// the UTF-8 bytes serde_json decodes from a raw JSON string, its two quotes left out
fn decoded_len(raw: &str) -> usize {
    let mut bytes = raw.bytes();
    let mut length = 0_usize;
    while let Some(byte) = bytes.next() {
        let width = match byte {
            b'\\' => escaped(&mut bytes),
            b'"' => 0,
            _ => 1,
        };
        length = length.saturating_add(width);
    }
    length
}

fn escaped(bytes: &mut Bytes<'_>) -> usize {
    if bytes.next() != Some(b'u') {
        return 1;
    }
    let code = bytes.by_ref().take(4).fold(0_u32, |sum, digit| {
        let value = char::from(digit).to_digit(16).unwrap_or(0);
        sum.saturating_mul(16).saturating_add(value)
    });
    // each half of a surrogate pair is two of the four bytes its character decodes to
    match code {
        0..=0x7f => 1,
        0x80..=0x7ff | 0xd800..=0xdfff => 2,
        _ => 3,
    }
}
