//! Service for retrieving the source maps of WASM modules.
//!
//! This service downloads and caches the [`WasmSourceMap`] of a WASM module without DWARF. The
//! map gives the source file and line for each address in the module, and is used instead of
//! DWARF to build the module's SymCache.

use std::sync::Arc;

use futures::future::{self, BoxFuture};
use sentry::{Hub, SentryFutureExt};

use symbolic::common::{ByteView, DebugId};
use symbolic::debuginfo::wasm_sourcemap::WasmSourceMap;
use symbolicator_service::caches::CacheVersions;
use symbolicator_service::caches::versions::WASM_SOURCEMAP_CACHE_VERSIONS;
use symbolicator_service::caching::{
    Cache, CacheContents, CacheError, CacheItemRequest, CacheKey, Cacher, SharedCacheRef,
};
use symbolicator_service::download::{self, DownloadService, SourceIndexService, fetch_file};
use symbolicator_service::metric;
use symbolicator_service::types::Scope;
use symbolicator_sources::{FileType, ObjectId, RemoteFile, SourceConfig};
use tempfile::NamedTempFile;

/// Handle to a valid [`WasmSourceMap`].
///
/// While this handle points to the raw data, this data is guaranteed to be valid, you can
/// only have this handle if a positive cache existed.
// Like `Il2cppHandle`, this keeps the raw data instead of the parsed map: the
// `SecondarySymCacheSources` that hold it need to be `Clone`, and `WasmSourceMap` is not. The map
// is parsed when the SymCache is written.
#[derive(Debug, Clone)]
pub struct WasmSourceMapHandle {
    pub file: RemoteFile,
    pub data: ByteView<'static>,
}

impl WasmSourceMapHandle {
    /// Parses the [`WasmSourceMap`] from the handle.
    pub fn source_map(&self) -> Option<WasmSourceMap> {
        WasmSourceMap::parse(&self.data).ok()
    }
}

/// The interface to the [`Cacher`] service.
///
/// The main work is done by the [`CacheItemRequest`] impl.
#[derive(Debug, Clone)]
struct FetchFileRequest {
    file_source: RemoteFile,
    download_svc: Arc<DownloadService>,
}

impl FetchFileRequest {
    #[tracing::instrument(skip_all)]
    async fn fetch_wasm_sourcemap(&self, temp_file: &mut NamedTempFile) -> CacheContents {
        fetch_file(
            Arc::clone(&self.download_svc),
            self.file_source.clone(),
            temp_file,
        )
        .await?;

        let view = ByteView::map_file_ref(temp_file.as_file())?;

        if let Err(e) = WasmSourceMap::parse(&view) {
            metric!(counter("services.wasm_sourcemap.loaderror") += 1);
            tracing::debug!(error = %e, "Failed to parse WASM source map");
            return Err(CacheError::Malformed(e.to_string()));
        }

        Ok(())
    }
}

impl CacheItemRequest for FetchFileRequest {
    type Item = WasmSourceMapHandle;

    const VERSIONS: CacheVersions = WASM_SOURCEMAP_CACHE_VERSIONS;

    /// Downloads a file, writing it to `path`.
    ///
    /// Only when [`Ok`] is returned is the data written to `path` used.
    fn compute<'a>(&'a self, temp_file: &'a mut NamedTempFile) -> BoxFuture<'a, CacheContents> {
        Box::pin(self.fetch_wasm_sourcemap(temp_file))
    }

    fn load(&self, data: ByteView<'static>) -> CacheContents<Self::Item> {
        Ok(WasmSourceMapHandle {
            file: self.file_source.clone(),
            data,
        })
    }

    fn use_shared_cache(&self) -> bool {
        self.file_source.worth_using_shared_cache()
    }
}

/// Fetches and caches the [`WasmSourceMap`] of a WASM module.
#[derive(Debug, Clone)]
pub struct WasmSourceMapService {
    cache: Arc<Cacher<FetchFileRequest>>,
    download_svc: Arc<DownloadService>,
    source_index_svc: Arc<SourceIndexService>,
}

