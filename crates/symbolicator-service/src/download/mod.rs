//! Service which handles all downloading from multiple kinds of sources.
//!
//! The sources are described on
//! <https://getsentry.github.io/symbolicator/advanced/symbol-server-compatibility/>

use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize};
use std::time::{Duration, Instant};

use ::sentry::SentryFutureExt;
use futures::future::Either;
use futures::prelude::*;
use futures::stream::FuturesUnordered;
use reqwest::StatusCode;

use crate::caching::{CacheContents, CacheError};
use crate::cogs::{AppFeature, Cogs};
use crate::config::{Config, DownloadTimeouts};
use crate::download::deny_list::HostDenyList;
use crate::types::Scope;
use crate::utils::futures::{CancelOnDrop, SendFuture as _, m, measure};
use crate::utils::gcs::GcsError;
use crate::utils::http::ClientSettings;
use crate::utils::sentry::ConfigureScope;
use symbolicator_sources::{
    AzureRemoteFile, FilesystemRemoteFile, GcsRemoteFile, HttpRemoteFile, S3RemoteFile,
    SourceLocationIter,
};
pub use symbolicator_sources::{
    DirectoryLayout, FileType, ObjectId, ObjectType, RemoteFile, RemoteFileUri, SourceConfig,
    SourceFilters, SourceLocation,
};
use tokio::io::AsyncWriteExt;

mod azure;
mod compression;
mod deny_list;
mod destination;
mod fetch_file;
mod filesystem;
mod gcs;
mod http;
mod index;
mod partial;
mod s3;
pub mod sentry;
mod stream;

pub use self::destination::{Destination, MultiStreamDestination, WriteStream};
pub use self::fetch_file::fetch_file;
pub use self::stream::Download;
pub use index::SourceIndexService;

impl ConfigureScope for RemoteFile {
    fn to_scope(&self, scope: &mut ::sentry::Scope) {
        scope.set_tag("source.id", self.source_id());
        scope.set_tag("source.type", self.source_metric_key());
        scope.set_tag("source.is_public", self.is_public());
        scope.set_tag("source.uri", self.uri());
    }
}

