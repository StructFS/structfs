//! The Value type - a tree-shaped data structure.
//!
//! This is the "struct" in StructFS. It's a dynamically-typed tree that can
//! represent any structured data: JSON, MessagePack, CBOR, protobuf (with schema), etc.

use std::collections::BTreeMap;

use crate::{Error, Path, PathComponent};

/// A tree-shaped value that can be read from or written to a Store.
///
/// This is the universal data representation in StructFS. It maps directly
/// to JSON, MessagePack, CBOR, etc., but is encoding-agnostic.
///
/// # Design Notes
///
/// - Uses `BTreeMap` for deterministic UTF-8 key ordering
/// - Includes `Bytes` for binary data (unlike JSON, but like CBOR/MessagePack)
/// - Integers cover the union of i64 and u64; signedness is not semantic
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub enum Value {
    /// A present null value. Distinct from "path doesn't exist".
    #[default]
    Null,
    /// Boolean value.
    Bool(bool),
    /// Signed 64-bit integer.
    Integer(i64),
    /// Nonnegative integer storage; normalized values use this only above i64::MAX.
    Unsigned(u64),
    /// 64-bit floating point.
    Float(f64),
    /// UTF-8 string.
    String(String),
    /// Binary data (for formats that support it: CBOR, MessagePack, etc.)
    Bytes(Vec<u8>),
    /// Ordered sequence of values.
    Array(Vec<Value>),
    /// Key-value map with string keys (the "struct" part).
    Map(BTreeMap<String, Value>),
}

impl Value {
    /// Normalize signedness and NaNs recursively. Ordinary `PartialEq` is unchanged.
    pub fn normalize(&mut self) {
        match self {
            Self::Unsigned(n) if *n <= i64::MAX as u64 => *self = Self::Integer(*n as i64),
            Self::Float(f) if f.is_nan() => *f = f64::from_bits(0x7ff8_0000_0000_0000),
            Self::Array(a) => a.iter_mut().for_each(Self::normalize),
            Self::Map(m) => m.values_mut().for_each(Self::normalize),
            _ => {}
        }
    }

