//! Names-only discovery as an ordinary read-address projection.
use crate::{Error, Path, PathComponent, Reader, Record, Value, Writer};

/// One page of child names, as returned by [`Reader::read_children_page`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChildPage {
    /// The names on this page, in provider order.
    pub names: Vec<String>,
    /// Cursor for the next page, or `None` when this page is the last.
    pub next: Option<usize>,
}

impl ChildPage {
    /// Build a page. `next` must be `None` on the final page and must be
    /// strictly greater than the requesting offset otherwise.
    pub fn new(names: Vec<String>, next: Option<usize>) -> Self {
        Self { names, next }
    }
}

/// Child names of a parsed value: the address of each map key (its
/// [`PathComponent::encode`] spelling), or indices for arrays.
pub(crate) fn names_of_value(value: &Value) -> Vec<String> {
    match value {
        Value::Map(map) => map
            .keys()
            .map(|key| PathComponent::encode(key).into_string())
            .collect(),
        Value::Array(arr) => (0..arr.len()).map(|i| i.to_string()).collect(),
        _ => Vec::new(),
    }
}

/// The one check every `read_children_page` makes before anything else: a
/// zero limit is malformed whatever the store holds (`InvalidArgument`).
pub(crate) fn check_page_limit(limit: usize) -> Result<(), Error> {
    if limit == 0 {
        return Err(Error::invalid_argument("child page limit must be positive"));
    }
    Ok(())
}

/// The bounds of the page at `offset`/`limit` over `len` names: the end
/// index and the next cursor. An offset past the end of the current listing
/// is a `Conflict` (the listing may have shrunk since the cursor was issued);
/// an offset exactly at the end is an empty final page.
pub(crate) fn page_bounds(
    offset: usize,
    limit: usize,
    len: usize,
) -> Result<(usize, Option<usize>), Error> {
    check_page_limit(limit)?;
    if offset > len {
        return Err(Error::conflict(format!(
            "child cursor {offset} is past the end of {len} names"
        )));
    }
    let end = offset.saturating_add(limit).min(len);
    Ok((end, (end < len).then_some(end)))
}

/// Slice one page out of a fully materialized name list, validating the
/// cursor arguments the way every `read_children_page` implementation must.
pub(crate) fn page_names(
    names: Vec<String>,
    offset: usize,
    limit: usize,
) -> Result<ChildPage, Error> {
    let (end, next) = page_bounds(offset, limit, names.len())?;
    Ok(ChildPage::new(
        names.into_iter().take(end).skip(offset).collect(),
        next,
    ))
}

/// A read-only projection of [`Reader::read_children_page`] onto ordinary
/// reads, for adapters that only forward `read`.
///
/// # Addresses
///
/// `{offset}/{limit}/{target}` reads one page of `target`'s child names as
/// `{names: [...], next: integer|null}`, and every path beneath it navigates
/// that page (`.../names`, `.../names/0`, `.../next`), so the projection is
/// read-consistent. The three components are:
///
/// - `offset`, `limit`: canonical decimals (`10`, not `010`; see
///   [`PathComponent::id_of`]); `limit` must be positive.
/// - `target`: the target path as **one** component,
///   [`PathComponent::encode`] of its string form, so the page's own fields
///   can never be mistaken for more of the target. A single-component target
///   is its own spelling (`0/10/users`); `a/b` is spelled
///   `PathComponent::encode("a/b")`, and the root is `PathComponent::encode("")`.
///   [`ChildNames::address`] builds the address.
///
/// Anything else (fewer than three components, a non-canonical number, a
/// `_N_` component that spells no path, a spelling of a non-normalized path
/// such as `a//b`) is `InvalidArgument`. An absent target reads `None`; leaves
/// and empty containers read an empty page. Array names are indices. Offsets
/// are provider cursors, not snapshots: callers needing stable replay must
/// enumerate an immutable/versioned store.
///
/// This forwards `Reader::read_children_page`, never `read` directly. Ordinary
/// async and service read adapters preserve the projection without a new verb.
/// Large providers must override paging: the default reader fallback enumerates
/// all names, bounding the response but not the provider's temporary memory.
///
/// ```rust
/// use structfs_core_store::{path, ChildNames, MemoryStore, Reader, Record, Value, Writer};
///
/// let mut data = MemoryStore::new();
/// data.write(&path!("a/b/x"), Record::parsed(Value::from(1i64))).unwrap();
/// let mut names = ChildNames::new(data, 100, 4096).unwrap();
///
/// let page = ChildNames::<MemoryStore>::address(0, 10, &path!("a/b"));
/// let first = page.join(&path!("names/0"));
/// assert_eq!(names.read(&first).unwrap().unwrap().as_value(), Some(&Value::from("x")));
/// ```
pub struct ChildNames<S> {
    inner: S,
    max_names: usize,
    max_name_bytes: usize,
}