impl CacheError {
    #[track_caller]
    fn download_error(error: &(dyn Error + 'static)) -> Self {
        let io_inner = error
            .downcast_ref::<std::io::Error>()
            .and_then(|error| error.get_ref())
            .and_then(|inner| inner.downcast_ref::<Self>());

        if let Some(err) = io_inner {
            return err.clone();
        }

        let mut error = error;
        while let Some(src) = error.source() {
            error = src;
        }

        let mut error_string = error.to_string();

        // Special-case a few error strings
        if error_string.contains("certificate verify failed") {
            error_string = "certificate verify failed".to_string();
        }

        if error_string.contains("SSL routines") {
            error_string = "SSL error".to_string();
        }

        Self::DownloadError(error_string)
    }

    #[track_caller]
    fn size_exceeded() -> Self {
        Self::Malformed("Maximum file size exceeded".to_owned())
    }
}

impl From<reqwest::Error> for CacheError {
    #[track_caller]
    fn from(error: reqwest::Error) -> Self {
        Self::download_error(&error)
    }
}

impl From<GcsError> for CacheError {
    #[track_caller]
    fn from(error: GcsError) -> Self {
        Self::DownloadError(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadLimits {
    pub timeouts: DownloadTimeouts,
    pub max_download_size: Option<u64>,
}

/// A service which can download files from a [`SourceConfig`].
///
/// The service is rather simple on the outside but will one day control
/// rate limits and the concurrency it uses.
#[derive(Debug)]
pub struct DownloadService {
    pub runtime: tokio::runtime::Handle,
    pub limits: DownloadLimits,
    // This client ideally would not accept and all users use the download service to download files.
    //
    // See also: <https://github.com/getsentry/symbolicator/pull/1928>.
    pub trusted_client: reqwest::Client,
    sentry: sentry::SentryDownloader,
    http: http::HttpDownloader,
    s3: s3::S3Downloader,
    gcs: gcs::GcsDownloader,
    azure: azure::AzureDownloader,
    fs: filesystem::FilesystemDownloader,
    host_deny_list: Option<HostDenyList>,
    connect_to_reserved_ips: bool,
    pub tmp_dir: Option<PathBuf>,
}

impl DownloadService {
    /// Creates a new downloader that runs all downloads in the given remote thread.
    pub fn new(config: &Config, runtime: tokio::runtime::Handle) -> Arc<Self> {
        let limits = DownloadLimits {
            timeouts: config.timeouts,
            max_download_size: config.max_download_size,
        };

        // |   client  | can connect to reserved IPs | accepts invalid SSL certs | compression
        // | ----------| ----------------------------|---------------------------|-------------
        // |  trusted  |             yes             |             no            |     yes
        // |   sentry  |             yes             |             no            |     no
        // | restrcted | according to config setting |             no            |     no
        // |  no ssl   | according to config setting |             yes           |     no
        let restricted_settings = ClientSettings {
            timeouts: limits.timeouts,
            connect_to_reserved_ips: config.connect_to_reserved_ips,
            accept_invalid_certs: false,
            compression: false,
        };
        let trusted_client = ClientSettings {
            connect_to_reserved_ips: true,
            compression: true,
            ..restricted_settings
        };
        let sentry_settings = ClientSettings {
            connect_to_reserved_ips: true,
            ..restricted_settings
        };
        let no_ssl_settings = ClientSettings {
            accept_invalid_certs: true,
            ..restricted_settings
        };

        let trusted_client = crate::utils::http::create_client(&trusted_client);
        let sentry_client = crate::utils::http::create_client(&sentry_settings);
        let http_restricted_client = crate::utils::http::create_client(&restricted_settings);
        let http_no_ssl_client = crate::utils::http::create_client(&no_ssl_settings);
        let s3_client = crate::utils::http::create_client(&restricted_settings);
        let gcs_client = crate::utils::http::create_client(&restricted_settings);
        let azure_client = crate::utils::http::create_client(&restricted_settings);

        let in_memory = &config.caches.in_memory;

        Arc::new(Self {
            runtime: runtime.clone(),
            limits,
            trusted_client,
            sentry: sentry::SentryDownloader::new(
                sentry_client,
                runtime,
                limits,
                in_memory,
                config.propagate_traces,
            ),
            http: http::HttpDownloader::new(http_restricted_client, http_no_ssl_client, limits),
            s3: s3::S3Downloader::new(s3_client, limits, in_memory.s3_client_capacity),
            gcs: gcs::GcsDownloader::new(gcs_client, limits, in_memory.gcs_token_capacity),
            azure: azure::AzureDownloader::new(
                azure_client,
                limits,
                in_memory.azure_token_capacity,
            ),
            fs: filesystem::FilesystemDownloader::new(),
            host_deny_list: config
                .deny_list_enabled
                .then_some(HostDenyList::from_config(config)),
            connect_to_reserved_ips: config.connect_to_reserved_ips,
            tmp_dir: config.tmp_dir(),
        })
    }

    /// Dispatches downloading of the given file to the appropriate source.
    async fn dispatch_download(&self, source: &RemoteFile) -> CacheContents<Download> {
        let source_name = source.source_metric_key();
        let result = retry(|| async {
            // XXX: we have to create the file here, as doing so outside in `download`
            // would run into borrow checker problems due to the `&mut`.
            let temp = crate::utils::fs::tempfile(self.tmp_dir.as_deref())?;
            let mut destination = tokio::fs::File::from_std(temp.reopen()?);
            let result = match source {
                RemoteFile::Attachment(source) => {
                    self.sentry
                        .download_attachment(source_name, source, &mut destination)
                        .await
                }
                RemoteFile::Sentry(source) => {
                    self.sentry
                        .download_source(source_name, source, &mut destination)
                        .await
                }
                RemoteFile::Http(source) => {
                    self.http
                        .download_source(source_name, source, &mut destination)
                        .await
                }
                RemoteFile::S3(source) => {
                    self.s3
                        .download_source(source_name, source, &mut destination)
                        .await
                }
                RemoteFile::Gcs(source) => {
                    self.gcs
                        .download_source(source_name, source, &mut destination)
                        .await
                }
                RemoteFile::Azure(source) => {
                    self.azure
                        .download_source(source_name, source, &mut destination)
                        .await
                }
                RemoteFile::Filesystem(source) => {
                    self.fs.download_source(source, &mut destination).await
                }
            };
            let _ = destination.flush().await;

            result.map(|compression| Download::new(temp, compression, self.limits))
        })
        .await;

        if let Err(err) = &result {
            tracing::debug!("File `{}` fetching failed: {}", source, err);
        } else {
            tracing::debug!("File `{}` fetched successfully", source);
        }

        result
    }

    /// Download a file from a source.
    ///
    /// This does not do any deduplication of requests, every requested file is freshly downloaded.
    ///
    /// The downloaded file is returned as a stream.
    pub async fn download(self: &Arc<Self>, source: RemoteFile) -> CacheContents<Download> {
        let host = source.host();

        let is_builtin_source = source.is_builtin();
        let source_metric_key = source.source_metric_key().to_string();
        // NOTE: This allow-lists every external non-http symbol server.
        // This includes S3, GCS, and builtin http symbol servers that might misbehave.
        // If we want to tighten that up to only allow-list the sentry internal source,
        // this should be `"sentry:project"` instead, as defined here:
        // <https://github.com/getsentry/sentry/blob/b27ef04df6ecbaa0a34a472f787a163ca8400cc0/src/sentry/lang/native/sources.py#L17>
        let source_can_be_blocked = source_metric_key == "http";

        if source_can_be_blocked
            && let Some(deny_list) = self.host_deny_list.as_ref()
            && let Some(reason) = deny_list.is_blocked(&host)
        {
            metric!(counter("service.download.blocked") += 1, "source" => source_metric_key.clone());
            return Err(deny_list.format_error(&host, &reason));
        }

        let timeout = self.limits.timeouts.max_download;
        let slf = self.clone();
        let job = async move { slf.dispatch_download(&source).await };
        let job = Cogs::global().measure_cpu_time(AppFeature::Downloads, None, job);
        let job = CancelOnDrop::new(self.runtime.spawn(job.bind_hub(::sentry::Hub::current())));
        let job = tokio::time::timeout(timeout, job);
        let job = measure("service.download", m::timed_result, job);

        let result = match job.await {
            // Timeout
            Err(_) => Err(CacheError::Timeout(timeout)),
            // Spawn error
            Ok(Err(_)) => Err(CacheError::InternalError),
            Ok(Ok(res)) => res,
        };

        if let Err(ref e @ (CacheError::DownloadError(_) | CacheError::Timeout(_))) = result {
            metric!(counter("service.download.failure") += 1, "source" => source_metric_key.clone());

            if source_metric_key == "sentry:project" {
                ::sentry::configure_scope(|scope| scope.set_tag("host", host.clone()));
                ::sentry::capture_error(e);
            }

            if let Some(ref deny_list) = self.host_deny_list
                && source_can_be_blocked
            {
                deny_list.register_failure(&source_metric_key, host, e);
            }
        }

        // Emit metrics about download result for internal sources
        if is_builtin_source {
            let status = match result {
                Ok(_) => "success",
                Err(CacheError::NotFound) => "notfound",
                Err(CacheError::PermissionDenied(_)) => "permissiondenied",
                Err(CacheError::Timeout(_)) => "timeout",
                Err(CacheError::DownloadError(_)) => "downloaderror",
                Err(CacheError::Malformed(_)) => "malformed",
                Err(CacheError::Unsupported(_)) => "unsupported",
                Err(CacheError::InternalError) => "internalerror",
            };
            metric!(counter("service.builtin_source.download") += 1, "source" => source_metric_key, "status" => status);
        }

        result
    }

    /// Whether this download service is allowed to connect to reserved ip addresses.
    pub fn can_connect_to_reserved_ips(&self) -> bool {
        self.connect_to_reserved_ips
    }
}

/// Returns all objects matching the [`ObjectId`] at the source.
///
/// Some sources, namely all the symbol servers, simply return the locations at which a
/// download attempt should be made without any guarantee the object is actually there.
///
/// If the source needs to be contacted to get matching objects this may fail and
/// returns a [`CacheError`].
///
/// Note that the `filetypes` argument is not more then a hint, not all source types
/// will respect this and they may return all DIFs matching the `object_id`.  After
/// downloading you may still need to filter the files.
pub async fn list_files(
    downloader: &DownloadService,
    source_index_svc: &SourceIndexService,
    sources: &[SourceConfig],
    filetypes: &[FileType],
    object_id: &ObjectId,
) -> Vec<RemoteFile> {
    let mut remote_files = vec![];

    macro_rules! check_source {
        ($source:ident => $file_ty:ty, $index:expr) => {{
            let mut iter =
                SourceLocationIter::new(&$source.files, filetypes, $index, object_id).peekable();
            if iter.peek().is_none() {
                // TODO: create a special "no file on source" `RemoteFile`?
            } else {
                remote_files.extend(iter.map(|loc| <$file_ty>::new($source.clone(), loc).into()))
            }
        }};
    }

    for source in sources {
        let index = source_index_svc.fetch_index(Scope::Global, source).await;
        match source {
            SourceConfig::Sentry(cfg) => {
                let future = downloader
                    .sentry
                    .list_files(cfg.clone(), object_id, filetypes);

                match future.await {
                    Ok(files) => remote_files.extend(files),
                    Err(error) => {
                        let error: &dyn std::error::Error = &error;
                        tracing::error!(error, "Failed to fetch file list");
                        // TODO: create a special "finding files failed" `RemoteFile`?
                    }
                }
            }
            SourceConfig::Http(cfg) => {
                let mut iter =
                    SourceLocationIter::new(&cfg.files, filetypes, index.as_ref(), object_id)
                        .peekable();
                if iter.peek().is_none() {
                    // TODO: create a special "no file on source" `RemoteFile`?
                } else {
                    remote_files.extend(iter.map(|loc| {
                        let mut file = HttpRemoteFile::new(cfg.clone(), loc);

                        // This is a special case for Portable PDB files that, when requested
                        // from the NuGet symbol server need a special `SymbolChecksum` header.
                        if let Some(checksum) = object_id.debug_checksum.as_ref() {
                            file.headers
                                .0
                                .insert("SymbolChecksum".into(), checksum.into());
                        }

                        file.into()
                    }))
                }
            }
            SourceConfig::S3(cfg) => check_source!(cfg => S3RemoteFile, index.as_ref()),
            SourceConfig::Gcs(cfg) => check_source!(cfg => GcsRemoteFile, index.as_ref()),
            SourceConfig::Azure(cfg) => check_source!(cfg => AzureRemoteFile, index.as_ref()),
            SourceConfig::Filesystem(cfg) => {
                check_source!(cfg => FilesystemRemoteFile, index.as_ref())
            }
        }
    }
    remote_files
}

/// Try to run a future up to 3 times with 20 millisecond delays on failure.
pub async fn retry<G, F, T>(task_gen: G) -> CacheContents<T>
where
    G: Fn() -> F,
    F: Future<Output = CacheContents<T>>,
{
    let mut tries = 0;
    loop {
        tries += 1;
        let result = task_gen().await;

        // its highly unlikely we get a different result when retrying these
        let should_not_retry = matches!(
            result,
            Ok(_) | Err(CacheError::NotFound | CacheError::PermissionDenied(_))
        );

        if should_not_retry || tries >= 3 {
            break result;
        }

        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// An error handler is used for converting download errors to [`CacheError`].
trait ErrorHandler: Sync {
    fn handle(
        &self,
        source: &str,
        response: SymResponse<'_>,
    ) -> impl Future<Output = CacheError> + Send;
}

/// Download the source with a HTTP request.
///
/// This is common functionality used by many downloaders.
async fn download_reqwest(
    source_name: &str,
    builder: reqwest::RequestBuilder,
    limits: &DownloadLimits,
    destination: impl Destination,
    error_handler: &impl ErrorHandler,
) -> CacheContents<compression::Compression> {
    let (client, request) = builder.build_split();
    let request = request?;

    // A non-get request or a request with a body is not supported for partial downloads.
    let destination = match request.method() == reqwest::Method::GET && request.body().is_none() {
        true => destination.try_into_streams().await,
        false => Err(destination),
    };

    let measure = MeasureSourceDownloadGuard::new(
        "source.download.body",
        source_name,
        limits.max_download_size.unwrap_or(u64::MAX),
    );
    let request = SymRequest {
        source_name,
        request,
        client,
        limits,
        measure: &measure,
    };

    let result = match destination {
        Ok(destination) => {
            do_download_reqwest_range(request, destination, error_handler)
                .send()
                .await
        }
        Err(destination) => {
            let destination = std::pin::pin!(destination.into_write());
            do_download_reqwest(request, true, destination, error_handler)
                .send()
                .await
        }
    };

    if let Err(err) = &result {
        tracing::debug!(
            error = err as &dyn std::error::Error,
            source_name = source_name,
            "failed to download file"
        );
    }

    measure.done(&result);

    result
}

/// Downloads a remote resource into `destination` using multiple concurrent range requests.
///
/// If the server does not support range requests, the function will fallback to a normal
/// non-concurrent download of the resource.
///
/// Invariant: the passed `request` must be cloneable (contain no body).
async fn do_download_reqwest_range(
    request: SymRequest<'_>,
    mut destination: impl MultiStreamDestination,
    error_handler: &impl ErrorHandler,
) -> CacheContents<compression::Compression> {
    let source = request.to_source();

    let response = request
        .try_clone()
        // Cloning should never fail, it is an invariant of the function,
        // which was validated before.
        .ok_or(CacheError::InternalError)?
        // Supply the initial range.
        //
        // If the server does not support range requests it will give us the full file contents.
        .with_range(partial::initial_range())
        .execute()
        .await?;

    macro_rules! incr {
        ($status:literal) => {{
            metric!(
                counter("download.range_request.initial") += 1,
                "source" => request.source_name.to_owned(),
                "status" => $status,
            );
        }};
    }

    let content_range = response.content_range();
    let is_full_response = content_range.as_ref().is_none_or(
        |content_range| matches!(content_range, Ok(content_range) if content_range.is_full_range()),
    );

    match content_range {
        // Server returned the full contents in a single response, either because it doesn't support
        // range requests or the returned range contains the full contents already.
        _ if response.status().is_success() && is_full_response => {
            match content_range {
                None => incr!("no_content_range"),
                Some(_) => incr!("full_range"),
            };
            // The no content range case must be handled here, the full range does not necessarily,
            // this is handled fine by the concurrent range download path, _but_ we've seen that
            // a small fraction of HTTP servers respond with a range which is too small. The concurrent
            // range code path must ensure each individual downloaded part matches the advertised
            // range. Therefor responses from these servers would fail. If we instead use this code-path
            // to download the entire response, we can ignore the invalid range.
            tracing::trace!("Success hitting `{source}`, server returned the full contents");

            let destination = std::pin::pin!(destination.into_write());
            response.download(true, destination).await
        }
        None if response.status() == StatusCode::RANGE_NOT_SATISFIABLE => {
            incr!("range_not_satisfiable");
            // This case should never happen, since our initial request is always a valid request,
            // when this happens, just retry without a range header and log the error for investigation.
            tracing::debug!(
                source_name = request.source_name,
                source = source,
                "initial partial request was rejected with 416, range not satisfiable"
            );
            drop(response);

            let destination = std::pin::pin!(destination.into_write());
            do_download_reqwest(request, true, destination, error_handler).await
        }
        // Server returned some generic error, we need to bubble it up.
        None => {
            incr!("error");
            Err(error_handler.handle(&source, response).await)
        }
        // Malformed range header.
        Some(Err(err)) => {
            incr!("invalid_range");
            // This case can happen if the server returns an invalid header or a header which does
            // not specify the total length of the resource, in which case we cancel the original
            // request and just retry without a range request.
            //
            // Either way, we do not expect this to happen.
            tracing::debug!(
                error = &err as &dyn std::error::Error,
                source_name = request.source_name,
                source = source,
                "server returned an invalid range"
            );
            drop(response);

            let destination = std::pin::pin!(destination.into_write());
            do_download_reqwest(request, true, destination, error_handler).await
        }
        // Server indicates it supports ranges.
        Some(Ok(content_range)) => {
            incr!("successful_range");
            tracing::trace!(
                "Successfully requested an initial range {content_range} from `{source}`"
            );

            // This would technically not be necessary, the following code would handle this case
            // correctly. Due to a bug, existing HTTP servers may return a `Content-Length` of `1`,
            // even if the `Content-Range` indicates that there is no body.
            //
            // `Reqwest` will then attempt to validate the body against the specified
            // `Content-Length` and return an error, because the body finished too early (no bytes).
            //
            // Exit early here if the total size of the file is `0`, we know there is not supposed
            // to be any content, anyways.
            //
            // See also:
            //  - https://github.com/seanmonstar/reqwest/issues/1559
            //  - https://github.com/tower-rs/tower-http/pull/556
            if content_range.total_size == 0 {
                return Ok(compression::Compression::Identity);
            }

            if content_range.total_size > response.measure.max_bytes_transferred {
                return Err(CacheError::size_exceeded());
            }

            destination.set_size(content_range.total_size).await?;

            let mut futures = FuturesUnordered::new();

            let compression = response.compression()?;
            let head =
                response.download(false, destination.stream(0, content_range.range().size()));

            futures.push(Either::Left(head.send()));

            for range in partial::split(content_range) {
                let request = request
                    .try_clone()
                    .ok_or(CacheError::InternalError)?
                    .with_range(range);

                let destination = destination.stream(range.start, range.size());
                let partial =
                    do_download_reqwest(request, false, destination, error_handler).send();
                futures.push(Either::Right(partial));
            }

            request.measure.set_streams(futures.len());

            while futures.try_next().await?.is_some() {}
            drop(futures);

            let _ = destination.flush().await;

            Ok(compression)
        }
    }
}

/// Downloads the requested resource with a single download request into the `destination`.
async fn do_download_reqwest(
    request: SymRequest<'_>,
    should_decompress: bool,
    destination: impl WriteStream,
    error_handler: &impl ErrorHandler,
) -> CacheContents<compression::Compression> {
    let source = request.to_source();
    let response = request.execute().await?;

    let status = response.status();
    if status.is_success() {
        tracing::trace!("Success hitting `{source}`");
        response.download(should_decompress, destination).await
    } else {
        Err(error_handler.handle(&source, response).await)
    }
}

/// Converts a response to an error.
///
/// This error handler uses the HTTP status code to infer the [`CacheError`],
/// this works for any HTTP request, but does not consider API specific responses.
pub struct GenericErrorHandler;

impl GenericErrorHandler {
    /// Converts an unsuccessful HTTP response to a [`CacheError`].
    pub async fn handle_status(source: &str, status: reqwest::StatusCode) -> CacheError {
        debug_assert!(!status.is_success());

        if matches!(status, StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED) {
            tracing::debug!("Insufficient permissions to download `{source}`: {status}",);

            // TODO: figure out if we can log/return the whole response text
            // let details = response.text().await?;
            let details = status.to_string();

            CacheError::PermissionDenied(details)
        } else if status.is_client_error() {
            // If it's a client error, chances are it's a 404.
            tracing::debug!("Unexpected client error status code from `{source}`: {status}",);

            CacheError::NotFound
        } else if status == StatusCode::FOUND {
            tracing::debug!(
                "Potential login page detected when downloading from `{source}`: {status}",
            );

            CacheError::PermissionDenied("Potential login page detected".to_string())
        } else {
            tracing::debug!("Unexpected status code from `{source}`: {status}");

            let details = status.to_string();
            CacheError::DownloadError(details)
        }
    }
}

impl ErrorHandler for GenericErrorHandler {
    async fn handle(&self, source: &str, response: SymResponse<'_>) -> CacheError {
        let status = response.status();

        // Arbitrary threshold which seems reasonable to download and add to the Sentry context.
        const MAX_DEBUG_RESPONSE_BODY: u64 = 10 * 1024;

        if let Ok(details) = response.bytes(MAX_DEBUG_RESPONSE_BODY).await {
            let details = String::from_utf8_lossy(&details);
            ::sentry::configure_scope(|scope| {
                scope.set_extra(
                    "reqwest_response_body",
                    ::sentry::protocol::Value::String(details.into_owned()),
                );
            });
        };

        Self::handle_status(source, status).await
    }
}

/// A HTTP request Symbolicator wants to make.
struct SymRequest<'a> {
    source_name: &'a str,
    request: reqwest::Request,
    client: reqwest::Client,
    limits: &'a DownloadLimits,
    measure: &'a MeasureSourceDownloadGuard<'a>,
}

impl<'a> SymRequest<'a> {
    /// Returns the source location for debugging purposes.
    fn to_source(&self) -> String {
        self.request.url().to_string()
    }

    /// Applies a [`partial::Range`] to the request.
    fn with_range(mut self, range: partial::Range) -> Self {
        let header = reqwest::header::HeaderValue::from_str(&range.to_string())
            .expect("the range header to be a always valid");

        let headers = self.request.headers_mut();
        headers.insert(reqwest::header::RANGE, header);

        self
    }

    /// Attempts to clone the request.
    ///
    /// This will fail if the request contains a body which cannot be cloned.
    /// See also: [`reqwest::Request::try_clone`].
    fn try_clone(&self) -> Option<Self> {
        Some(Self {
            source_name: self.source_name,
            request: self.request.try_clone()?,
            client: self.client.clone(),
            limits: self.limits,
            measure: self.measure,
        })
    }

    /// Executes the request and returns the corresponding [`SymResponse`].
    #[tracing::instrument(skip(self), fields(source_name = self.source_name))]
    async fn execute(mut self) -> CacheContents<SymResponse<'a>> {
        use reqwest::header::ACCEPT_ENCODING;

        if !self.request.headers().contains_key(ACCEPT_ENCODING) {
            self.request
                .headers_mut()
                .insert(ACCEPT_ENCODING, compression::Compression::accept_encoding());
        }

        let request = self.client.execute(self.request);
        let request = tokio::time::timeout(self.limits.timeouts.head, request);
        // Use a separate measure for the head request.
        //
        // We're only interested in the total combined throughput of all concurrent requests.
        // The head requests can still be tracked individually.
        let request = measure_connect_time(self.source_name, request);

        let response = request.await.map_err(|_| {
            tracing::warn!(
                timeout = %humantime::format_duration(self.limits.timeouts.head),
                "HEAD request timed out"
            );
            CacheError::Timeout(self.limits.timeouts.head)
        })??;

        if let Some(total_size) = Self::total_size(&response) {
            self.measure.set_size(total_size);
        }

        let headers: ::sentry::protocol::value::Map<_, ::sentry::protocol::Value> = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.into())))
            .collect();

        ::sentry::configure_scope(|scope| {
            scope.set_extra(
                "reqwest_response_headers",
                ::sentry::protocol::Value::Object(headers),
            );
        });

        Ok(SymResponse {
            measure: self.measure,
            response,
        })
    }

