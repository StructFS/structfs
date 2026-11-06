//! Typed reader and writer extension traits.
//!
//! See the [crate docs](crate#typed-access) for the operation matrix these
//! share with the async and detached flavours, and for why every
//! codec-taking method takes an `Arc<dyn Codec>`.

use std::sync::Arc;

use serde::de::DeserializeOwned;
use serde::Serialize;

use structfs_core_store::{Codec, Error, NoCodec, Path, Reader, Record, Writer};

use crate::{from_value_with_limits, to_value_with_limits, Limits};

/// The one decode step every typed read shares, in every flavour: parse a
/// raw record with `codec` (a parsed record never touches it), then convert
/// under `limits`.
pub(crate) fn decode_record<T: DeserializeOwned>(
    record: Option<Record>,
    codec: &dyn Codec,
    limits: &Limits,
) -> Result<Option<T>, Error> {
    record
        .map(|record| from_value_with_limits(record.into_value(codec)?, limits))
        .transpose()
}

/// The parsed record a typed write produces.
pub(crate) fn encode_record<T: Serialize + ?Sized>(
    data: &T,
    limits: &Limits,
) -> Result<Record, Error> {
    to_value_with_limits(data, limits).map(Record::parsed)
}

/// Extension trait for typed reads.
///
/// This trait is automatically implemented for all `Reader` implementations.
/// It provides convenience methods for reading data directly into Rust types.
///
/// # Example
///
/// ```rust
/// use std::sync::Arc;
/// use serde::Deserialize;
/// use structfs_core_store::{path, Codec, Error, MemoryStore, Record, Value, Writer};
/// use structfs_serde_store::{JsonCodec, TypedReader, TypedWriter};
///
/// #[derive(Debug, PartialEq, Deserialize, serde::Serialize)]
/// struct Config {
///     debug: bool,
///     port: u16,
/// }
///
/// let mut store = MemoryStore::new();
/// store.write_typed(&path!("config"), &Config { debug: true, port: 8080 })?;
///
/// // Parsed records need no codec.
/// let config: Config = store.read_typed(&path!("config"))?.unwrap();
/// assert_eq!(config, Config { debug: true, port: 8080 });
///
/// // Raw records do.
/// let codec: Arc<dyn Codec> = Arc::new(JsonCodec);
/// let config: Option<Config> = store.read_as(&path!("config"), codec)?;
/// assert!(config.is_some());
/// # Ok::<(), Error>(())
/// ```
pub trait TypedReader: Reader {
    /// Read a value and deserialize it into a Rust type.
    ///
    /// This method:
    /// 1. Reads the Record from the store
    /// 2. Parses it to a Value using the codec (if raw)
    /// 3. Deserializes the Value to the target type under [`Limits::default`]
    ///
    /// A codec built with raised limits ([`ValueCodec::with_limits`](crate::ValueCodec::with_limits))
    /// only raises the parse; use [`read_as_with_limits`](Self::read_as_with_limits)
    /// to raise the conversion bounds too.
    fn read_as<T: DeserializeOwned>(
        &mut self,
        from: &Path,
        codec: Arc<dyn Codec>,
    ) -> Result<Option<T>, Error> {
        self.read_as_with_limits(from, codec, &Limits::default())
    }

    /// [`read_as`](Self::read_as), deserializing under `limits`.
    fn read_as_with_limits<T: DeserializeOwned>(
        &mut self,
        from: &Path,
        codec: Arc<dyn Codec>,
        limits: &Limits,
    ) -> Result<Option<T>, Error> {
        decode_record(self.read(from)?, codec.as_ref(), limits)
    }

    /// Parsed-only typed read under [`Limits::default`]. Raw records require
    /// an explicit codec via `read_as`.
    fn read_typed<T: DeserializeOwned>(&mut self, from: &Path) -> Result<Option<T>, Error> {
        self.read_typed_with_limits(from, &Limits::default())
    }