impl<S> ChildNames<S> {
    /// Wrap `inner`; both limits must be positive.
    pub fn new(inner: S, max_names: usize, max_name_bytes: usize) -> Result<Self, Error> {
        if max_names == 0 || max_name_bytes == 0 {
            return Err(Error::invalid_argument(
                "child page limits must be positive",
            ));
        }
        Ok(Self {
            inner,
            max_names,
            max_name_bytes,
        })
    }

    /// The address of the page of `target`'s names at `offset`/`limit`:
    /// `{offset}/{limit}/{PathComponent::encode(target)}`.
    pub fn address(offset: usize, limit: usize, target: &Path) -> Path {
        Path::from(PathComponent::from(offset))
            .child(limit)
            .child(PathComponent::encode(&target.to_string()))
    }

    /// Unwrap, returning the inner store.
    pub fn into_inner(self) -> S {
        self.inner
    }
}

/// The `(offset, limit, target, rest)` a ChildNames read addresses.
fn parse_address(from: &Path) -> Result<(usize, usize, Path, Path), Error> {
    if from.len() < 3 {
        return Err(Error::invalid_argument(
            "expected {offset}/{limit}/{target}, the target spelled as one component",
        ));
    }
    let number = |at: usize, what: &str| {
        PathComponent::index_of(&from[at]).ok_or_else(|| {
            Error::invalid_argument(format!(
                "invalid child page {what} '{}' (a canonical decimal)",
                &from[at]
            ))
        })
    };
    let offset = number(0, "offset")?;
    let limit = number(1, "limit")?;
    let spelled = &from[2];
    let target = PathComponent::key_of(spelled)
        .and_then(|key| {
            let target = Path::parse(&key).ok()?;
            (target.to_string() == key).then_some(target)
        })
        .ok_or_else(|| {
            Error::invalid_argument(format!(
                "'{spelled}' is not the PathComponent::encode spelling of a normalized path"
            ))
        })?;
    Ok((offset, limit, target, from.slice(3, from.len())))
}

impl<S: Reader> Reader for ChildNames<S> {
    fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
        let (offset, limit, target, rest) = parse_address(from)?;
        check_page_limit(limit)?;
        if limit > self.max_names {
            return Err(Error::resource_limit("child page item limit"));
        }
        let Some(page) = self.inner.read_children_page(&target, offset, limit)? else {
            return Ok(None);
        };
        if page.names.len() > limit
            || page
                .names
                .iter()
                .try_fold(0usize, |n, s| n.checked_add(s.len()))
                .is_none_or(|n| n > self.max_name_bytes)
        {
            return Err(Error::resource_limit(
                "child page exceeds configured limits",
            ));
        }
        if page.next.is_some_and(|n| n <= offset) {
            return Err(Error::conflict(
                "child cursor failed to advance: the listing changed, or the provider \
                 violated the paging contract",
            ));
        }
        let next = page
            .next
            .map(|n| i64::try_from(n).map(Value::Integer))
            .transpose()
            .map_err(|_| Error::resource_limit("child cursor exceeds wire range"))?
            .unwrap_or(Value::Null);
        let page = Value::Map(
            [
                (
                    "names".into(),
                    Value::Array(page.names.into_iter().map(Value::String).collect()),
                ),
                ("next".into(), next),
            ]
            .into(),
        );
        Ok(page.get(&rest).cloned().map(Record::parsed))
    }
}