    /// Returns the total size of the file on the server, if known.
    ///
    /// If the response contains a range, we take its total length as
    /// authoritative. Otherwise, we try the content length header.
    fn total_size(response: &reqwest::Response) -> Option<u64> {
        if let Some(range) = partial::BytesContentRange::from_response(response) {
            return Some(range.ok()?.total_size);
        }

        response
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)?
            .to_str()
            .ok()?
            .parse()
            .ok()
    }
}

/// A HTTP response Symbolicator received.
struct SymResponse<'a> {
    measure: &'a MeasureSourceDownloadGuard<'a>,
    response: reqwest::Response,
}

impl SymResponse<'_> {
    /// Returns the [`StatusCode`] of the response.
    fn status(&self) -> StatusCode {
        self.response.status()
    }

    /// Returns the content range, the server replied with.
    fn content_range(
        &self,
    ) -> Option<Result<partial::BytesContentRange, partial::InvalidBytesRange>> {
        partial::BytesContentRange::from_response(&self.response)
    }

    fn compression(&self) -> CacheContents<compression::Compression> {
        compression::Compression::from_headers(self.response.headers()).map_err(Into::into)
    }

    /// Downloads the resource into `destination`, applying timeouts.
    ///
    /// If `should_decompress` is `true` the response body is decompressed before being
    /// written to `destination`.
    ///
    /// Returns the decompression the bytes written to `destination` are compressed with.
    /// When `should_decompress` is `true`, this is always the identity compression,
    /// otherwise returns the compression as contained in the HTTP response.
    async fn download(
        self,
        should_decompress: bool,
        mut destination: impl WriteStream,
    ) -> CacheContents<compression::Compression> {
        let measure = self.measure;
        let (compression, mut body) = self.bytes_stream(should_decompress)?;

        // Transfer the contents, into the destination and track progress.
        while let Some(chunk) = body.next().await.transpose()? {
            measure.add_bytes_transferred(chunk.len() as u64)?;
            destination.write_all(chunk).await?;
        }

        Ok(compression)
    }

    /// Get the full response body up to `max_size` bytes.
    async fn bytes(self, max_size: u64) -> CacheContents<bytes::Bytes> {
        let (_, mut stream) = self.bytes_stream(true)?;
        let mut buf = bytes::BytesMut::new();

        while let Some(chunk) = stream.try_next().await? {
            if chunk.len() as u64 > max_size - buf.len() as u64 {
                return Err(CacheError::size_exceeded());
            }
            buf.extend_from_slice(&chunk);
        }

        Ok(buf.freeze())
    }

    /// Returns a bytes stream of the response and its compression.
    ///
    /// If `should_decompress` is `true` then the response body is decompressed and the returned compression
    /// is [`compression::Compression::Identity`].
    fn bytes_stream(
        self,
        should_decompress: bool,
    ) -> CacheContents<(
        compression::Compression,
        impl Stream<Item = CacheContents<bytes::Bytes>>,
    )> {
        let (final_compression, decompress_with) = {
            let compression = self.compression()?;
            // Now this will overwrite the compression set on the measure guard if it was already
            // set for concurrent range requests, but that's okay, in this case the compression
            // must be the same for all individual requests.
            //
            // It is also much less error prone to track the compression in a central place here
            // instead of trying to capture it on the caller side.
            self.measure.set_compression(compression);

            match should_decompress {
                true => (compression::Compression::Identity, compression),
                false => (compression, compression::Compression::Identity),
            }
        };

        let body = self
            .response
            .bytes_stream()
            .map_err(|err| CacheError::download_error(&err));

        let body = match decompress_with {
            // No compression -> no need to go through the decompression layer dance.
            compression::Compression::Identity => Either::Left(
                body.inspect_ok(|chunk| self.measure.add_raw_bytes_transferred(chunk.len() as u64)),
            ),
            _ => {
                let body = tokio_util::io::StreamReader::new(
                    body.map_err(std::io::Error::other).inspect_ok(|chunk| {
                        self.measure.add_raw_bytes_transferred(chunk.len() as u64)
                    }),
                );
                let body = decompress_with.decompress(body);
                // Unfortunately we need to convert back to a `Stream` here, because `WriteStream`
                // requires an owned `Buf`. This is roughly equivalent to what reqwest does internally.
                let body = tokio_util::io::ReaderStream::new(body)
                    .map_err(|err| CacheError::download_error(&err));
                Either::Right(body)
            }
        };

        Ok((final_compression, body))
    }
}

