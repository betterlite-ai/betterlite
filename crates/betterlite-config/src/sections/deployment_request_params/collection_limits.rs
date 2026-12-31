use std::slice::Iter;
use std::str::from_utf8;

use thiserror::Error;

mod tests;

// B10649's text limits, charged here on the raw JSON before anything decodes a collection
const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 64 * 1024;
// the longest protected key, so a key kept one byte past it matches none of them
const KEY_BYTES: usize = 24;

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

// the entries and bytes each collection has used over the whole request, repeated keys included
#[derive(Debug, Default)]
struct Tally {
    drops: (usize, usize),
    allowed: (usize, usize),
    scopes: (usize, usize),
}

impl Tally {
    fn charge(&mut self, of: Collection, add: (usize, usize)) -> Result<(), CollectionError> {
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

// a name or a scope is one entry, and a name, provider or header counts its decoded bytes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Request,
    Envelope,
    Names(Collection),
    Name(Collection),
    Scopes,
    Scope,
    Headers,
    Text,
    Skip,
}

impl Place {
    fn field(self, key: &[u8]) -> Self {
        match (self, from_utf8(key).unwrap_or_default()) {
            (Self::Request, "additional_drop_params") => Self::Names(Collection::Drops),
            (Self::Request, "allowed_openai_params") => Self::Names(Collection::Allowed),
            (Self::Request, "provider_specific_header") => Self::Scopes,
            (Self::Envelope, "arguments") => Self::Request,
            (Self::Scope, "custom_llm_provider") => Self::Text,
            (Self::Scope, "extra_headers") => Self::Headers,
            (Self::Headers, _) => Self::Text,
            _ => Self::Skip,
        }
    }
}

// an open list or object: where its items or keys resolve, whether it is an object, and the value it awaits
struct Frame(Place, bool, Option<Place>);

struct Scan<'json> {
    bytes: Iter<'json, u8>,
    tally: Tally,
}

// Each string is charged while it is read, so a decoder that fails later has only read charged bytes.
pub fn check_collections(json: &[u8], layout: Layout) -> Result<(), CollectionError> {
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
                let key = scan.string((frame.0 == Place::Headers).then_some(Collection::Scopes))?;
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
    // a value starting with byte, and the frame it opens when a protected value sits inside it
    fn value(&mut self, byte: u8, place: Place) -> Result<Option<Frame>, CollectionError> {
        let entry = match (byte, place) {
            (_, Place::Name(field)) => Some(field),
            (_, Place::Scope) | (b'{', Place::Scopes) => Some(Collection::Scopes),
            _ => None,
        };
        if let Some(field) = entry {
            self.tally.charge(field, (1, 0))?;
        }
        let (inner, object) = match (byte, place) {
            (b'{', Place::Request | Place::Envelope | Place::Scope | Place::Headers) => {
                (place, true)
            }
            (b'{', Place::Scopes) => (Place::Scope, true),
            (b'[', Place::Names(field)) => (Place::Name(field), false),
            (b'[', Place::Scopes) => (Place::Scope, false),
            (b'"', Place::Name(field)) => return self.string(Some(field)).map(|_key| None),
            (b'"', Place::Text) => return self.string(Some(Collection::Scopes)).map(|_key| None),
            (b'"', _) => return self.string(None).map(|_key| None),
            (b'{' | b'[', _) => return self.skip().map(|()| None),
            _ => return Ok(None),
        };
        Ok(Some(Frame(inner, object, (!object).then_some(inner))))
    }

    // reads past the closing quote, charging each decoded byte, and keeps the start of the text for a key
    fn string(&mut self, counted: Option<Collection>) -> Result<Vec<u8>, CollectionError> {
        let mut key = Vec::new();
        while let Some(&byte) = self.bytes.next() {
            let (width, decoded) = match byte {
                b'"' => return Ok(key),
                b'\\' => self.escape(),
                _ => (1, byte),
            };
            if let Some(field) = counted {
                self.tally.charge(field, (0, width))?;
            }
            if key.len() <= KEY_BYTES {
                key.push(decoded);
            }
        }
        Ok(key)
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

    // a container no protected value sits in, walked to its end by depth alone
    fn skip(&mut self) -> Result<(), CollectionError> {
        let mut depth = 1_usize;
        while depth > 0
            && let Some(&byte) = self.bytes.next()
        {
            match byte {
                b'"' => drop(self.string(None)?),
                b'{' | b'[' => depth = depth.saturating_add(1),
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        Ok(())
    }
}