    /// [`read_typed`](Self::read_typed), deserializing under `limits`.
    fn read_typed_with_limits<T: DeserializeOwned>(
        &mut self,
        from: &Path,
        limits: &Limits,
    ) -> Result<Option<T>, Error> {
        decode_record(self.read(from)?, &NoCodec, limits)
    }

    /// Enumerate children at a prefix and deserialize each into `T`.
    ///
    /// Returns pairs of `(child_name, value)`. Names are the addressable
    /// spellings `read_children` returns (a map key `a-b` is named by its
    /// [`PathComponent::encode`](structfs_core_store::PathComponent::encode)
    /// spelling; recover the key with `PathComponent::key_of`). Children
    /// that are absent between the enumeration and the read are skipped.
    fn read_children_typed<T: DeserializeOwned>(
        &mut self,
        from: &Path,
    ) -> Result<Option<Vec<(String, T)>>, Error> {
        self.read_children_typed_with_limits(from, &Limits::default())
    }

    /// [`read_children_typed`](Self::read_children_typed), deserializing
    /// each child under `limits`.
    fn read_children_typed_with_limits<T: DeserializeOwned>(
        &mut self,
        from: &Path,
        limits: &Limits,
    ) -> Result<Option<Vec<(String, T)>>, Error> {
        let Some(children) = self.read_children(from)? else {
            return Ok(None);
        };
        let mut result = Vec::with_capacity(children.len());
        for name in children {
            let child_path = from.child(structfs_core_store::PathComponent::try_new(&name)?);
            if let Some(value) = self.read_typed_with_limits(&child_path, limits)? {
                result.push((name, value));
            }
        }
        Ok(Some(result))
    }
}

// Blanket implementation for all Readers
impl<R: Reader + ?Sized> TypedReader for R {}

/// Extension trait for typed writes.
///
/// This trait is automatically implemented for all `Writer` implementations.
/// It provides convenience methods for writing Rust types directly.
///
/// There is no codec-taking counterpart to [`TypedReader::read_as`]: a typed
/// write always produces a parsed record, and it is the store — not the
/// caller — that decides whether and how to serialize it.
///
/// # Example
///
/// ```rust
/// use serde::Serialize;
/// use structfs_core_store::{path, Error, MemoryStore};
/// use structfs_serde_store::TypedWriter;
///
/// #[derive(Serialize)]
/// struct User {
///     name: String,
///     email: String,
/// }
///
/// let mut store = MemoryStore::new();
/// let at = store.write_typed(
///     &path!("users/new"),
///     &User { name: "Ada".into(), email: "ada@example.com".into() },
/// )?;
/// assert_eq!(at.to_string(), "users/new");
/// # Ok::<(), Error>(())
/// ```
pub trait TypedWriter: Writer {
    /// Serialize a Rust type and write it to the store.
    ///
    /// This method:
    /// 1. Serializes the data to a Value under [`Limits::default`]
    /// 2. Wraps it in a Record::Parsed
    /// 3. Writes it to the store
    fn write_typed<T: Serialize + ?Sized>(&mut self, to: &Path, data: &T) -> Result<Path, Error> {
        self.write_typed_with_limits(to, data, &Limits::default())
    }

    /// [`write_typed`](Self::write_typed), serializing under `limits`.
    fn write_typed_with_limits<T: Serialize + ?Sized>(
        &mut self,
        to: &Path,
        data: &T,
        limits: &Limits,
    ) -> Result<Path, Error> {
        let record = encode_record(data, limits)?;
        self.write(to, record)
    }
}

