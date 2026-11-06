//! Typed operations with no retained store, path, or input borrow.
//!
//! These mirror the synchronous [`TypedReader`](crate::TypedReader) /
//! [`TypedWriter`](crate::TypedWriter) surface; see the
//! [crate docs](crate#typed-access) for the matrix and the codec convention.
use crate::typed::{decode_record, encode_record};
use crate::Limits;
use serde::{de::DeserializeOwned, Serialize};
use std::sync::Arc;
use structfs_core_store::{Codec, DetachedFuture, DetachedReader, DetachedWriter, NoCodec, Path};

/// Typed reads that can remain parked while other store operations proceed.
/// Parsed records are converted directly; raw records require the supplied
/// codec. Codec format, validation, and typed conversion errors are preserved.
/// The owned codec handle lives until decoding completes.
///
/// There is no `read_children_typed_detached`: [`DetachedReader`] has no
/// child enumeration to build it on.
pub trait DetachedTypedReader: DetachedReader {
    /// Read and deserialize under [`Limits::default`], parsing raw records
    /// with `codec`.
    fn read_as_detached<T: DeserializeOwned + Send + 'static>(
        &mut self,
        from: &Path,
        codec: Arc<dyn Codec>,
    ) -> DetachedFuture<Option<T>> {
        self.read_as_detached_with_limits(from, codec, &Limits::default())
    }

    /// [`read_as_detached`](Self::read_as_detached), deserializing under
    /// `limits` (copied into the operation).
    fn read_as_detached_with_limits<T: DeserializeOwned + Send + 'static>(
        &mut self,
        from: &Path,
        codec: Arc<dyn Codec>,
        limits: &Limits,
    ) -> DetachedFuture<Option<T>> {
        let operation = self.read_detached(from);
        let limits = limits.clone();
        Box::pin(async move { decode_record(operation.await?, codec.as_ref(), &limits) })
    }

    /// Codec-free access to parsed records; raw records fail with NoCodec's error.
    fn read_typed_detached<T: DeserializeOwned + Send + 'static>(
        &mut self,
        from: &Path,
    ) -> DetachedFuture<Option<T>> {
        self.read_typed_detached_with_limits(from, &Limits::default())
    }

    /// [`read_typed_detached`](Self::read_typed_detached), deserializing
    /// under `limits`.
    fn read_typed_detached_with_limits<T: DeserializeOwned + Send + 'static>(
        &mut self,
        from: &Path,
        limits: &Limits,
    ) -> DetachedFuture<Option<T>> {
        self.read_as_detached_with_limits(from, Arc::new(NoCodec), limits)
    }
}
impl<R: DetachedReader + ?Sized> DetachedTypedReader for R {}

/// Serialization completes before constructing the underlying write. A failed
/// conversion constructs no store operation. The returned future borrows neither
/// the input nor the store; creating a successful operation may have effects.
pub trait DetachedTypedWriter: DetachedWriter {
    /// Serialize under [`Limits::default`] and write. As in the other
    /// flavours there is no codec-taking counterpart: a typed write always
    /// produces a parsed record.
    fn write_typed_detached<T: Serialize + ?Sized>(
        &mut self,
        to: &Path,
        data: &T,
    ) -> DetachedFuture<Path> {
        self.write_typed_detached_with_limits(to, data, &Limits::default())
    }

    /// [`write_typed_detached`](Self::write_typed_detached), serializing
    /// under `limits`.
    fn write_typed_detached_with_limits<T: Serialize + ?Sized>(
        &mut self,
        to: &Path,
        data: &T,
        limits: &Limits,
    ) -> DetachedFuture<Path> {
        match encode_record(data, limits) {
            Ok(record) => self.write_detached(to, record),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
}
impl<W: DetachedWriter + ?Sized> DetachedTypedWriter for W {}
