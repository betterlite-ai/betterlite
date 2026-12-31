use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Deserializer as JsonReader;
use thiserror::Error;

mod tests;

// B10649's text limits, charged here on the raw JSON before anything decodes a collection
const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 65_536;

#[derive(Debug, Error)]
pub enum CollectionError {
    #[error("{field} exceeds 256 entries or 64 KiB")]
    Oversized { field: &'static str },
}

#[derive(Debug, Clone, Copy)]
pub enum Layout {
    // a completion body whose top level holds the request fields
    Body,
    // the native text call, whose arguments object holds the keyword arguments
    Envelope,
}

// Only an overflow is this scan's error; JSON the scan can't read is the request parser's to name.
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

// the collection being read and what it has used so far
#[derive(Default)]
struct Tally {
    field: &'static str,
    entries: usize,
    bytes: usize,
    overflow: Option<&'static str>,
}

impl Tally {
    fn charge<E: de::Error>(&mut self, entries: usize, bytes: usize) -> Result<(), E> {
        self.entries = self.entries.saturating_add(entries);
        self.bytes = self.bytes.saturating_add(bytes);
        if self.entries <= MAX_ENTRIES && self.bytes <= MAX_BYTES {
            return Ok(());
        }
        self.overflow = Some(self.field);
        Err(E::custom("a text collection passed its limit"))
    }
}

// a scope counts once, and a name, a provider and a header name or value count their decoded bytes
#[derive(Clone, Copy)]
enum Place {
    Body,
    Envelope,
    Names,
    Scopes,
    Scope,
    Headers,
    Text,
    Other,
}

impl Place {
    // what a list's items are read as, and the entries each one charges
    const fn item(self) -> (Self, usize) {
        match self {
            Self::Names => (Self::Text, 1_usize),
            Self::Scopes => (Self::Scope, 1_usize),
            Self::Body
            | Self::Envelope
            | Self::Scope
            | Self::Headers
            | Self::Text
            | Self::Other => (Self::Other, 0_usize),
        }
    }
}

// one JSON value, read where it lies so no list or map is built to count it
struct Scan<'tally>(Place, &'tally mut Tally);

// ast-grep-ignore: no-custom-serde
impl<'de> DeserializeSeed<'de> for Scan<'_> {
    type Value = ();

    // ast-grep-ignore: no-custom-serde
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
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
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        Ok(())
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<(), E> {
        let Self(place, tally) = self;
        if matches!(place, Place::Text) {
            return tally.charge(0, v.len());
        }
        Ok(())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let Self(place, tally) = self;
        let (inner, entry) = place.item();
        while seq.next_element_seed(Scan(inner, &mut *tally))?.is_some() {
            tally.charge(entry, 0)?;
        }
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        let Self(place, tally) = self;
        match place {
            Place::Headers => {
                while map.next_key_seed(Scan(Place::Text, &mut *tally))?.is_some() {
                    map.next_value_seed(Scan(Place::Text, &mut *tally))?;
                }
                Ok(())
            }
            Place::Scopes => {
                tally.charge(1, 0)?;
                fields(&mut map, Place::Scope, tally)
            }
            Place::Body
            | Place::Envelope
            | Place::Names
            | Place::Scope
            | Place::Text
            | Place::Other => fields(&mut map, place, tally),
        }
    }
}

// a request's or a scope's fields, each value read in the place its key gives it
fn fields<'de, A>(map: &mut A, place: Place, tally: &mut Tally) -> Result<(), A::Error>
where
    A: MapAccess<'de>,
{
    let request = matches!(place, Place::Body | Place::Envelope);
    let scope = matches!(place, Place::Scope);
    while let Some(key) = map.next_key::<Key>()? {
        let (field, inner) = match key {
            Key::AdditionalDropParams if request => ("additional_drop_params", Place::Names),
            Key::AllowedOpenaiParams if request => ("allowed_openai_params", Place::Names),
            Key::ProviderSpecificHeader if request => ("provider_specific_header", Place::Scopes),
            Key::Arguments if matches!(place, Place::Envelope) => ("arguments", Place::Body),
            Key::CustomLlmProvider if scope => (tally.field, Place::Text),
            Key::ExtraHeaders if scope => (tally.field, Place::Headers),
            Key::AdditionalDropParams
            | Key::AllowedOpenaiParams
            | Key::ProviderSpecificHeader
            | Key::Arguments
            | Key::CustomLlmProvider
            | Key::ExtraHeaders
            | Key::Other => (tally.field, Place::Other),
        };
        if request {
            (tally.field, tally.entries, tally.bytes) = (field, 0, 0);
        }
        map.next_value_seed(Scan(inner, &mut *tally))?;
    }
    Ok(())
}
