//! Browser-shared application schema and cancellation, built independently of
//! native workspace dependencies through the facade's portable features.
//! Native hosts opt into their executor features.
use store_core::{path, DetachedFuture, MemoryStore, Path, Shared};
use structfs::net::{HttpRequest, HttpResponse};
use structfs::service::handles::CancelToken;
use structfs::service::Page;
use structfs::typed::{DetachedTypedReader, DetachedTypedWriter};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Settings {
    #[serde(with = "store_core::path_serde::components")]
    pub path: Path,
    pub request: HttpRequest,
    pub response: Option<HttpResponse>,
}

pub fn independent_operations() -> (DetachedFuture<Path>, DetachedFuture<Option<i64>>) {
    let mut store = Shared::new(MemoryStore::new());
    let write = store.write_typed_detached(&path!("setting"), &1i64);
    let read = store.read_typed_detached(&path!("setting"));
    (write, read)
}

pub async fn cancellation(cancel: CancelToken) {
    cancel.cancelled().await;
}

/// The one page envelope is part of the portable surface.
pub fn empty_page() -> Page<HttpResponse> {
    Page::new(Vec::new(), 0, true)
}

#[cfg(feature = "native")]
pub fn native_client() -> Result<structfs::net::HttpClientStore, structfs::net::Error> {
    structfs::net::HttpClientStore::new("https://example.com")
}

// Macro expansion follows its defining crate even through a renamed dependency
// and a facade. Neither invocation requires the old extern-crate name.
pub fn hygienic_paths() -> (Path, Path) {
    (store_core::path!("renamed"), structfs::path!("facade"))
}

pub fn shared_writer() -> std::sync::Arc<dyn store_core::SharedWriter> {
    std::sync::Arc::new(store_core::DetachedShared::new(Shared::new(
        MemoryStore::new(),
    )))
}
