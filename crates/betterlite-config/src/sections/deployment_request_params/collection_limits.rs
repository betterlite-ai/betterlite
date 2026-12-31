use std::slice::Iter;
use std::str::from_utf8;

use thiserror::Error;

mod tests;

// B10649's text limits, charged here on the raw JSON before anything decodes a collection
const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
// one byte past the longest protected key, so a longer key matches none of them
const KEY_ROOM: usize = 25;

#[derive(Debug, Error)]
pub enum CollectionError {
    #[error("{field} exceeds 256 entries or 64 KiB")]
    Oversized { field: &'static str },
    #[error("provider_specific_header holds a scope that is not an object")]
    Positional,
}

#[derive(Debug, Clone, Copy)]
pub enum Layout {
    Body,
    Envelope,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Collection {
    Drops,
    Allowed,
    Scopes,
}

impl Collection {
    const fn name(self) -> &'static str {
        match self {
            Self::Drops => "additional_drop_params",
            Self::Allowed => "allowed_openai_params",
            Self::Scopes => "provider_specific_header",
        }
    }
}

#[derive(Debug, Default)]
struct Tally {
    drops: (usize, usize),
    allowed: (usize, usize),
    scopes: (usize, usize),
}

impl Tally {
    const fn charge(&mut self, of: Collection, add: (usize, usize)) -> Scanned<()> {
        let used = match of {
            Collection::Drops => &mut self.drops,
            Collection::Allowed => &mut self.allowed,
            Collection::Scopes => &mut self.scopes,
        };
        *used = (used.0.saturating_add(add.0), used.1.saturating_add(add.1));
        if used.0 <= MAX_ENTRIES && used.1 <= MAX_BYTES {
            return Ok(());
        }
        Err(CollectionError::Oversized { field: of.name() })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Request,
    Envelope,
    Names(Collection),
    Name(Collection),
    Scopes,
    ScopeItem,
    Scope,
    Headers,
    Text,
    Skip,
}

impl Place {
    fn field(self, key: &[u8]) -> Self {
        let name = from_utf8(key).unwrap_or_default();
        match self {
            Self::Request => match name {
                "additional_drop_params" => Self::Names(Collection::Drops),
                "allowed_openai_params" => Self::Names(Collection::Allowed),
                "provider_specific_header" => Self::Scopes,
                _ => Self::Skip,
            },
            Self::Envelope if name == "arguments" => Self::Request,
            Self::Scope => match name {
                "custom_llm_provider" => Self::Text,
                "extra_headers" => Self::Headers,
                _ => Self::Skip,
            },
            Self::Headers => Self::Text,
            Self::Envelope
            | Self::Names(_)
            | Self::Name(_)
            | Self::Scopes
            | Self::ScopeItem
            | Self::Text
            | Self::Skip => Self::Skip,
        }
    }
}

// an open list or object: where its items or keys resolve, whether it is an object, and the value it awaits
struct Frame(Place, bool, Option<Place>);

type Scanned<T> = Result<T, CollectionError>;

struct Scan<'json> {
    bytes: Iter<'json, u8>,
    tally: Tally,
}

// Each string is charged while it is read, so a decoder that fails later has only read charged bytes.
pub fn check_collections(json: &[u8], layout: Layout) -> Scanned<()> {
    let root = match layout {
        Layout::Body => Place::Request,
        Layout::Envelope => Place::Envelope,
    };
    let mut scan = Scan {
        bytes: json.iter(),
        tally: Tally::default(),
    };
    let mut frames = vec![Frame(Place::Skip, false, Some(root))];
    while let Some(&byte) = scan.bytes.next()
        && let Some(frame) = frames.last_mut()
    {
        let opened = match (byte, frame.2) {
            (b' ' | b'\t' | b'\n' | b'\r' | b':', _) => None,
            (b',', _) => {
                frame.2 = (!frame.1).then_some(frame.0);
                None
            }
            (b'}' | b']', _) => {
                frames.pop();
                None
            }
            (_, Some(place)) => {
                frame.2 = None;
                scan.value(byte, place)?
            }
            (b'"', None) => {
                let header = (frame.0 == Place::Headers).then_some(Collection::Scopes);
                let key = scan.string(header, KEY_ROOM)?;
                frame.2 = Some(frame.0.field(&key));
                None
            }
            (_, None) => None,
        };
        if let Some(inner) = opened {
            frames.push(inner);
        }
    }
    Ok(())
}

impl Scan<'_> {
    fn value(&mut self, byte: u8, place: Place) -> Scanned<Option<Frame>> {
        let counted = match (place, byte) {
            (Place::Request | Place::Envelope | Place::Headers, b'{') => {
                return Ok(Some(Frame(place, true, None)));
            }
            // serde reads a positional call as its arguments and then its settings
            (Place::Envelope, b'[') => {
                return Ok(Some(Frame(Place::Skip, false, Some(Place::Request))));
            }
            (Place::Names(field), b'[') => {
                return Ok(Some(Frame(
                    Place::Name(field),
                    false,
                    Some(Place::Name(field)),
                )));
            }
            (Place::Scopes, b'[') => {
                return Ok(Some(Frame(Place::ScopeItem, false, Some(Place::ScopeItem))));
            }
            (Place::Scopes | Place::ScopeItem, b'{') => {
                self.tally.charge(Collection::Scopes, (1, 0))?;
                return Ok(Some(Frame(Place::Scope, true, None)));
            }
            // a derived ProviderHeader decodes from a list too, so a list or a provider string here is one
            (Place::ScopeItem, b'[' | b'"') => return Err(CollectionError::Positional),
            (Place::ScopeItem, _) => self
                .tally
                .charge(Collection::Scopes, (1, 0))
                .map(|()| None)?,
            (Place::Name(field), _) => self.tally.charge(field, (1, 0)).map(|()| Some(field))?,
            (Place::Text, _) => Some(Collection::Scopes),
            (
                Place::Request
                | Place::Envelope
                | Place::Names(_)
                | Place::Scopes
                | Place::Scope
                | Place::Headers
                | Place::Skip,
                _,
            ) => None,
        };
        match byte {
            b'"' => self.string(counted, 0).map(|_text| None),
            b'{' | b'[' => self.skip().map(|()| None),
            _ => Ok(None),
        }
    }