/// State of the [`MeasureSourceDownloadGuard`].
#[derive(Clone, Copy, Debug)]
enum MeasureState {
    /// The future is not ready.
    Pending,
    /// The future has terminated with a status.
    Done(&'static str),
}

/// A guard to [`measure`] the amount of time it takes to download a source and limit the download size.
/// This guard is also capable of calculating and reporting the throughput of the connection.
///
/// # Metrics emitted
/// - `download_duration` is always emitted.
/// - If `bytes_transferred` is set:
///   - `download_size` (number of bytes transferred)
///   - `download_throughput` (number of bytes transferred/ time taken to complete)
/// - If `raw_bytes_transferred` is set:
///   - `download_size_raw` (number of raw bytes transferred)
///   - `download_throughput_raw` (number of raw bytes transferred/ time taken to complete)
/// - If `size` is also set:
///   - `download_ratio` (number of raw bytes transferred / size)
///
/// # `bytes_transferred` vs `raw_bytes_transferred`
/// `raw_bytes_transferred` is the number of bytes transferred before decompression, i.e.
/// what we actually received over the connection. This is used in the calculation of the
/// download ratio because the only size we know is the compressed size sent by the server.
///
/// `bytes_transferred` is the size _after_ decompression. This is the size that matters for
/// size limits, because decompressed files are what we actually store.
///
/// If the source file isn't compressed then the two values coincide.
pub struct MeasureSourceDownloadGuard<'a> {
    state: MeasureState,
    task_name: &'a str,
    source_name: &'a str,
    creation_time: Instant,
    bytes_transferred: AtomicU64,
    max_bytes_transferred: u64,
    raw_bytes_transferred: AtomicU64,
    streams: AtomicUsize,
    compression: AtomicU8,
    size: AtomicU64,
}