impl<S: Send + Sync> Writer for ChildNames<S> {
    fn write(&mut self, _: &Path, _: Record) -> Result<Path, Error> {
        Err(Error::permission_denied(
            "child-name projection is read-only",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{path, MemoryStore};

    #[test]
    fn page_names_validates_cursor_arguments() {
        let names = || vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert!(matches!(
            page_names(names(), 0, 0),
            Err(Error::InvalidArgument { .. })
        ));
        // Past the end of the current listing: state-dependent.
        assert!(matches!(
            page_names(names(), 4, 1),
            Err(Error::Conflict { .. })
        ));
        // An offset exactly at the end is an empty final page, not an error.
        assert_eq!(
            page_names(names(), 3, 1).unwrap(),
            ChildPage::new(vec![], None)
        );
        assert_eq!(
            page_names(names(), 1, 1).unwrap(),
            ChildPage::new(vec!["b".to_string()], Some(2))
        );
        assert_eq!(
            page_names(names(), 0, 10).unwrap(),
            ChildPage::new(names(), None)
        );
        assert_eq!(
            page_names(names(), 1, usize::MAX).unwrap(),
            ChildPage::new(vec!["b".to_string(), "c".to_string()], None)
        );
    }

    #[test]
    fn child_names_rejects_malformed_addresses_as_invalid_argument() {
        let mut projection = ChildNames::new(MemoryStore::new(), 10, 100).unwrap();
        let encoded_root = PathComponent::encode("").into_string();
        for bad in [
            "only_one".to_string(),
            "0/2".to_string(),
            "x/2/target".to_string(),
            "00/2/target".to_string(),
            "0/010/target".to_string(),
            "0/0/target".to_string(),
            // `_N_plain` spells no key.
            "0/2/_N_plain".to_string(),
            // A spelling of a non-normalized path would be a second address.
            format!("0/2/{}", PathComponent::encode("a//b")),
            format!("0/2/{}", PathComponent::encode("/a")),
        ] {
            assert!(
                matches!(
                    projection.read(&Path::parse(&bad).unwrap()),
                    Err(Error::InvalidArgument { .. })
                ),
                "{bad}"
            );
        }
        assert!(projection
            .read(&Path::parse(&format!("0/2/{encoded_root}")).unwrap())
            .unwrap()
            .is_none());
        assert!(matches!(
            ChildNames::new(MemoryStore::new(), 0, 1),
            Err(Error::InvalidArgument { .. })
        ));
        assert!(matches!(
            projection.write(&path!("0/2/x"), Record::parsed(Value::Null)),
            Err(Error::PermissionDenied { .. })
        ));
    }

    fn sample() -> ChildNames<MemoryStore> {
        let mut data = MemoryStore::new();
        for p in ["names/a", "names/b", "names/c", "a/b/x", "a/b/y", "leaf"] {
            data.write(&Path::parse(p).unwrap(), Record::parsed(Value::from(1i64)))
                .unwrap();
        }
        data.write(
            &path!("list"),
            Record::parsed(Value::Array(vec![Value::Null, Value::from(2i64)])),
        )
        .unwrap();
        ChildNames::new(data, 10, 1000).unwrap()
    }

    fn read(projection: &mut ChildNames<MemoryStore>, at: &Path) -> Option<Value> {
        projection
            .read(at)
            .unwrap()
            .map(|r| r.as_value().unwrap().clone())
    }

    #[test]
    fn page_fields_are_navigable_and_never_part_of_the_target() {
        let mut projection = sample();
        // A target literally named `names`: the page of its children...
        let page = ChildNames::<MemoryStore>::address(0, 2, &path!("names"));
        assert_eq!(page, path!("0/2/names"));
        assert_eq!(
            read(&mut projection, &page),
            Some(Value::Map(
                [
                    (
                        "names".to_string(),
                        Value::Array(vec![Value::from("a"), Value::from("b")])
                    ),
                    ("next".to_string(), Value::Integer(2)),
                ]
                .into()
            ))
        );
        // ...and the page's own fields beneath it, not `names/names`.
        assert_eq!(
            read(&mut projection, &page.join(&path!("names/1"))),
            Some(Value::from("b"))
        );
        assert_eq!(
            read(&mut projection, &page.join(&path!("next"))),
            Some(Value::Integer(2))
        );
        assert_eq!(read(&mut projection, &page.join(&path!("missing"))), None);
        // A multi-segment target is one spelled component.
        let deep = ChildNames::<MemoryStore>::address(1, 5, &path!("a/b"));
        assert_eq!(
            read(&mut projection, &deep.join(&path!("names"))),
            Some(Value::Array(vec![Value::from("y")]))
        );
        assert_eq!(
            read(&mut projection, &deep.join(&path!("next"))),
            Some(Value::Null)
        );
        // Leaves page empty; arrays page indices; the root has its spelling.
        let leaf = ChildNames::<MemoryStore>::address(0, 2, &path!("leaf"));
        assert_eq!(
            read(&mut projection, &leaf.join(&path!("names"))),
            Some(Value::Array(vec![]))
        );
        let list = ChildNames::<MemoryStore>::address(0, 2, &path!("list"));
        assert_eq!(
            read(&mut projection, &list.join(&path!("names"))),
            Some(Value::Array(vec![Value::from("0"), Value::from("1")]))
        );
        let root = ChildNames::<MemoryStore>::address(0, 10, &path!(""));
        assert_eq!(
            read(&mut projection, &root.join(&path!("names"))),
            Some(Value::Array(
                ["a", "leaf", "list", "names"]
                    .into_iter()
                    .map(Value::from)
                    .collect()
            ))
        );
    }

    #[test]
    fn pages_are_read_consistent() {
        let mut projection = sample();
        for (offset, limit, target) in [
            (0, 2, path!("names")),
            (2, 2, path!("names")),
            (0, 10, path!("a/b")),
            (0, 10, path!("")),
            (0, 1, path!("leaf")),
        ] {
            let page = ChildNames::<MemoryStore>::address(offset, limit, &target);
            crate::conformance::check_read_consistency(&mut projection, &page, 4);
        }
    }

    #[test]
    fn numeric_targets_and_cursors_past_the_end() {
        let mut data = MemoryStore::new();
        for p in ["0/1", "0/2"] {
            data.write(&Path::parse(p).unwrap(), Record::parsed(Value::from(1i64)))
                .unwrap();
        }
        let mut projection = ChildNames::new(data, 10, 1000).unwrap();
        // `0/5/0/names` is target `0`'s page field, never target `0/names`.
        assert_eq!(
            read(&mut projection, &path!("0/5/0/names")),
            Some(Value::Array(vec![Value::from("1"), Value::from("2")]))
        );
        // Target `0/1` is one spelled component: a leaf, an empty page.
        let deep = ChildNames::<MemoryStore>::address(0, 5, &path!("0/1"));
        assert_eq!(
            read(&mut projection, &deep.join(&path!("names"))),
            Some(Value::Array(vec![]))
        );
        assert!(matches!(
            projection.read(&path!("9/5/0")),
            Err(Error::Conflict { .. })
        ));
        for at in [
            ChildNames::<MemoryStore>::address(0, 1, &path!("0")),
            ChildNames::<MemoryStore>::address(1, 1, &path!("0")),
            ChildNames::<MemoryStore>::address(0, 5, &path!("")),
        ] {
            crate::conformance::check_read_consistency(&mut projection, &at, 4);
        }
    }

    #[test]
    fn a_cursor_that_does_not_advance_is_a_conflict() {
        struct Stuck;
        impl Reader for Stuck {
            fn read(&mut self, _: &Path) -> Result<Option<Record>, Error> {
                Ok(None)
            }
            fn read_children_page(
                &mut self,
                _: &Path,
                offset: usize,
                _: usize,
            ) -> Result<Option<ChildPage>, Error> {
                Ok(Some(ChildPage::new(vec!["x".into()], Some(offset))))
            }
        }
        let mut projection = ChildNames::new(Stuck, 10, 100).unwrap();
        assert!(matches!(
            projection.read(&path!("3/1/t")),
            Err(Error::Conflict { .. })
        ));
    }
}