    /// Equality defined by StructFS Value v1, including NaN equality and signed zero.
    pub fn semantic_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Integer(a), Self::Unsigned(b)) | (Self::Unsigned(b), Self::Integer(a)) => {
                *a >= 0 && *a as u64 == *b
            }
            (Self::Float(a), Self::Float(b)) => {
                (a.is_nan() && b.is_nan()) || a.to_bits() == b.to_bits()
            }
            (Self::Array(a), Self::Array(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.semantic_eq(b))
            }
            (Self::Map(a), Self::Map(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|((k, a), (l, b))| k == l && a.semantic_eq(b))
            }
            _ => self == other,
        }
    }

    /// Create a null value.
    pub fn null() -> Self {
        Value::Null
    }

    /// Create an empty map.
    pub fn map() -> Self {
        Value::Map(BTreeMap::new())
    }

    /// Create an empty array.
    pub fn array() -> Self {
        Value::Array(Vec::new())
    }

    /// Check if this value is null.
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// Check if this value is a map (struct).
    pub fn is_map(&self) -> bool {
        matches!(self, Value::Map(_))
    }

    /// Check if this value is an array.
    pub fn is_array(&self) -> bool {
        matches!(self, Value::Array(_))
    }

    /// Get a reference to a nested value by path.
    ///
    /// Returns `None` if the path doesn't exist or can't be navigated
    /// (e.g., trying to index into a string).
    ///
    /// Map keys are addressed the way stores address them: key `k` by the
    /// component [`PathComponent::encode(k)`](PathComponent::encode), and by
    /// nothing else (see [`PathComponent::key_of`]). So a key that is not a
    /// valid component (`my-key`, `read env/HOME`) is reachable through its
    /// Namecode spelling, and no key has two addresses. Array element `i` is
    /// addressed by its canonical decimal form only (`1`, never `01`; the
    /// rule of [`PathComponent::id_of`]). Every `Value` path method
    /// ([`get_mut`](Self::get_mut), [`set`](Self::set),
    /// [`remove`](Self::remove)) resolves keys and indices the same way.
    ///
    /// This is the helper for lens stores that build a node and then serve
    /// every path beneath it: `node.get(&rest).cloned()` answers
    /// `read(p/rest)` consistently with `read(p)`, which is what
    /// [`conformance::check_read_consistency`](crate::conformance::check_read_consistency)
    /// certifies.
    ///
    /// ```
    /// use structfs_core_store::{path, PathComponent, Path, Value};
    ///
    /// let node = Value::Map([("my-key".to_string(), Value::from(1i64))].into());
    /// let spelled = Path::parse(PathComponent::encode("my-key").as_str()).unwrap();
    /// assert_eq!(node.get(&spelled), Some(&Value::from(1i64)));
    /// assert_eq!(node.get(&path!("missing")), None);
    /// ```
    pub fn get(&self, path: &Path) -> Option<&Value> {
        let mut current = self;
        for component in path.iter() {
            current = match current {
                Value::Map(map) => map.get(PathComponent::key_of(component)?.as_ref())?,
                Value::Array(arr) => arr.get(PathComponent::index_of(component)?)?,
                _ => return None,
            };
        }
        Some(current)
    }

    /// Read `rest` beneath an id-keyed collection's listing, for a first
    /// component that is not an id.
    ///
    /// One rule for every collection a lens store serves (`handles`,
    /// `outstanding`, ...): the empty path reads the listing itself; a first
    /// component that names a listing key (`items`, `type`, resolved with
    /// [`PathComponent::key_of`] like [`get`](Self::get)) navigates the
    /// listing; any other first component is a malformed id, and the error
    /// `invalid` builds from it is returned. (A well-formed id that names
    /// nothing reads as absent; callers answer those before calling this.)
    ///
    /// ```
    /// use structfs_core_store::{path, Error, Value};
    ///
    /// let listing = Value::Map([("items".to_string(), Value::Array(vec![Value::from(1i64)]))].into());
    /// let invalid = |id: &str| Error::invalid_argument(format!("invalid id '{id}'"));
    /// assert_eq!(listing.clone().read_listing(&path!("items/0"), invalid).unwrap(), Some(Value::from(1i64)));
    /// assert_eq!(listing.clone().read_listing(&path!("items/9"), invalid).unwrap(), None);
    /// assert!(listing.read_listing(&path!("abc"), invalid).is_err());
    /// ```
    pub fn read_listing(
        self,
        rest: &Path,
        invalid: impl FnOnce(&str) -> Error,
    ) -> Result<Option<Value>, Error> {
        if let Some(first) = rest.iter().next() {
            let known = match &self {
                Value::Map(map) => {
                    PathComponent::key_of(first).is_some_and(|key| map.contains_key(key.as_ref()))
                }
                _ => false,
            };
            if !known {
                return Err(invalid(first));
            }
        }
        Ok(self.get(rest).cloned())
    }

    /// Get a mutable reference to a nested value by path.
    pub fn get_mut(&mut self, path: &Path) -> Option<&mut Value> {
        let mut current = self;
        for component in path.iter() {
            current = match current {
                Value::Map(map) => map.get_mut(PathComponent::key_of(component)?.as_ref())?,
                Value::Array(arr) => arr.get_mut(PathComponent::index_of(component)?)?,
                _ => return None,
            };
        }
        Some(current)
    }

    /// Set a value at a path, creating intermediate maps as needed.
    ///
    /// Setting index `len` of an array appends; any other index must name an
    /// existing element.
    ///
    /// # Errors
    ///
    /// - [`Error::InvalidArgument`] if a component spells a map key with a
    ///   `_N_` form that is not any key's [`PathComponent::encode`] spelling
    ///   (no state could make that path valid).
    /// - [`Error::Conflict`] if the path does not fit the value's current
    ///   shape: it traverses a non-container (setting `foo/bar` when `foo` is
    ///   a string), or names an array element that is not a canonical index
    ///   (`01`, `x`) or lies beyond the end.
    pub fn set(&mut self, path: &Path, value: Value) -> Result<(), Error> {
        let Some((last, parents)) = path_split_last(path) else {
            *self = value;
            return Ok(());
        };

        let mut current = self;
        for component in parents.iter() {
            current = match current {
                Value::Map(map) => map
                    .entry(map_key(component)?)
                    .or_insert_with(|| Value::Map(BTreeMap::new())),
                Value::Array(arr) => {
                    let index = array_index(component, arr.len())?;
                    let len = arr.len();
                    arr.get_mut(index)
                        .ok_or_else(|| out_of_bounds(index, len))?
                }
                _ => {
                    return Err(Error::conflict(format!(
                        "cannot navigate through non-container at '{component}'"
                    )))
                }
            };
        }

        match current {
            Value::Map(map) => {
                map.insert(map_key(last)?, value);
            }
            Value::Array(arr) => {
                let index = array_index(last, arr.len())?;
                if index < arr.len() {
                    arr[index] = value;
                } else if index == arr.len() {
                    arr.push(value);
                } else {
                    return Err(out_of_bounds(index, arr.len()));
                }
            }
            _ => {
                return Err(Error::conflict(format!(
                    "cannot set child '{last}' on non-container value"
                )))
            }
        }
        Ok(())
    }

    /// Remove a value at a path, returning it if it existed.
    ///
    /// Array elements keep their addresses: only the **last** element of an
    /// array can be removed, because removing any other would shift every
    /// later element onto a neighbour's index (after deleting `items/0`,
    /// `items/0` would read the old `items/1`). To drop an inner element,
    /// rewrite the whole array.
    ///
    /// # Errors
    ///
    /// [`Error::Conflict`] if the final component names an array element
    /// other than the last.
    pub fn remove(&mut self, path: &Path) -> Result<Option<Value>, Error> {
        let Some((last, parent_path)) = path_split_last(path) else {
            let old = std::mem::replace(self, Value::Null);
            return Ok(Some(old));
        };

        let Some(parent) = self.get_mut(&parent_path) else {
            return Ok(None);
        };

        match parent {
            Value::Map(map) => Ok(PathComponent::key_of(last).and_then(|k| map.remove(k.as_ref()))),
            Value::Array(arr) => match PathComponent::index_of(last) {
                Some(index) if index + 1 == arr.len() => Ok(arr.pop()),
                Some(index) if index < arr.len() => Err(Error::conflict(format!(
                    "cannot delete element {index} of an array of {}: later elements \
                     would change address; write the whole array without it instead",
                    arr.len()
                ))),
                _ => Ok(None),
            },
            _ => Ok(None),
        }
    }
}