impl<'a> MeasureSourceDownloadGuard<'a> {
    /// Creates a new measure guard for downloading a source.
    pub fn new(task_name: &'a str, source_name: &'a str, max_bytes_transferred: u64) -> Self {
        Self {
            state: MeasureState::Pending,
            task_name,
            source_name,
            bytes_transferred: AtomicU64::new(0),
            max_bytes_transferred,
            raw_bytes_transferred: AtomicU64::new(0),
            creation_time: Instant::now(),
            streams: AtomicUsize::new(0),
            compression: AtomicU8::new(u8::MAX),
            size: AtomicU64::new(0),
        }
    }

    /// Sets the amount of concurrent streams used for the download.
    ///
    /// This value will be used as a tag for the emitted metrics.
    pub fn set_streams(&self, num_streams: usize) {
        self.streams
            .store(num_streams, std::sync::atomic::Ordering::Relaxed);
    }

    /// Set the total size of the file being downloaded (before decompression).
    ///
    /// This value will be used to compute the `download_ratio` metric.
    pub fn set_size(&self, size: u64) {
        self.size.store(size, std::sync::atomic::Ordering::Relaxed)
    }

    pub fn set_compression(&self, compression: compression::Compression) {
        let compression = match compression {
            compression::Compression::Identity => 0,
            compression::Compression::Brotli => 1,
            compression::Compression::Deflate => 2,
            compression::Compression::Gzip => 3,
            compression::Compression::Zstd => 4,
        };
        self.compression
            .store(compression, std::sync::atomic::Ordering::Relaxed);
    }

