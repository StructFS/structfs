#![cfg(feature = "async")]
use std::sync::Arc;
use structfs_core_store::{
    path, AsyncReader, DetachedFuture, DetachedReader, Error, Format, Path, Reader, Record, Value,
};
use structfs_serde_store::{
    AsyncTypedReader, Codec, DetachedTypedReader, JsonCodec, Limits, TypedReader,
};
struct Fixture(Option<Record>);
impl Reader for Fixture {
    fn read(&mut self, _: &Path) -> Result<Option<Record>, Error> {
        Ok(self.0.clone())
    }
}
#[async_trait::async_trait]
impl AsyncReader for Fixture {
    async fn read_async(&mut self, _: &Path) -> Result<Option<Record>, Error> {
        Ok(self.0.clone())
    }
}
impl DetachedReader for Fixture {
    fn read_detached(&mut self, _: &Path) -> DetachedFuture<Option<Record>> {
        let record = self.0.clone();
        Box::pin(async { Ok(record) })
    }
}
#[tokio::test]
async fn implicit_helpers_have_identical_record_semantics() {
    for record in [
        None,
        Some(Record::parsed(Value::Integer(1))),
        Some(Record::parsed(Value::Null)),
        Some(Record::raw(bytes::Bytes::from_static(b"1"), Format::JSON)),
        Some(Record::raw(
            bytes::Bytes::from_static(b"1"),
            Format::OCTET_STREAM,
        )),
    ] {
        let mut fixture = Fixture(record);
        let sync = fixture.read_typed::<i64>(&path!("value"));
        let asynchronous = fixture.read_typed_async::<i64>(&path!("value")).await;
        let detached = fixture.read_typed_detached::<i64>(&path!("value")).await;
        assert_eq!(format!("{sync:?}"), format!("{asynchronous:?}"));
        assert_eq!(format!("{sync:?}"), format!("{detached:?}"));
    }
}

/// Every flavour's `_with_limits` read honours the caller's bounds the same
/// way: the default refuses a tree the raised bounds admit.
#[tokio::test]
async fn with_limits_helpers_agree_across_flavours() {
    let mut deep = Value::from(1i64);
    for _ in 0..70 {
        deep = Value::Array(vec![deep]);
    }
    let raised = Limits::default().with_max_depth(100);
    let mut fixture = Fixture(Some(Record::parsed(deep.clone())));
    let codec: Arc<dyn Codec> = Arc::new(JsonCodec);

    assert!(fixture.read_typed::<Value>(&path!("v")).is_err());
    assert!(fixture
        .read_as_detached::<Value>(&path!("v"), codec.clone())
        .await
        .is_err());

    let sync = fixture.read_typed_with_limits::<Value>(&path!("v"), &raised);
    let asynchronous = fixture
        .read_as_async_with_limits::<Value>(&path!("v"), codec.clone(), &raised)
        .await;
    let detached = fixture
        .read_typed_detached_with_limits::<Value>(&path!("v"), &raised)
        .await;
    let detached_as = fixture
        .read_as_detached_with_limits::<Value>(&path!("v"), codec, &raised)
        .await;
    for result in [sync, asynchronous, detached, detached_as] {
        assert_eq!(result.unwrap(), Some(deep.clone()));
    }
}