/// `path` split into its last component and the parent path, or `None` for
/// the root.
fn path_split_last(path: &Path) -> Option<(&str, Path)> {
    let n = path.len().checked_sub(1)?;
    Some((&path[n], path.slice(0, n)))
}

/// The array index `component` addresses, for a write: only a canonical
/// decimal index (see [`PathComponent::id_of`]) addresses an element.
fn array_index(component: &str, len: usize) -> Result<usize, Error> {
    PathComponent::index_of(component).ok_or_else(|| {
        Error::conflict(format!(
            "'{component}' is not an index of an array of {len} (indices are \
             canonical decimals: `1`, not `01`)"
        ))
    })
}

fn out_of_bounds(index: usize, len: usize) -> Error {
    Error::conflict(format!(
        "array index {index} out of bounds for an array of {len}"
    ))
}

/// The map key `component` addresses, for a write: a `_N_` spelling that is
/// not any key's encoding is an [`Error::InvalidArgument`].
fn map_key(component: &str) -> Result<String, Error> {
    PathComponent::key_of(component)
        .map(|key| key.into_owned())
        .ok_or_else(|| {
            Error::invalid_argument(format!(
                "'{component}' is not the PathComponent::encode spelling of any key"
            ))
        })
}

// Conversion from common types

impl From<bool> for Value {
    fn from(v: bool) -> Self {
        Value::Bool(v)
    }
}

impl From<i64> for Value {
    fn from(v: i64) -> Self {
        Value::Integer(v)
    }
}

impl From<i32> for Value {
    fn from(v: i32) -> Self {
        Value::Integer(v as i64)
    }
}

impl From<f64> for Value {
    fn from(v: f64) -> Self {
        Value::Float(if v.is_nan() {
            f64::from_bits(0x7ff8_0000_0000_0000)
        } else {
            v
        })
    }
}

impl From<u64> for Value {
    fn from(v: u64) -> Self {
        if v <= i64::MAX as u64 {
            Self::Integer(v as i64)
        } else {
            Self::Unsigned(v)
        }
    }
}