    /// A checked add to the amount of bytes transferred during the download.
    ///
    /// If the added bytes would cause the download to exceed the configured maximum
    /// size, this returns `CacheError::Malformed.`
    ///
    /// This value will be emitted when the download's future is completed or cancelled.
    pub fn add_bytes_transferred(&self, additional_bytes: u64) -> CacheContents {
        self.bytes_transferred
            .fetch_add(additional_bytes, std::sync::atomic::Ordering::Relaxed);

        if self
            .bytes_transferred
            .load(std::sync::atomic::Ordering::Relaxed)
            > self.max_bytes_transferred
        {
            return Err(CacheError::size_exceeded());
        }

        Ok(())
    }

    pub fn add_raw_bytes_transferred(&self, additional_bytes: u64) {
        self.raw_bytes_transferred
            .fetch_add(additional_bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// Marks the download as terminated.
    pub fn done<T, E>(mut self, reason: &Result<T, E>) {
        self.state = MeasureState::Done(m::result(reason));
    }
}

impl Drop for MeasureSourceDownloadGuard<'_> {
    fn drop(&mut self) {
        let status = match self.state {
            MeasureState::Pending => "canceled",
            MeasureState::Done(status) => status,
        };

        let streams = (*self.streams.get_mut()).to_string();

        let compression = match *self.compression.get_mut() {
            0 => "identity",
            1 => "brotli",
            2 => "deflate",
            3 => "gzip",
            4 => "zstd",
            _ => "unknown",
        };

        let duration = self.creation_time.elapsed();
        metric!(
            timer("download_duration") = duration,
            "task_name" => self.task_name.to_owned(),
            "status" => status.to_owned(),
            "source" => self.source_name.to_owned(),
            "streams" => streams.clone(),
            "compression" => compression,
        );

        let bytes_transferred = *self.bytes_transferred.get_mut();
        if bytes_transferred > 0 {
            // Times are recorded in milliseconds, so match that unit when calculating throughput,
            // recording a byte / ms value.
            // This falls back to the throughput being equivalent to the amount of bytes transferred
            // if the duration is zero, or there are any conversion errors.
            let throughput = (bytes_transferred as u128)
                .checked_div(duration.as_millis())
                .and_then(|t| t.try_into().ok())
                .unwrap_or(bytes_transferred);

            metric!(
                distribution("download_throughput") = throughput as f64,
                "task_name" => self.task_name.to_owned(),
                "status" => status.to_owned(),
                "source" => self.source_name.to_owned(),
                "streams" => streams.clone(),
                "compression" => compression,
            );

            metric!(
                distribution("download_size") = bytes_transferred as f64,
                "task_name" => self.task_name.to_owned(),
                "status" => status.to_owned(),
                "source" => self.source_name.to_owned(),
                "streams" => streams.clone(),
                "compression" => compression,
            );
        }

        let raw_bytes_transferred = *self.raw_bytes_transferred.get_mut();
        if raw_bytes_transferred > 0 {
            let throughput = (raw_bytes_transferred as u128)
                .checked_div(duration.as_millis())
                .and_then(|t| t.try_into().ok())
                .unwrap_or(raw_bytes_transferred);

            metric!(
                distribution("download_throughput_raw") = throughput as f64,
                "task_name" => self.task_name.to_owned(),
                "status" => status.to_owned(),
                "source" => self.source_name.to_owned(),
                "streams" => streams.clone(),
                "compression" => compression,
            );

            metric!(
                distribution("download_size_raw") = raw_bytes_transferred as f64,
                "task_name" => self.task_name.to_owned(),
                "status" => status.to_owned(),
                "source" => self.source_name.to_owned(),
                "streams" => streams.clone(),
                "compression" => compression,
            );
        }

        let size = *self.size.get_mut();
        if size > 0 {
            metric!(
                distribution("download_ratio") = raw_bytes_transferred as f64 / size as f64,
                "task_name" => self.task_name.to_owned(),
                "status" => status.to_owned(),
                "source" => self.source_name.to_owned(),
                "streams" => streams,
                "compression" => compression,
            );
        }

        if matches!(self.state, MeasureState::Pending) {
            let completion = (raw_bytes_transferred as f64) / (size as f64);
            let completion = completion.is_finite().then_some(completion);
            tracing::warn!(
                completion,
                transferred = raw_bytes_transferred,
                size,
                "download timed out"
            );
        }
    }
}

/// Measures the timing of a download-connection attempt and reports metrics as a distribution.
///
/// This function reports a single metric corresponding to the task name. This metric is reported
/// regardless of the future's return value.
///
/// A tag with the source name is also added to the metric, in addition to a tag recording the
/// status of the future.
pub fn measure_connect_time<'a, F, T, E>(
    source_name: &'a str,
    request: F,
) -> impl Future<Output = F::Output> + 'a
where
    F: 'a + Future<Output = Result<T, E>>,
{
    let guard = MeasureSourceDownloadGuard::new("source.download.connect", source_name, u64::MAX);
    async move {
        let output = request.await;
        guard.done(&output);
        output
    }
}

