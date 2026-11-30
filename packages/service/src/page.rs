//! The one page envelope for cursor-paged reads.

use serde::{Deserialize, Serialize};

/// One page of a cursor-paged read: this page's entries, the cursor to pass to
/// the following read, and whether the sequence is finished.
///
/// Every paged read in the substrate uses this envelope: `OwnedTail`
/// returns `Page<Vec<u8>>` (a `u64` offset cursor), and `structfs-state`
/// pages pinned snapshots with `Page<Node>` and change streams with
/// `Page<Change, Token>`. Only the cursor type `C` varies.
///
/// # Wire form
///
/// A map with exactly these keys, whatever the codec:
///
/// ```json
/// {"items": [ ... ], "next": <cursor>, "done": false}
/// ```
///
/// `next` is the cursor to read from next. It may advance even when `items`
/// is empty (a page can skip entries the reader cannot see, as state's change
/// pages skip commits outside a handle's view), and it equals the request
/// cursor only when the page consumed nothing; `done` is `true` once no
/// further entries will ever follow `next`. A type that needs page-level
/// metadata wraps the page and flattens it, keeping these three keys at the
/// top level (state's snapshot page adds a `token` key this way).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct Page<T, C = u64> {
    /// The entries on this page, in cursor order.
    pub items: Vec<T>,
    /// The cursor to pass to the next read.
    pub next: C,
    /// No further entries will ever follow `next`.
    pub done: bool,
}

impl<T, C> Page<T, C> {
    /// A page of `items` whose successor starts at `next`.
    pub fn new(items: Vec<T>, next: C, done: bool) -> Self {
        Self { items, next, done }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_form_has_exactly_items_next_done() {
        let page = Page::new(vec![1u8, 2], 7u64, true);
        let json = serde_json::to_value(&page).unwrap();
        assert_eq!(
            json,
            serde_json::json!({"items": [1, 2], "next": 7, "done": true})
        );
        let back: Page<u8> = serde_json::from_value(json).unwrap();
        assert_eq!(back, page);
    }
}
