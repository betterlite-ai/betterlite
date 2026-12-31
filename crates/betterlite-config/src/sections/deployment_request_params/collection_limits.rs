use std::fmt;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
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
    let mut overflow = None;
    let fields = Fields {
        layout,
        overflow: &mut overflow,
    };
    let scanned = fields.deserialize(&mut JsonReader::from_slice(json));
    match (overflow, scanned) {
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
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum ScopeKey {
    CustomLlmProvider,
    ExtraHeaders,
    #[serde(other)]
    Other,
}

// the request object; a collection key's value is counted where it lies, so no list or map is built
struct Fields<'slot> {
    layout: Layout,
    overflow: &'slot mut Option<&'static str>,
}

// ast-grep-ignore: no-custom-serde
impl<'de> DeserializeSeed<'de> for Fields<'_> {
    type Value = ();

    // ast-grep-ignore: no-custom-serde
    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_map(self)
    }
}

// ast-grep-ignore: no-custom-serde
impl<'de> Visitor<'de> for Fields<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON object")
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        while let Some(key) = map.next_key::<Key>()? {
            let (field, place) = match key {
                Key::AdditionalDropParams => ("additional_drop_params", Place::Names),
                Key::AllowedOpenaiParams => ("allowed_openai_params", Place::Names),
                Key::ProviderSpecificHeader => ("provider_specific_header", Place::Scopes),
                Key::Arguments if matches!(self.layout, Layout::Envelope) => {
                    let overflow = &mut *self.overflow;
                    let layout = Layout::Body;
                    map.next_value_seed(Fields { layout, overflow })?;
                    continue;
                }
                Key::Arguments | Key::Other => {
                    map.next_value::<IgnoredAny>()?;
                    continue;
                }
            };
            let mut tally = Tally::default();
            let scanned = map.next_value_seed(Collection {
                place,
                tally: &mut tally,
            });
            if tally.over {
                *self.overflow = Some(field);
            }
            scanned?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Tally {
    entries: usize,
    bytes: usize,
    over: bool,
}

impl Tally {
    fn charge<E>(&mut self, entries: usize, bytes: usize) -> Result<(), E>
    where
        E: de::Error,
    {
        self.entries = self.entries.saturating_add(entries);
        self.bytes = self.bytes.saturating_add(bytes);
        self.over = self.entries > MAX_ENTRIES || self.bytes > MAX_BYTES;
        if self.over {
            return Err(E::custom("a text collection passed its limit"));
        }
        Ok(())
    }
}

// a scope counts once, and a name, a provider and a header name or value count their decoded bytes
#[derive(Clone, Copy)]
enum Place {
    Names,
    Scopes,
    Scope,
    Headers,
    Text,
    Other,
}

struct Collection<'tally> {
    place: Place,
    tally: &'tally mut Tally,
}

// ast-grep-ignore: no-custom-serde
impl<'de> DeserializeSeed<'de> for Collection<'_> {
    type Value = ();

    // ast-grep-ignore: no-custom-serde
    fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
    where
        D: Deserializer<'de>,
    {
        deserializer.deserialize_any(self)
    }
}

// ast-grep-ignore: no-custom-serde
impl<'de> Visitor<'de> for Collection<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<(), E>
    where
        E: de::Error,
    {
        Ok(())
    }

    fn visit_i64<E>(self, _: i64) -> Result<(), E>
    where
        E: de::Error,
    {
        Ok(())
    }

    fn visit_u64<E>(self, _: u64) -> Result<(), E>
    where
        E: de::Error,
    {
        Ok(())
    }

    fn visit_f64<E>(self, _: f64) -> Result<(), E>
    where
        E: de::Error,
    {
        Ok(())
    }

    fn visit_unit<E>(self) -> Result<(), E>
    where
        E: de::Error,
    {
        Ok(())
    }

    fn visit_str<E>(self, v: &str) -> Result<(), E>
    where
        E: de::Error,
    {
        match self.place {
            Place::Text => self.tally.charge(0, v.len()),
            Place::Names | Place::Scopes | Place::Scope | Place::Headers | Place::Other => Ok(()),
        }
    }

    fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
    where
        A: SeqAccess<'de>,
    {
        let (place, entry) = match self.place {
            Place::Names => (Place::Text, 1_usize),
            Place::Scopes => (Place::Scope, 1_usize),
            Place::Scope | Place::Headers | Place::Text | Place::Other => (Place::Other, 0_usize),
        };
        let tally = self.tally;
        while seq
            .next_element_seed(Collection {
                place,
                tally: &mut *tally,
            })?
            .is_some()
        {
            tally.charge(entry, 0)?;
        }
        Ok(())
    }

    fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
    where
        A: MapAccess<'de>,
    {
        let tally = self.tally;
        match self.place {
            Place::Scopes => {
                tally.charge(1, 0)?;
                scope_fields(&mut map, tally)
            }
            Place::Scope => scope_fields(&mut map, tally),
            Place::Headers => {
                while map
                    .next_key_seed(Collection {
                        place: Place::Text,
                        tally: &mut *tally,
                    })?
                    .is_some()
                {
                    map.next_value_seed(Collection {
                        place: Place::Text,
                        tally: &mut *tally,
                    })?;
                }
                Ok(())
            }
            Place::Names | Place::Text | Place::Other => {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(())
            }
        }
    }
}

fn scope_fields<'de, A>(map: &mut A, tally: &mut Tally) -> Result<(), A::Error>
where
    A: MapAccess<'de>,
{
    while let Some(key) = map.next_key::<ScopeKey>()? {
        let place = match key {
            ScopeKey::CustomLlmProvider => Place::Text,
            ScopeKey::ExtraHeaders => Place::Headers,
            ScopeKey::Other => Place::Other,
        };
        map.next_value_seed(Collection {
            place,
            tally: &mut *tally,
        })?;
    }
    Ok(())
}