#[allow(clippy::disallowed_methods)]
#[cfg(test)]
mod tests {
    // Actual implementation is tested in the sub-modules, this only needs to
    // ensure the service interface works correctly.

    use axum::extract::State;
    use axum::http::{HeaderMap, Response, StatusCode, header};
    use axum::routing::get;
    use symbolicator_sources::{HttpSourceConfig, SourceId};
    use symbolicator_test::fixture;
    use tokio::io::AsyncReadExt;

    use super::*;

    use crate::{
        caching::{Caches, SharedCacheService},
        test,
    };

    fn config() -> Config {
        Config {
            connect_to_reserved_ips: true,
            ..Config::default()
        }
    }

    async fn download(location: &'static str) -> tempfile::NamedTempFile {
        let (_srv, source) = test::symbol_server();
        let file_source = match source {
            SourceConfig::Http(source) => {
                HttpRemoteFile::new(source, SourceLocation::new(location)).into()
            }
            _ => panic!("unexpected source"),
        };

        let service = DownloadService::new(&config(), tokio::runtime::Handle::current());

        let mut temp_file = tempfile::NamedTempFile::new().unwrap();
        service
            .download(file_source)
            .await
            .unwrap()
            .materialize_into(&mut temp_file)
            .await
            .unwrap();

        temp_file
    }

    #[tokio::test]
    async fn test_download_small() {
        test::setup();

        let file = download("hello.txt").await;
        let content = std::fs::read_to_string(file.path()).unwrap();
        assert_eq!(content, "hello world\n")
    }

    /// This test requests a much larger file than [`test_download`], which will initiate a
    /// concurrent download on platforms which support it.
    #[tokio::test]
    async fn test_download_large() {
        test::setup();

        let file = download("7f/883fcdc55336d0a809b0150f09500b.debug").await;
        let content = std::fs::read(file.path()).unwrap();

        let expected =
            std::fs::read(fixture("symbols/7f/883fcdc55336d0a809b0150f09500b.debug")).unwrap();

        assert_eq!(content, expected);
    }

    /// Another download, but this time the server does not respond with a `Content-Range` header.
    ///
    /// This test is using the `garbage_data/` endpoint provided by the test framework,
    /// which is just a simple axum handler, which does not implement `Range` requests,
    /// unlike the `symbols/` endpoint.
    #[tokio::test]
    async fn test_download_missing_content_range() {
        test::setup();

        let server = test::Server::new();

        let source = Arc::new(HttpSourceConfig {
            id: SourceId::new("local"),
            url: server.url("/garbage_data/"),
            headers: Default::default(),
            files: Default::default(),
            accept_invalid_certs: false,
        });
        let file_source = HttpRemoteFile::new(source, SourceLocation::new("hello_world")).into();

        let service = DownloadService::new(&config(), tokio::runtime::Handle::current());
        let mut file = tempfile::NamedTempFile::new().unwrap();
        service
            .download(file_source)
            .await
            .unwrap()
            .materialize_into(&mut file)
            .await
            .unwrap();

        let content = std::fs::read_to_string(file.path()).unwrap();

        assert_eq!(content, "hello_world");
    }

