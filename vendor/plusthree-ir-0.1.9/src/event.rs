//! Event descriptor matching, ported from v6 `matchesEventDescriptor`
//! (`packages/core/src/utils.ts`).

/// Whether `descriptor` is a wildcard: `"*"` or ending in `".*"`. Any other
/// descriptor only matches the event with exactly that name.
pub(crate) fn is_wildcard(descriptor: &str) -> bool {
    descriptor == "*" || descriptor.ends_with(".*")
}

/// v6 `matchesEventDescriptor(eventType, descriptor)`.
pub(crate) fn matches_descriptor(event: &str, descriptor: &str) -> bool {
    if descriptor == event || descriptor == "*" {
        return true;
    }
    if !descriptor.ends_with(".*") {
        return false;
    }
    let mut event_tokens = event.split('.');
    let mut partial = descriptor.split('.').peekable();
    while let Some(token) = partial.next() {
        let event_token = event_tokens.next();
        if token == "*" {
            // An infix `*` never matches (v6 warns about it).
            return partial.peek().is_none();
        }
        if Some(token) != event_token {
            return false;
        }
    }
    true
}

/// The descriptor length v6 sorts wildcards by: JavaScript `String.length`,
/// in UTF-16 code units.
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}
