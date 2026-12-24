use serde::{Deserialize, Serialize};
use symbolicator_native::interface::AttachmentFile;
use symbolicator_service::utils::{hex::HexValue, sentry::ConfigureScope};

use crate::{
    endpoints::{
        ResponseError,
        symbolicate_any::SymbolicationRequest,
        tools::{CommonError, InvokeResponse, ToolError},
    },
    service::{RequestQueryParams, RequestService},
};

const INVOCATION_TIMEOUT_SECONDS: u64 = 100;

const MAX_RANGE_SIZE: usize = 64 * 1024;

/// The payload for a GetMemoryRange request.
#[derive(Deserialize)]
pub struct Request {
    pub minidump_or_report: SymbolicationRequest,

    pub storage_id: String,

    /// The start address of the requested range.
    pub address: HexValue,

    /// The number of bytes to read.
    pub max_size: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    /// Memory can only be read from minidumps (Apple crash reports lack this.)
    NotAMinidump,
    /// The requested range is larger than [`MAX_RANGE_SIZE`].
    RangeTooLarge,
    /// The requested range was not in the minidump.
    NotCaptured,
}

/// A range of raw memory read from a minidump.
#[derive(Serialize)]
pub struct MemoryRange {
    pub address: HexValue,
    pub size: usize,
    /// The raw memory, hex-encoded.
    pub bytes: String,
}

/// A tool to retrieve the raw memory bytes at a given range of a minidump.
pub async fn invoke(
    service: RequestService,
    params: RequestQueryParams,
    req: SymbolicationRequest,
    storage_id: String,
    address: HexValue,
    max_size: usize,
) -> Result<InvokeResponse<MemoryRange, Error>, ResponseError> {
    params.configure_scope();

    let (storage_url, storage_token) = match req {
        SymbolicationRequest::Minidump {
            storage_url,
            storage_token,
            ..
        } => (storage_url, storage_token),
        SymbolicationRequest::AppleCrashreport { .. } => {
            return Ok(Err(ToolError::Tool(Error::NotAMinidump)).into());
        }
    };

    if max_size > MAX_RANGE_SIZE {
        return Ok(Err(ToolError::Tool(Error::RangeTooLarge)).into());
    }

    let minidump_file = AttachmentFile::Remote {
        storage_url,
        storage_token,
        storage_id: Some(storage_id),
    };

    let resp = service
        .get_minidump_memory(
            &params.scope,
            minidump_file,
            true,
            address.0,
            max_size,
            INVOCATION_TIMEOUT_SECONDS,
        )
        .await;

    let result = match resp {
        Ok(Some(bytes)) => Ok(MemoryRange {
            address,
            size: bytes.len(),
            bytes: hex::encode(bytes),
        }),
        Ok(None) => Err(ToolError::Tool(Error::NotCaptured)),
        Err(err) => {
            let error: &dyn std::error::Error = err.as_ref();
            tracing::warn!(error, "Reading minidump memory failed");
            Err(CommonError::SymbolicationFailed.into())
        }
    };

    Ok(result.into())
}
