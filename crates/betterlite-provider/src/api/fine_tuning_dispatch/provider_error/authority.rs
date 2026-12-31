use std::borrow::Cow;
use std::iter;

use percent_encoding::percent_decode_str;

use super::mask_location;

pub(super) const DECODE_LIMIT: usize = 4;
const BOUNDARIES: [char; 4] = ['/', '\\', '?', '#'];

// Inspect every layer because decoding a slash in a password can turn it into a path separator.
pub(super) fn layers(value: &str) -> impl Iterator<Item = Cow<'_, str>> {
    let mut passes = 0..DECODE_LIMIT;
    iter::successors(Some(Cow::Borrowed(value)), move |current| {
        passes.next()?;
        let Cow::Owned(decoded) = percent_decode_str(current).decode_utf8_lossy() else {
            return None;
        };
        Some(Cow::Owned(decoded))
    })
}

fn in_authority(prefix: &str) -> bool {
    let normalized = if prefix.contains('\\') {
        Cow::Owned(prefix.replace('\\', "/"))
    } else {
        Cow::Borrowed(prefix)
    };
    let Some((before, authority)) = normalized.rsplit_once("//") else {
        return false;
    };
    // A repeated slash in the path does not start another URL.
    (before.is_empty() || before.ends_with([':', '?', '#', '&', '=', '/']))
        && !authority.contains(['/', '?', '#'])
}

pub(super) fn has_userinfo(value: &str) -> bool {
    if !value.contains('@') {
        return false;
    }
    // Both '&' and '=' are legal in user information, including in a callback's fragment.
    value
        .split_inclusive('@')
        .any(|part| part.strip_suffix('@').is_some_and(in_authority))
        || value.split(['?', '&', '#']).any(|field| {
            mask_location(field) != field
                || field
                    .split_once('=')
                    .is_some_and(|(_, target)| mask_location(target) != target)
        })
}

pub(super) fn safe_assignment(name: &str, value: &str) -> bool {
    layers(value).any(|part| has_userinfo(&part))
        && !layers(name).any(|part| in_authority(&part) || has_userinfo(&part))
}

// A literal ampersand may also belong to a nested password. Look only up to the next literal URL boundary.
fn password_field<'text>(input: &'text str, rest: &str) -> Option<(&'text str, &'text str)> {
    let mut end = input.len().checked_sub(rest.len())?;
    for piece in rest.split('&') {
        end = end.checked_add(piece.len())?;
        // An encoded separator in a later field may still be the end of the user information.
        if layers(piece).any(|part| {
            part.split(BOUNDARIES)
                .next()
                .unwrap_or_default()
                .contains('@')
        }) {
            return input.split_at_checked(end);
        }
        // Only a literal boundary ends the password. A decoded one belongs to it.
        if piece.contains(BOUNDARIES) {
            return None;
        }
        end = end.checked_add(1)?;
    }
    None
}

pub(super) struct QueryFields<'text>(pub(super) Option<&'text str>);

impl<'text> Iterator for QueryFields<'text> {
    type Item = &'text str;

    fn next(&mut self) -> Option<Self::Item> {
        let input = self.0.take()?;
        let Some((first, rest)) = input.split_once('&') else {
            return Some(input);
        };
        // A password's ampersand is only literal in an unencoded URL. An encoded URL ends at its field.
        if in_authority(first)
            && let Some((field, suffix)) = password_field(input, rest)
        {
            self.0 = suffix.strip_prefix('&');
            return Some(field);
        }
        self.0 = Some(rest);
        Some(first)
    }
}