    // reads past the closing quote, charging each decoded byte, and keeps at most room bytes for a key
    fn string(&mut self, counted: Option<Collection>, room: usize) -> Scanned<Vec<u8>> {
        let mut kept = Vec::new();
        while let Some(&byte) = self.bytes.next() {
            let (width, decoded) = match byte {
                b'"' => return Ok(kept),
                b'\\' => self.escape(),
                _ => (1, byte),
            };
            if let Some(field) = counted {
                self.tally.charge(field, (0, width))?;
            }
            if kept.len() < room {
                kept.push(decoded);
            }
        }
        Ok(kept)
    }

    // the UTF-8 width an escape decodes to, a surrogate half being two of its pair's four, and its ASCII byte
    fn escape(&mut self) -> (usize, u8) {
        let Some(&kind) = self.bytes.next() else {
            return (0, 0);
        };
        if kind != b'u' {
            // only these decode to themselves, and no protected key holds a control character
            let decoded = Some(kind).filter(|&short| matches!(short, b'"' | b'\\' | b'/'));
            return (1, decoded.unwrap_or(0));
        }
        let code = self.bytes.by_ref().take(4).fold(0_u32, |sum, &digit| {
            let value = char::from(digit).to_digit(16).unwrap_or(0);
            sum.saturating_mul(16).saturating_add(value)
        });
        let width = match code {
            0..=0x7f => 1,
            0x80..=0x7ff | 0xd800..=0xdfff => 2,
            _ => 3,
        };
        let ascii = u8::try_from(code).ok().filter(u8::is_ascii);
        (width, ascii.unwrap_or(0))
    }

    fn skip(&mut self) -> Scanned<()> {
        let mut depth = 1_usize;
        while depth > 0
            && let Some(&byte) = self.bytes.next()
        {
            match byte {
                b'"' => drop(self.string(None, 0)?),
                b'{' | b'[' => depth = depth.saturating_add(1),
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        Ok(())
    }
}