    #[tokio::test]
    async fn test_list_files() {
        test::setup();

        let source = test::local_source();
        let objid = ObjectId {
            code_id: Some("5ab380779000".parse().unwrap()),
            code_file: Some("C:\\projects\\breakpad-tools\\windows\\Release\\crash.exe".into()),
            debug_id: Some("3249d99d-0c40-4931-8610-f4e4fb0b6936-1".parse().unwrap()),
            debug_file: Some("C:\\projects\\breakpad-tools\\windows\\Release\\crash.pdb".into()),
            debug_checksum: None,
            object_type: ObjectType::Pe,
        };

        let config = Config::default();
        let caches = Caches::from_config(&config).unwrap();
        let shared_cache = SharedCacheService::new(None, tokio::runtime::Handle::current());
        let svc = DownloadService::new(&config, tokio::runtime::Handle::current());
        let source_index_svc =
            SourceIndexService::new(caches.source_index, shared_cache, Arc::clone(&svc));
        let file_list = list_files(
            &svc,
            &source_index_svc,
            std::slice::from_ref(&source),
            FileType::all(),
            &objid,
        )
        .await;

        assert!(!file_list.is_empty());
        let item = &file_list[0];
        assert_eq!(item.source_id(), source.id());
    }

    #[tokio::test]
    async fn test_download_compressed_ranges() {
        test::setup();

        let minidump = symbolicator_test::read_fixture("windows.dmp");
        let compressed = Arc::new(zstd::bulk::compress(&minidump, 0).unwrap());
        assert!(compressed.len() > partial::initial_range().size() as usize);

        async fn serve_range(
            State(compressed): State<Arc<Vec<u8>>>,
            headers: HeaderMap,
        ) -> Response<axum::body::Body> {
            let Some(range) = headers.get(header::RANGE) else {
                unreachable!("range header expected");
            };

            let range = range.to_str().unwrap().strip_prefix("bytes=").unwrap();
            let (start, end) = range.split_once('-').unwrap();
            let start = start.parse::<usize>().unwrap();
            let end = end.parse::<usize>().unwrap().min(compressed.len() - 1);
            let body = compressed[start..=end].to_vec();

            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{}", compressed.len()),
                )
                .header(header::CONTENT_ENCODING, "zstd")
                .body(body.into())
                .unwrap()
        }

        let server = test::Server::with_router(
            axum::Router::new()
                .route("/file", get(serve_range))
                .with_state(compressed),
        );

        let source = Arc::new(HttpSourceConfig {
            id: SourceId::new("local"),
            url: server.url("/"),
            headers: Default::default(),
            files: Default::default(),
            accept_invalid_certs: false,
        });
        let remote_file = HttpRemoteFile::new(source, SourceLocation::new("file")).into();
        let service = DownloadService::new(&config(), tokio::runtime::Handle::current());

        let mut downloaded = Vec::new();
        let mut download = service.download(remote_file).await.unwrap().into_read();
        download.read_to_end(&mut downloaded).await.unwrap();

        assert_eq!(downloaded, minidump);
        assert!(server.accesses() > 1);
    }

    #[tokio::test]
    async fn test_download_full_content_range() {
        test::setup();

        async fn serve_full_range(headers: HeaderMap) -> Response<axum::body::Body> {
            assert!(headers.contains_key(header::RANGE));

            let contents = b"hello world".to_vec();

            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes 0-{}/{}", contents.len() - 1, contents.len()),
                )
                .body(contents.into())
                .unwrap()
        }

        let server =
            test::Server::with_router(axum::Router::new().route("/file", get(serve_full_range)));

        let source = Arc::new(HttpSourceConfig {
            id: SourceId::new("local"),
            url: server.url("/"),
            headers: Default::default(),
            files: Default::default(),
            accept_invalid_certs: false,
        });
        let remote_file = HttpRemoteFile::new(source, SourceLocation::new("file")).into();
        let service = DownloadService::new(&config(), tokio::runtime::Handle::current());

        let mut downloaded = Vec::new();
        let mut download = service.download(remote_file).await.unwrap().into_read();
        download.read_to_end(&mut downloaded).await.unwrap();

        assert_eq!(downloaded, b"hello world");
        assert_eq!(server.accesses(), 1);
    }

    #[tokio::test]
    async fn test_restricted_ip_redirect() {
        let service = DownloadService::new(&Config::default(), tokio::runtime::Handle::current());

        let ipv4_source = HttpSourceConfig {
            id: SourceId::new("redirect-source"),
            url: "https://redirectmeto.com/http://127.0.0.1:1/tri/"
                .parse()
                .unwrap(),
            headers: Default::default(),
            files: Default::default(),
            accept_invalid_certs: false,
        };

        let ipv4_file =
            HttpRemoteFile::new(Arc::new(ipv4_source), SourceLocation::new("test_file"));

        match service.download(ipv4_file.into()).await {
            Ok(_) => panic!(),
            Err(e) => {
                assert_eq!(
                    e,
                    CacheError::DownloadError("destination is restricted".to_owned())
                );
            }
        }

        let ipv6_source = HttpSourceConfig {
            id: SourceId::new("redirect-source"),
            // Example IPV6 address from Wikipedia. Our filter blanket blocks all V6 addresses,
            // so this should work for any random address.
            url: "https://redirectmeto.com/http://[2001:0db8:85a3:0000:0000:8a2e:0370:7334]:1/tri/"
                .parse()
                .unwrap(),
            headers: Default::default(),
            files: Default::default(),
            accept_invalid_certs: false,
        };

        let ipv6_file =
            HttpRemoteFile::new(Arc::new(ipv6_source), SourceLocation::new("test_file"));

        match service.download(ipv6_file.into()).await {
            Ok(_) => panic!(),
            Err(e) => {
                assert_eq!(
                    e,
                    CacheError::DownloadError("destination is restricted".to_owned())
                );
            }
        }
    }
}