// Blanket implementation for all Writers
impl<W: Writer + ?Sized> TypedWriter for W {}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde::Deserialize;
    use structfs_core_store::{path, Format, MemoryStore, Value};

    /// The type the sync, async and detached typed tests all round-trip, so
    /// the three flavours are checked against the same shape.
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    pub(crate) struct TestUser {
        pub name: String,
        pub age: u32,
    }

    pub(crate) fn alice() -> TestUser {
        TestUser {
            name: "Alice".to_string(),
            age: 30,
        }
    }

    /// A raw JSON record of [`alice`], for exercising the codec path.
    pub(crate) fn raw_alice() -> Record {
        Record::raw(
            crate::Bytes::from_static(b"{\"name\":\"Alice\",\"age\":30}"),
            Format::JSON,
        )
    }

    /// A store that keeps records verbatim. `MemoryStore` parses on write,
    /// so it cannot hold a raw record; the codec-path tests need one that
    /// can. Shared with the async and detached flavours' tests so there is
    /// one such store in the crate rather than one per module.
    #[derive(Default)]
    pub(crate) struct RecordStore {
        data: std::collections::HashMap<Path, Record>,
    }

    impl Reader for RecordStore {
        fn read(&mut self, from: &Path) -> Result<Option<Record>, Error> {
            Ok(self.data.get(from).cloned())
        }
    }

    impl Writer for RecordStore {
        fn write(&mut self, to: &Path, data: Record) -> Result<Path, Error> {
            self.data.insert(to.clone(), data);
            Ok(to.clone())
        }
    }

    #[test]
    fn typed_roundtrip_is_codec_free() {
        let mut store = MemoryStore::new();
        store.write_typed(&path!("users/alice"), &alice()).unwrap();

        let recovered: TestUser = store.read_typed(&path!("users/alice")).unwrap().unwrap();
        assert_eq!(recovered, alice());

        let missing: Option<TestUser> = store.read_typed(&path!("nope")).unwrap();
        assert!(missing.is_none());
    }

    pub(crate) fn deep(depth: usize) -> Value {
        let mut value = Value::from(1i64);
        for _ in 0..depth {
            value = Value::Array(vec![value]);
        }
        value
    }

    /// The default bounds refuse a tree the caller's raised bounds admit, in
    /// both directions and for every typed read.
    #[test]
    fn with_limits_variants_honor_raised_limits() {
        let raised = Limits::default().with_max_depth(100);
        let mut store = MemoryStore::new();
        assert!(store.write_typed(&path!("deep"), &deep(70)).is_err());
        store
            .write_typed_with_limits(&path!("deep"), &deep(70), &raised)
            .unwrap();

        assert!(store.read_typed::<Value>(&path!("deep")).is_err());
        assert_eq!(
            store
                .read_typed_with_limits::<Value>(&path!("deep"), &raised)
                .unwrap(),
            Some(deep(70))
        );
        let codec: Arc<dyn Codec> = Arc::new(crate::JsonCodec);
        assert!(store
            .read_as::<Value>(&path!("deep"), codec.clone())
            .is_err());
        assert_eq!(
            store
                .read_as_with_limits::<Value>(&path!("deep"), codec, &raised)
                .unwrap(),
            Some(deep(70))
        );
        assert!(store.read_children_typed::<Value>(&path!("")).is_err());
        assert_eq!(
            store
                .read_children_typed_with_limits::<Value>(&path!(""), &raised)
                .unwrap()
                .unwrap()
                .len(),
            1
        );
    }

    /// A raw record passes two bounds: the codec's (the parse) and the
    /// caller's `limits` (the conversion). Both must be raised for a deep
    /// document; raising either alone still fails, at that stage.
    #[test]
    fn raw_records_honor_both_codec_and_conversion_limits() {
        use crate::{CodecProfile, ValueCodec};
        let raw = format!("{}1{}", "[".repeat(70), "]".repeat(70));
        let mut store = RecordStore::default();
        store
            .write(
                &path!("raw"),
                Record::raw(crate::Bytes::from(raw), Format::JSON),
            )
            .unwrap();
        let raised = Limits::default().with_max_depth(100);
        let default_codec: Arc<dyn Codec> = Arc::new(ValueCodec::new(CodecProfile::Json));
        let raised_codec: Arc<dyn Codec> =
            Arc::new(ValueCodec::new(CodecProfile::Json).with_limits(raised.clone()));

        let stage = |result: Result<Option<Value>, Error>| match result {
            Err(Error::Codec { kind, format, .. }) => Some((kind, format)),
            Ok(_) => None,
            Err(other) => panic!("unexpected error {other:?}"),
        };
        let resource = structfs_core_store::CodecErrorKind::ResourceLimit;
        // Parse refused by the codec's default limits, whatever the caller's.
        assert_eq!(
            stage(store.read_as_with_limits(&path!("raw"), default_codec, &raised)),
            Some((resource, Format::JSON))
        );
        // Parse admitted, conversion refused by the caller's default limits.
        assert_eq!(
            stage(store.read_as(&path!("raw"), raised_codec.clone())),
            Some((resource, Format::VALUE))
        );
        // Both raised: the document reads.
        assert_eq!(
            store
                .read_as_with_limits::<Value>(&path!("raw"), raised_codec, &raised)
                .unwrap(),
            Some(deep(70))
        );
    }

    #[test]
    fn read_as_supplies_the_codec_raw_records_need() {
        let mut store = RecordStore::default();
        store.write(&path!("raw"), raw_alice()).unwrap();

        // Codec-free reads cannot parse a raw record.
        assert!(store.read_typed::<TestUser>(&path!("raw")).is_err());

        let codec: Arc<dyn Codec> = Arc::new(crate::JsonCodec);
        let user: TestUser = store
            .read_as(&path!("raw"), codec.clone())
            .unwrap()
            .unwrap();
        assert_eq!(user, alice());

        // A missing path is None, not an error, even with a codec.
        let missing: Option<TestUser> = store.read_as(&path!("nonexistent"), codec).unwrap();
        assert!(missing.is_none());
    }

    /// A codec that fails the test if any of its methods is called.
    struct UntouchableCodec;

    impl Codec for UntouchableCodec {
        fn decode(&self, _: &crate::Bytes, format: &Format) -> Result<Value, Error> {
            panic!("decode({format:?}) called on a parsed record")
        }
        fn encode(&self, _: &Value, format: &Format) -> Result<crate::Bytes, Error> {
            panic!("encode({format:?}) called on a parsed record")
        }
        fn supports(&self, format: &Format) -> bool {
            panic!("supports({format:?}) called on a parsed record")
        }
    }

    #[test]
    fn read_as_returns_parsed_records_without_the_codec() {
        let mut store = MemoryStore::new();
        store.write_typed(&path!("users/alice"), &alice()).unwrap();
        let codec: Arc<dyn Codec> = Arc::new(UntouchableCodec);
        let user: TestUser = store
            .read_as(&path!("users/alice"), codec)
            .unwrap()
            .unwrap();
        assert_eq!(user, alice());
    }

    #[test]
    fn read_typed_rejects_non_json_raw() {
        let mut store = RecordStore::default();
        store
            .write(
                &path!("raw"),
                Record::raw(crate::Bytes::from_static(b"data"), Format::OCTET_STREAM),
            )
            .unwrap();

        let result: Result<Option<TestUser>, _> = store.read_typed(&path!("raw"));
        assert!(matches!(result, Err(Error::UnsupportedFormat(_))));
    }

    #[test]
    fn read_children_typed_works() {
        let mut store = MemoryStore::new();
        store.write_typed(&path!("users/alice"), &alice()).unwrap();
        store
            .write_typed(
                &path!("users/bob"),
                &TestUser {
                    name: "Bob".to_string(),
                    age: 40,
                },
            )
            .unwrap();

        let users: Vec<(String, TestUser)> =
            store.read_children_typed(&path!("users")).unwrap().unwrap();
        assert_eq!(users.len(), 2);
        assert_eq!(users[0].0, "alice");
        assert_eq!(users[0].1, alice());
        assert_eq!(users[1].0, "bob");

        let missing: Option<Vec<(String, TestUser)>> =
            store.read_children_typed(&path!("nowhere")).unwrap();
        assert!(missing.is_none());
    }
}