impl WasmSourceMapService {
    pub fn new(
        cache: Cache,
        shared_cache: SharedCacheRef,
        download_svc: Arc<DownloadService>,
        source_index_svc: Arc<SourceIndexService>,
    ) -> Self {
        Self {
            cache: Arc::new(Cacher::new(cache, Arc::clone(&shared_cache))),
            download_svc,
            source_index_svc,
        }
    }

    /// Returns a [`WasmSourceMapHandle`] if a valid source map is found for the `debug_id`.
    pub async fn fetch_source_map(
        &self,
        object_id: &ObjectId,
        debug_id: DebugId,
        scope: Scope,
        sources: Arc<[SourceConfig]>,
    ) -> Option<WasmSourceMapHandle> {
        let files = download::list_files(
            &self.download_svc,
            &self.source_index_svc,
            &sources,
            &[FileType::WasmSourceMap],
            object_id,
        )
        .await;

        let fetch_jobs = files.into_iter().map(|file_source| {
            let scope = if file_source.is_public() {
                Scope::Global
            } else {
                scope.clone()
            };
            let hub = Hub::new_from_top(Hub::current());
            hub.configure_scope(|scope| {
                scope.set_tag("wasm_sourcemap.debugid", debug_id);
                scope.set_extra(
                    "wasm_sourcemap.source",
                    file_source.source_metric_key().into(),
                );
            });
            let cache_key = CacheKey::from_scoped_file(&scope, &file_source);
            let request = FetchFileRequest {
                file_source,
                download_svc: self.download_svc.clone(),
            };
            self.cache
                .compute_memoized(request, cache_key)
                .bind_hub(hub)
        });

        let all_results = future::join_all(fetch_jobs).await;
        all_results
            .into_iter()
            .find_map(|cache_entry| cache_entry.into_contents().ok())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::{collections::HashMap, str::FromStr};

    use serde_json::json;
    use symbolicator_sources::{ObjectId, SentrySourceConfig};

    use symbolic::common::DebugId;
    use symbolicator_service::caching::Caches;
    use symbolicator_service::config::Config;
    use symbolicator_service::download::{DownloadService, SourceIndexService};

    use symbolicator_test as test;

    use super::*;

    async fn wasm_sourcemap_service(cache_dir: PathBuf) -> WasmSourceMapService {
        let config = Config {
            cache_dir: Some(cache_dir),
            connect_to_reserved_ips: true,
            ..Default::default()
        };

        let caches = Caches::from_config(&config).unwrap();
        caches.clear_tmp(&config).unwrap();
        let shared_cache = SharedCacheRef::default();
        let downloader = DownloadService::new(&config, tokio::runtime::Handle::current());
        let source_index_svc = Arc::new(SourceIndexService::new(
            caches.source_index,
            shared_cache.clone(),
            Arc::clone(&downloader),
        ));

        WasmSourceMapService::new(
            caches.wasm_sourcemaps,
            shared_cache,
            downloader,
            source_index_svc,
        )
    }

    fn wasm_sourcemap_server<L>(
        fixtures_dir: &str,
        lookup: L,
    ) -> (symbolicator_test::Server, SentrySourceConfig)
    where
        L: Fn(&str, &HashMap<String, String>) -> serde_json::Value + Clone + Send + Sync + 'static,
    {
        let fixtures_dir = symbolicator_test::fixture(format!("sourcemaps/{fixtures_dir}"));
        symbolicator_test::sentry_server(fixtures_dir, lookup)
    }

    /// Answers a file list request like Sentry does for the `12_c_minimum_with_inline` fixture.
    ///
    /// Sentry finds files by debug id, so this returns `app.wasm.map` only for the debug id it is
    /// stored under, and an empty list for any other.
    fn app_wasm_map_lookup(_url: &str, query: &HashMap<String, String>) -> serde_json::Value {
        if query.get("debug_id").map(String::as_str) == Some("3b5ea884-827c-57bd-af43-d4aee910713c")
        {
            json!([{
                "id": "app.wasm.map",
                "symbolType": "wasmsourcemap",
            }])
        } else {
            json!([])
        }
    }

    #[tokio::test]
    async fn test_fetch_wasm_sourcemap() {
        test::setup();
        let cache_dir = test::tempdir();
        let (_srv, source) = wasm_sourcemap_server("12_c_minimum_with_inline", app_wasm_map_lookup);
        let debug_id = DebugId::from_str("3b5ea884827c57bdaf43d4aee910713c").unwrap();
        let source = SourceConfig::Sentry(Arc::new(source));

        let service = wasm_sourcemap_service(cache_dir.path().to_owned()).await;
        let handle = service
            .fetch_source_map(
                &ObjectId::from(debug_id),
                debug_id,
                Scope::Global,
                Arc::new([source]),
            )
            .await
            .expect("source map found");

        let map = handle.source_map().expect("cached source map parses");
        assert_eq!(map.debug_id(), Some(debug_id));
    }

    /// A map that fails validation is not returned.
    ///
    /// This uses a JavaScript map with mappings on many generated lines, which
    /// `WasmSourceMap::parse` rejects. A minified single-line JavaScript map would pass that check,
    /// so most of the other JavaScript fixtures don't work here.
    #[tokio::test]
    async fn test_fetch_wasm_sourcemap_rejects_invalid_map() {
        test::setup();
        let cache_dir = test::tempdir();
        let (_srv, source) = wasm_sourcemap_server("10_dart_async_name", |_url, _query| {
            json!([{
                "id": "out.js.map",
                "symbolType": "wasmsourcemap",
            }])
        });
        let debug_id = DebugId::from_str("3b5ea884827c57bdaf43d4aee910713c").unwrap();
        let source = SourceConfig::Sentry(Arc::new(source));

        let service = wasm_sourcemap_service(cache_dir.path().to_owned()).await;
        assert!(
            service
                .fetch_source_map(
                    &ObjectId::from(debug_id),
                    debug_id,
                    Scope::Global,
                    Arc::new([source]),
                )
                .await
                .is_none()
        );
    }

    /// No map is returned when Sentry has none for the requested debug id.
    #[tokio::test]
    async fn test_fetch_wasm_sourcemap_other_debug_id() {
        test::setup();
        let cache_dir = test::tempdir();
        let (_srv, source) = wasm_sourcemap_server("12_c_minimum_with_inline", app_wasm_map_lookup);
        let other_debug_id = DebugId::from_str("00000000-0000-0000-0000-000000000001").unwrap();
        let source = SourceConfig::Sentry(Arc::new(source));

        let service = wasm_sourcemap_service(cache_dir.path().to_owned()).await;
        let result = service
            .fetch_source_map(
                &ObjectId::from(other_debug_id),
                other_debug_id,
                Scope::Global,
                Arc::new([source]),
            )
            .await;

        assert!(result.is_none());
    }

    /// The service returns a map whose embedded debug id differs from the requested one.
    ///
    /// The service only checks that the file is a WASM source map. The debug id is compared when
    /// the SymCache is built, which ignores the map (see
    /// `test_wasm_symcache_ignores_source_map_of_other_build` in `symcaches.rs`).
    #[tokio::test]
    async fn test_fetch_wasm_sourcemap_of_other_build() {
        test::setup();
        let cache_dir = test::tempdir();
        let (_srv, source) = wasm_sourcemap_server("12_c_minimum_with_inline", |_url, _query| {
            json!([{
                "id": "app.other-build.wasm.map",
                "symbolType": "wasmsourcemap",
            }])
        });
        let debug_id = DebugId::from_str("3b5ea884827c57bdaf43d4aee910713c").unwrap();
        let source = SourceConfig::Sentry(Arc::new(source));

        let service = wasm_sourcemap_service(cache_dir.path().to_owned()).await;
        let handle = service
            .fetch_source_map(
                &ObjectId::from(debug_id),
                debug_id,
                Scope::Global,
                Arc::new([source]),
            )
            .await
            .expect("source map found");

        let map = handle.source_map().expect("cached source map parses");
        assert_eq!(
            map.debug_id(),
            Some(DebugId::from_str("c0ffee00c0ffee00c0ffee00c0ffee00").unwrap())
        );
    }
}