impl From<String> for Value {
    fn from(v: String) -> Self {
        Value::String(v)
    }
}

impl From<&str> for Value {
    fn from(v: &str) -> Self {
        Value::String(v.to_string())
    }
}

impl From<Vec<u8>> for Value {
    fn from(v: Vec<u8>) -> Self {
        Value::Bytes(v)
    }
}

impl<T: Into<Value>> From<Vec<T>> for Value {
    fn from(v: Vec<T>) -> Self {
        Value::Array(v.into_iter().map(Into::into).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path;

    fn invalid(id: &str) -> Error {
        Error::invalid_argument(format!("invalid id '{id}'"))
    }

    #[test]
    fn read_listing_navigates_listing_keys_and_refuses_other_names() {
        let listing = Value::Map(
            [
                (
                    "items".to_string(),
                    Value::Array(vec![Value::from("a"), Value::from("b")]),
                ),
                ("my-key".to_string(), Value::from(7i64)),
            ]
            .into(),
        );
        assert_eq!(
            listing.clone().read_listing(&path!(""), invalid).unwrap(),
            Some(listing.clone())
        );
        assert_eq!(
            listing
                .clone()
                .read_listing(&path!("items/1"), invalid)
                .unwrap(),
            Some(Value::from("b"))
        );
        // A known key whose navigation misses reads as absent.
        assert_eq!(
            listing
                .clone()
                .read_listing(&path!("items/5"), invalid)
                .unwrap(),
            None
        );
        // Keys resolve through key_of, like `get`: the encoded spelling is
        // the key's one address.
        let spelled = Path::parse(PathComponent::encode("my-key").as_str()).unwrap();
        assert_eq!(
            listing.clone().read_listing(&spelled, invalid).unwrap(),
            Some(Value::from(7i64))
        );
        let error = listing
            .clone()
            .read_listing(&path!("abc"), invalid)
            .unwrap_err();
        assert!(matches!(error, Error::InvalidArgument { .. }));
        assert!(error.to_string().contains("invalid id 'abc'"), "{error}");
        // A non-map listing has no keys.
        assert!(Value::Null.read_listing(&path!("items"), invalid).is_err());
    }

    #[test]
    fn get_nested_value() {
        let mut value = Value::map();
        value.set(&path!("foo/bar"), Value::from("hello")).unwrap();

        assert_eq!(value.get(&path!("foo/bar")), Some(&Value::from("hello")));
        // foo should contain bar, not be empty
        let foo = value.get(&path!("foo")).unwrap();
        assert!(foo.is_map());
        assert_eq!(foo.get(&path!("bar")), Some(&Value::from("hello")));
        assert_eq!(value.get(&path!("nonexistent")), None);
    }

    #[test]
    fn set_creates_intermediate_maps() {
        let mut value = Value::map();
        value.set(&path!("a/b/c/d"), Value::from(42i64)).unwrap();

        assert_eq!(value.get(&path!("a/b/c/d")), Some(&Value::from(42i64)));
        assert!(value.get(&path!("a")).unwrap().is_map());
        assert!(value.get(&path!("a/b")).unwrap().is_map());
    }

    #[test]
    fn remove_works() {
        let mut value = Value::map();
        value.set(&path!("foo/bar"), Value::from("hello")).unwrap();

        let removed = value.remove(&path!("foo/bar")).unwrap();
        assert_eq!(removed, Some(Value::from("hello")));
        assert_eq!(value.get(&path!("foo/bar")), None);

        // Parent still exists
        assert!(value.get(&path!("foo")).is_some());
    }

    #[test]
    fn array_access_works() {
        let mut value = Value::map();
        value
            .set(
                &path!("items"),
                Value::Array(vec![Value::from("a"), Value::from("b"), Value::from("c")]),
            )
            .unwrap();

        assert_eq!(value.get(&path!("items/0")), Some(&Value::from("a")));
        assert_eq!(value.get(&path!("items/1")), Some(&Value::from("b")));
        assert_eq!(value.get(&path!("items/2")), Some(&Value::from("c")));
        assert_eq!(value.get(&path!("items/3")), None);
    }

    /// The keys that are not plain components: punctuation, empty, a
    /// slash, and literals that look like encodings.
    const ODD_KEYS: [&str; 6] = ["a-b", "", "_N_x", "a/b", "two words", "_N_"];

    fn spelled(key: &str) -> Path {
        Path::parse(PathComponent::encode(key).as_str()).unwrap()
    }

    #[test]
    fn every_key_has_exactly_its_encoded_address() {
        let mut node = Value::map();
        for (i, key) in ODD_KEYS.iter().chain(["plain", "0"].iter()).enumerate() {
            node.set(&spelled(key), Value::from(i as i64)).unwrap();
        }
        let Value::Map(map) = &node else { panic!() };
        // Writes through the spelling store the key itself.
        let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
        keys.sort_unstable();
        let mut expected: Vec<&str> = ODD_KEYS
            .iter()
            .chain(["plain", "0"].iter())
            .copied()
            .collect();
        expected.sort_unstable();
        assert_eq!(keys, expected);

        for key in map.keys() {
            let address = PathComponent::encode(key);
            assert_eq!(node.get(&spelled(key)), map.get(key), "{key:?}");
            // No other spelling addresses the same key: not the raw key,
            // not a `_N_`-prefixed literal, not a double encoding.
            let others = [
                key.clone(),
                format!("_N_{key}"),
                PathComponent::encode(address.as_str()).into_string(),
            ];
            for other in others {
                if other != address.as_str() && PathComponent::try_new(other.as_str()).is_ok() {
                    assert_ne!(
                        PathComponent::key_of(&other).as_deref(),
                        Some(key.as_str()),
                        "{key:?} is also addressed by {other:?}"
                    );
                }
            }
        }
        // `_N_plain` is not how `plain` is spelled: no second address.
        assert_eq!(node.get(&path!("_N_plain")), None);
        assert!(matches!(
            node.set(&path!("_N_plain"), Value::Null),
            Err(Error::InvalidArgument { .. })
        ));

        // Deep writes, get_mut and remove use the same addresses.
        node.set(&spelled("a-b").join(&spelled("c/d")), Value::from("deep"))
            .unwrap_err(); // `a-b` holds an integer
        node.set(&spelled("a-b"), Value::map()).unwrap();
        node.set(&spelled("a-b").join(&spelled("c/d")), Value::from("deep"))
            .unwrap();
        assert_eq!(
            node.get(&spelled("a-b").join(&spelled("c/d"))),
            Some(&Value::from("deep"))
        );
        *node.get_mut(&spelled("_N_x")).unwrap() = Value::from("changed");
        assert_eq!(node.get(&spelled("_N_x")), Some(&Value::from("changed")));
        for key in ODD_KEYS {
            assert!(node.remove(&spelled(key)).unwrap().is_some(), "{key:?}");
            assert_eq!(node.get(&spelled(key)), None, "{key:?}");
        }
        assert_eq!(node.remove(&path!("_N_plain")).unwrap(), None);
        assert_eq!(node.get(&path!("plain")), Some(&Value::from(6i64)));
    }

    #[test]
    fn value_constructors() {
        assert!(Value::null().is_null());
        assert!(Value::map().is_map());
        assert!(Value::array().is_array());
    }

    #[test]
    fn value_default_is_null() {
        let value = Value::default();
        assert!(value.is_null());
    }

    #[test]
    fn value_type_checks() {
        assert!(Value::Null.is_null());
        assert!(!Value::Null.is_map());
        assert!(!Value::Null.is_array());

        assert!(!Value::Bool(true).is_null());
        assert!(!Value::Bool(true).is_map());
        assert!(!Value::Bool(true).is_array());

        assert!(Value::Map(BTreeMap::new()).is_map());
        assert!(!Value::Map(BTreeMap::new()).is_null());

        assert!(Value::Array(vec![]).is_array());
        assert!(!Value::Array(vec![]).is_null());
    }

    #[test]
    fn get_on_empty_path_returns_self() {
        let value = Value::from("hello");
        assert_eq!(value.get(&path!("")), Some(&value));
    }

    #[test]
    fn get_on_primitive_returns_none() {
        let value = Value::from("hello");
        assert_eq!(value.get(&path!("foo")), None);
    }

    #[test]
    fn get_mut_works() {
        let mut value = Value::map();
        value.set(&path!("foo"), Value::from("bar")).unwrap();

        let foo = value.get_mut(&path!("foo")).unwrap();
        *foo = Value::from("baz");

        assert_eq!(value.get(&path!("foo")), Some(&Value::from("baz")));
    }

    #[test]
    fn get_mut_on_array() {
        let mut value = Value::Array(vec![Value::from(1i64), Value::from(2i64)]);

        let first = value.get_mut(&path!("0")).unwrap();
        *first = Value::from(100i64);

        assert_eq!(value.get(&path!("0")), Some(&Value::from(100i64)));
    }

    #[test]
    fn get_mut_on_primitive_returns_none() {
        let mut value = Value::from("hello");
        assert!(value.get_mut(&path!("foo")).is_none());
    }

    #[test]
    fn set_at_empty_path_replaces_self() {
        let mut value = Value::from("old");
        value.set(&path!(""), Value::from("new")).unwrap();
        assert_eq!(value, Value::from("new"));
    }

    #[test]
    fn set_array_element() {
        let mut value = Value::Array(vec![Value::from("a"), Value::from("b")]);
        value.set(&path!("0"), Value::from("x")).unwrap();
        assert_eq!(value.get(&path!("0")), Some(&Value::from("x")));
    }

    #[test]
    fn set_array_append() {
        let mut value = Value::Array(vec![Value::from("a")]);
        value.set(&path!("1"), Value::from("b")).unwrap();
        assert_eq!(value.get(&path!("1")), Some(&Value::from("b")));
    }

    #[test]
    fn set_array_out_of_bounds_error() {
        let mut value = Value::Array(vec![Value::from("a")]);
        let result = value.set(&path!("5"), Value::from("x"));
        assert!(result.is_err());
    }

    #[test]
    fn set_on_primitive_error() {
        let mut value = Value::from("hello");
        let result = value.set(&path!("foo"), Value::from("bar"));
        assert!(matches!(result, Err(Error::Conflict { .. })));
    }

    #[test]
    fn set_invalid_array_index_error() {
        let mut value = Value::Array(vec![Value::from("a")]);
        let result = value.set(&path!("not_a_number"), Value::from("x"));
        assert!(result.is_err());
    }

    #[test]
    fn set_through_array() {
        let mut value = Value::map();
        value
            .set(
                &path!("items"),
                Value::Array(vec![Value::map(), Value::map()]),
            )
            .unwrap();
        value
            .set(&path!("items/0/name"), Value::from("first"))
            .unwrap();

        assert_eq!(
            value.get(&path!("items/0/name")),
            Some(&Value::from("first"))
        );
    }

    #[test]
    fn set_through_array_invalid_index_error() {
        let mut value = Value::map();
        value.set(&path!("items"), Value::Array(vec![])).unwrap();
        let result = value.set(&path!("items/0/name"), Value::from("x"));
        assert!(result.is_err());
    }

    #[test]
    fn set_through_primitive_error() {
        let mut value = Value::map();
        value.set(&path!("foo"), Value::from("primitive")).unwrap();
        let result = value.set(&path!("foo/bar"), Value::from("x"));
        assert!(matches!(result, Err(Error::Conflict { .. })));
    }

    #[test]
    fn remove_at_empty_path() {
        let mut value = Value::from("hello");
        let removed = value.remove(&path!("")).unwrap();
        assert_eq!(removed, Some(Value::from("hello")));
        assert!(value.is_null());
    }

    #[test]
    fn remove_nonexistent() {
        let mut value = Value::map();
        let removed = value.remove(&path!("nonexistent")).unwrap();
        assert_eq!(removed, None);
    }

    #[test]
    fn remove_from_array_only_pops_the_last_element() {
        let abc = || Value::Array(vec![Value::from("a"), Value::from("b"), Value::from("c")]);
        let mut value = abc();
        // Removing an inner element would shift `c` onto index 1.
        for inner in ["0", "1"] {
            let err = value.remove(&Path::parse(inner).unwrap()).unwrap_err();
            assert!(matches!(err, Error::Conflict { .. }), "{err}");
            assert!(err.to_string().contains("whole array"), "{err}");
        }
        assert_eq!(value, abc());
        assert_eq!(value.remove(&path!("2")).unwrap(), Some(Value::from("c")));
        assert_eq!(
            value,
            Value::Array(vec![Value::from("a"), Value::from("b")])
        );
        assert_eq!(value.get(&path!("1")), Some(&Value::from("b")));
        assert_eq!(value.get(&path!("2")), None);
    }

    #[test]
    fn remove_from_array_out_of_bounds() {
        let mut value = Value::Array(vec![Value::from("a")]);
        let removed = value.remove(&path!("5")).unwrap();
        assert_eq!(removed, None);
    }

    #[test]
    fn remove_of_a_non_index_under_an_array_removes_nothing() {
        let mut value = Value::Array(vec![Value::from("a")]);
        assert_eq!(value.remove(&path!("not_a_number")).unwrap(), None);
        // `00` is not how index 0 is spelled.
        assert_eq!(value.remove(&path!("00")).unwrap(), None);
        assert_eq!(value, Value::Array(vec![Value::from("a")]));
    }

    #[test]
    fn array_indices_have_one_spelling() {
        let mut value = Value::map();
        value
            .set(
                &path!("items"),
                Value::Array(vec![Value::from("a"), Value::from("b")]),
            )
            .unwrap();
        assert_eq!(value.get(&path!("items/1")), Some(&Value::from("b")));
        assert_eq!(value.get(&path!("items/01")), None);
        assert!(value.get_mut(&path!("items/00")).is_none());
        // A write through a second spelling is refused, not an overwrite.
        for spelling in ["items/00", "items/01", "items/00/x"] {
            let err = value
                .set(&Path::parse(spelling).unwrap(), Value::from("z"))
                .unwrap_err();
            assert!(matches!(err, Error::Conflict { .. }), "{spelling}: {err}");
        }
        assert_eq!(value.get(&path!("items/0")), Some(&Value::from("a")));
    }

    #[test]
    fn remove_from_primitive() {
        let mut value = Value::map();
        value.set(&path!("foo"), Value::from("primitive")).unwrap();
        let removed = value.remove(&path!("foo/bar")).unwrap();
        assert_eq!(removed, None);
    }

    #[test]
    fn from_bool() {
        assert_eq!(Value::from(true), Value::Bool(true));
        assert_eq!(Value::from(false), Value::Bool(false));
    }

    #[test]
    fn from_i64() {
        assert_eq!(Value::from(42i64), Value::Integer(42));
        assert_eq!(Value::from(-100i64), Value::Integer(-100));
    }

    #[test]
    fn from_i32() {
        assert_eq!(Value::from(42i32), Value::Integer(42));
    }

    #[test]
    fn from_f64() {
        assert_eq!(Value::from(2.75f64), Value::Float(2.75));
    }

    #[test]
    fn from_string() {
        assert_eq!(
            Value::from("hello".to_string()),
            Value::String("hello".to_string())
        );
    }

    #[test]
    fn from_str() {
        assert_eq!(Value::from("hello"), Value::String("hello".to_string()));
    }

    #[test]
    fn from_vec_u8() {
        assert_eq!(Value::from(vec![1u8, 2, 3]), Value::Bytes(vec![1u8, 2, 3]));
    }

    #[test]
    fn from_vec_values() {
        let values: Vec<i64> = vec![1, 2, 3];
        let value = Value::from(values);
        match value {
            Value::Array(arr) => {
                assert_eq!(arr.len(), 3);
                assert_eq!(arr[0], Value::Integer(1));
            }
            _ => panic!("Expected array"),
        }
    }

    #[test]
    fn value_equality() {
        assert_eq!(Value::Null, Value::Null);
        assert_eq!(Value::Bool(true), Value::Bool(true));
        assert_ne!(Value::Bool(true), Value::Bool(false));
        assert_eq!(Value::Integer(42), Value::Integer(42));
        assert_ne!(Value::Integer(42), Value::Integer(43));
        assert_eq!(
            Value::String("a".to_string()),
            Value::String("a".to_string())
        );
        assert_ne!(
            Value::String("a".to_string()),
            Value::String("b".to_string())
        );
    }

    #[test]
    fn value_clone() {
        let original = Value::Map({
            let mut m = BTreeMap::new();
            m.insert("key".to_string(), Value::from("value"));
            m
        });
        let cloned = original.clone();
        assert_eq!(original, cloned);
    }

    #[test]
    fn value_debug() {
        let value = Value::from("test");
        let debug = format!("{:?}", value);
        assert!(debug.contains("String"));
        assert!(debug.contains("test"));
    }
}
