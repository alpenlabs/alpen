//! Request, batch-size, and per-batch work limits for the public OL JSON-RPC server.

use std::future::Future;

use jsonrpsee::{
    core::TEN_MB_SIZE_BYTES,
    server::{
        BatchRequestConfig, MethodResponse, ServerConfig,
        middleware::rpc::{Batch, BatchEntry, Notification, Request, ResponseFuture, RpcServiceT},
    },
    types::{
        ErrorObjectOwned, Id,
        error::{TOO_BIG_BATCH_REQUEST_CODE, TOO_BIG_BATCH_REQUEST_MSG},
    },
};
use serde_json::json;
use strata_config::{ClientConfig, DEFAULT_RPC_MAX_RESPONSE_BODY_SIZE};
#[cfg(test)]
use strata_config::{DEFAULT_RPC_MAX_BATCH_CALLS, DEFAULT_RPC_MAX_REQUEST_BODY_SIZE};
use thiserror::Error;
use tower::Layer;

/// Maximum number of JSON-RPC entries allowed in a single public batch request by default.
///
/// Enforced by `jsonrpsee` before per-entry deserialization or handler execution.
#[cfg(test)]
pub(super) const PUBLIC_RPC_MAX_BATCH_CALLS: u32 = DEFAULT_RPC_MAX_BATCH_CALLS;

/// Maximum cumulative work units allowed in a single public batch request by default.
///
/// Matches [`PUBLIC_RPC_MAX_BATCH_CALLS`] so a batch can carry up to 32 standard
/// lookups, up to 4 heavy range/scan queries, or any weighted combination within
/// budget.
#[cfg(test)]
pub(super) const PUBLIC_RPC_MAX_BATCH_WORK: u32 = DEFAULT_RPC_MAX_BATCH_CALLS;

/// Work cost charged to single-item/status calls, notifications, unknown methods,
/// and invalid batch entries.
pub(super) const STANDARD_METHOD_WORK_COST: u32 = 1;

/// Work cost charged to multi-block range queries, ancestry walks, and epoch-history scans.
pub(super) const HEAVY_METHOD_WORK_COST: u32 = 8;

/// Maximum request body size in bytes for the public OL JSON-RPC server by default (128 KiB).
///
/// Public OL RPC methods are read-only queries with small fixed-size parameters
/// (under ~256 bytes per call), so 128 KiB leaves ample headroom for a full
/// 32-call batch while bounding pre-dispatch JSON parsing and allocation.
#[cfg(test)]
pub(super) const PUBLIC_RPC_MAX_REQUEST_BODY_SIZE: u32 = DEFAULT_RPC_MAX_REQUEST_BODY_SIZE;

/// Maximum response body size in bytes for the public OL JSON-RPC server by default (10 MiB).
///
/// Explicitly preserves `jsonrpsee`'s 10 MiB response ceiling for single range
/// responses while bounding aggregate batch responses via `BatchResponseBuilder`.
pub(super) const PUBLIC_RPC_MAX_RESPONSE_BODY_SIZE: u32 = DEFAULT_RPC_MAX_RESPONSE_BODY_SIZE;

const _: () = assert!(PUBLIC_RPC_MAX_RESPONSE_BODY_SIZE == TEN_MB_SIZE_BYTES);

/// Default request and batch limits applied to the public OL JSON-RPC server.
#[cfg(test)]
pub(super) const PUBLIC_RPC_LIMITS: PublicRpcLimits = PublicRpcLimits {
    max_batch_calls: PUBLIC_RPC_MAX_BATCH_CALLS,
    max_batch_work: PUBLIC_RPC_MAX_BATCH_WORK,
    max_request_body_size: PUBLIC_RPC_MAX_REQUEST_BODY_SIZE,
    max_response_body_size: PUBLIC_RPC_MAX_RESPONSE_BODY_SIZE,
};

/// Errors produced when validating configured public RPC limits.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub(crate) enum PublicRpcLimitsError {
    /// Configured request body size limit is zero.
    #[error("client.rpc_max_request_body_size must be greater than 0")]
    ZeroRequestBodySize,

    /// Configured response body size limit is zero.
    #[error("client.rpc_max_response_body_size must be greater than 0")]
    ZeroResponseBodySize,

    /// Configured batch work budget is smaller than a single heavy method's cost.
    #[error("client.rpc_max_batch_work ({configured}) must be at least {minimum}")]
    BatchWorkBelowHeavyCost { configured: u32, minimum: u32 },

    /// Configured batch work budget cannot fit a full batch of standard calls.
    #[error(
        "client.rpc_max_batch_work ({max_batch_work}) must be at least \
         client.rpc_max_batch_calls ({max_batch_calls})"
    )]
    BatchWorkBelowBatchCalls {
        max_batch_work: u32,
        max_batch_calls: u32,
    },
}

/// Request-size, batch-size, and batch-work limits for the public OL JSON-RPC server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PublicRpcLimits {
    max_batch_calls: u32,
    max_batch_work: u32,
    max_request_body_size: u32,
    max_response_body_size: u32,
}

impl PublicRpcLimits {
    /// Constructs validated public RPC limits from [`ClientConfig`].
    pub(crate) fn from_client_config(client: &ClientConfig) -> Result<Self, PublicRpcLimitsError> {
        if client.rpc_max_request_body_size == 0 {
            return Err(PublicRpcLimitsError::ZeroRequestBodySize);
        }
        if client.rpc_max_response_body_size == 0 {
            return Err(PublicRpcLimitsError::ZeroResponseBodySize);
        }

        let max_batch_work = if client.rpc_max_batch_calls == 0 {
            if let Some(work) = client.rpc_max_batch_work
                && work < HEAVY_METHOD_WORK_COST
            {
                return Err(PublicRpcLimitsError::BatchWorkBelowHeavyCost {
                    configured: work,
                    minimum: HEAVY_METHOD_WORK_COST,
                });
            }
            0
        } else {
            match client.rpc_max_batch_work {
                None => client.rpc_max_batch_calls.max(HEAVY_METHOD_WORK_COST),
                Some(work) if work < HEAVY_METHOD_WORK_COST => {
                    return Err(PublicRpcLimitsError::BatchWorkBelowHeavyCost {
                        configured: work,
                        minimum: HEAVY_METHOD_WORK_COST,
                    });
                }
                Some(work) if work < client.rpc_max_batch_calls => {
                    return Err(PublicRpcLimitsError::BatchWorkBelowBatchCalls {
                        max_batch_work: work,
                        max_batch_calls: client.rpc_max_batch_calls,
                    });
                }
                Some(work) => work,
            }
        };

        Ok(Self {
            max_batch_calls: client.rpc_max_batch_calls,
            max_batch_work,
            max_request_body_size: client.rpc_max_request_body_size,
            max_response_body_size: client.rpc_max_response_body_size,
        })
    }

    /// Returns the maximum number of calls allowed per batch request (`0` disables batches).
    #[cfg(test)]
    pub(super) fn max_batch_calls(self) -> u32 {
        self.max_batch_calls
    }

    /// Returns the maximum work units allowed per batch request.
    pub(super) fn max_batch_work(self) -> u32 {
        self.max_batch_work
    }

    /// Returns the maximum request body size in bytes.
    #[cfg(test)]
    pub(super) fn max_request_body_size(self) -> u32 {
        self.max_request_body_size
    }

    /// Returns the maximum response body size in bytes.
    #[cfg(test)]
    pub(super) fn max_response_body_size(self) -> u32 {
        self.max_response_body_size
    }

    /// Builds a [`ServerConfig`] enforcing these transport and batch-size limits.
    pub(super) fn server_config(self) -> ServerConfig {
        let batch_config = if self.max_batch_calls == 0 {
            BatchRequestConfig::Disabled
        } else {
            BatchRequestConfig::Limit(self.max_batch_calls)
        };
        ServerConfig::builder()
            .set_batch_request_config(batch_config)
            .max_request_body_size(self.max_request_body_size)
            .max_response_body_size(self.max_response_body_size)
            .build()
    }
}

/// Work-cost tier for a public OL JSON-RPC method inside a batch request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PublicRpcMethodTier {
    /// Single-item or status lookup.
    Standard,
    /// Multi-entry range query, multi-block walk, or epoch-history scan.
    Heavy,
}

impl PublicRpcMethodTier {
    /// Returns the work units charged for one batch entry in this tier.
    pub(super) const fn work_cost(self) -> u32 {
        match self {
            Self::Standard => STANDARD_METHOD_WORK_COST,
            Self::Heavy => HEAVY_METHOD_WORK_COST,
        }
    }
}

/// Explicit work-cost classification for every method registered on the public RPC server.
pub(super) const PUBLIC_RPC_METHOD_TIERS: &[(&str, PublicRpcMethodTier)] = &[
    ("strata_protocolVersion", PublicRpcMethodTier::Standard),
    ("strata_getChainStatus", PublicRpcMethodTier::Standard),
    ("strata_getSpecStatus", PublicRpcMethodTier::Standard),
    (
        "strata_getAccountGenesisEpochCommitment",
        PublicRpcMethodTier::Standard,
    ),
    (
        "strata_getAsmManifestCommitment",
        PublicRpcMethodTier::Standard,
    ),
    (
        "strata_getSnarkAccountStateByTag",
        PublicRpcMethodTier::Standard,
    ),
    (
        "strata_getSnarkAccountStateAtBlock",
        PublicRpcMethodTier::Standard,
    ),
    ("strata_getRawBlockById", PublicRpcMethodTier::Standard),
    ("strata_getBlockBySlot", PublicRpcMethodTier::Standard),
    ("strata_getBlockTransactions", PublicRpcMethodTier::Standard),
    (
        "strata_getBlockAccountChanges",
        PublicRpcMethodTier::Standard,
    ),
    ("strata_getAccountEpochSummary", PublicRpcMethodTier::Heavy),
    ("strata_getCheckpointInfo", PublicRpcMethodTier::Heavy),
    ("strata_getRejectedCheckpoints", PublicRpcMethodTier::Heavy),
    ("strata_getBlocksSummaries", PublicRpcMethodTier::Heavy),
    (
        "strata_getSnarkAcctInboxMsgRange",
        PublicRpcMethodTier::Heavy,
    ),
    (
        "strata_getSnarkAcctUpdateManifest",
        PublicRpcMethodTier::Heavy,
    ),
    ("strata_getRawBlocksRange", PublicRpcMethodTier::Heavy),
    ("strata_getHeadersInRange", PublicRpcMethodTier::Heavy),
    ("strata_getRecentBlocks", PublicRpcMethodTier::Heavy),
    #[cfg(feature = "debug-utils")]
    ("debug_bail", PublicRpcMethodTier::Standard),
    #[cfg(feature = "debug-utils")]
    ("debug_listBailTags", PublicRpcMethodTier::Standard),
    #[cfg(feature = "debug-utils")]
    (
        "debug_corruptNextCheckpointProof",
        PublicRpcMethodTier::Standard,
    ),
];

/// Classifies known public OL JSON-RPC methods into batch work-cost tiers.
///
/// Returns [`None`] for unrecognized method names; those are charged
/// [`STANDARD_METHOD_WORK_COST`] before `jsonrpsee` returns method-not-found.
pub(super) fn classify_public_rpc_method(method: &str) -> Option<PublicRpcMethodTier> {
    PUBLIC_RPC_METHOD_TIERS
        .iter()
        .find_map(|&(name, tier)| (name == method).then_some(tier))
}

/// Returns the batch work cost for a JSON-RPC method name.
pub(super) fn public_rpc_method_work_cost(method: &str) -> u32 {
    classify_public_rpc_method(method)
        .unwrap_or(PublicRpcMethodTier::Standard)
        .work_cost()
}

/// Computes the cumulative work cost of every entry in a batch request.
fn batch_work_cost(batch: &Batch<'_>) -> u32 {
    batch.iter().fold(0u32, |total, entry| {
        let entry_cost = match entry {
            Ok(BatchEntry::Call(req)) => public_rpc_method_work_cost(req.method_name()),
            // Invalid entries and notifications still consume parsing and dispatch work.
            Ok(BatchEntry::Notification(_)) | Err(_) => STANDARD_METHOD_WORK_COST,
        };
        total.saturating_add(entry_cost)
    })
}

/// Builds the JSON-RPC error returned when a batch exceeds the work budget.
fn reject_batch_work_budget_exceeded(actual: u32, limit: u32) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(
        TOO_BIG_BATCH_REQUEST_CODE,
        TOO_BIG_BATCH_REQUEST_MSG,
        Some(json!({
            "resource": "batch_work",
            "actual": actual,
            "limit": limit,
        })),
    )
}

/// JSON-RPC middleware layer that rejects over-budget batch requests before execution.
#[derive(Debug, Clone, Copy)]
pub(super) struct PublicRpcBatchBudgetLayer {
    max_batch_work: u32,
}

impl PublicRpcBatchBudgetLayer {
    /// Creates a new batch work-budget layer from [`PublicRpcLimits`].
    pub(super) fn new(limits: PublicRpcLimits) -> Self {
        Self {
            max_batch_work: limits.max_batch_work(),
        }
    }
}

impl<S> Layer<S> for PublicRpcBatchBudgetLayer {
    type Service = PublicRpcBatchBudgetService<S>;

    fn layer(&self, inner: S) -> Self::Service {
        PublicRpcBatchBudgetService {
            inner,
            max_batch_work: self.max_batch_work,
        }
    }
}

/// Service produced by [`PublicRpcBatchBudgetLayer`].
#[derive(Debug, Clone)]
pub(super) struct PublicRpcBatchBudgetService<S> {
    inner: S,
    max_batch_work: u32,
}

impl<S> RpcServiceT for PublicRpcBatchBudgetService<S>
where
    S: RpcServiceT<
            MethodResponse = MethodResponse,
            BatchResponse = MethodResponse,
            NotificationResponse = MethodResponse,
        > + Send
        + Sync
        + 'static,
{
    type MethodResponse = S::MethodResponse;
    type NotificationResponse = S::NotificationResponse;
    type BatchResponse = S::BatchResponse;

    fn call<'a>(
        &self,
        request: Request<'a>,
    ) -> impl Future<Output = Self::MethodResponse> + Send + 'a {
        self.inner.call(request)
    }

    fn batch<'a>(
        &self,
        requests: Batch<'a>,
    ) -> impl Future<Output = Self::BatchResponse> + Send + 'a {
        let total_work = batch_work_cost(&requests);
        if total_work > self.max_batch_work {
            let err = reject_batch_work_budget_exceeded(total_work, self.max_batch_work);
            return ResponseFuture::ready(MethodResponse::error(Id::Null, err));
        }

        ResponseFuture::future(self.inner.batch(requests))
    }

    fn notification<'a>(
        &self,
        notification: Notification<'a>,
    ) -> impl Future<Output = Self::NotificationResponse> + Send + 'a {
        self.inner.notification(notification)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::ErrorKind,
        net::SocketAddr,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use jsonrpsee::{
        RpcModule,
        server::ServerHandle,
        types::error::{
            BATCHES_NOT_SUPPORTED_CODE, INVALID_REQUEST_CODE, OVERSIZED_REQUEST_CODE,
            TOO_BIG_BATCH_RESPONSE_CODE,
        },
    };
    use serde_json::{Value, json};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpStream,
        time::timeout,
    };

    use super::*;
    use crate::rpc::start_public_rpc_server;

    struct CountingRpcServer {
        addr: SocketAddr,
        handle: ServerHandle,
        standard_calls: Arc<AtomicUsize>,
        heavy_calls: Arc<AtomicUsize>,
    }

    impl CountingRpcServer {
        async fn start() -> Self {
            Self::start_with_limits(PUBLIC_RPC_LIMITS).await
        }

        async fn start_with_limits(limits: PublicRpcLimits) -> Self {
            let standard_calls = Arc::new(AtomicUsize::new(0));
            let heavy_calls = Arc::new(AtomicUsize::new(0));

            let mut module = RpcModule::new(());
            let std_counter = standard_calls.clone();
            module
                .register_method("strata_protocolVersion", move |_, _, _| {
                    std_counter.fetch_add(1, Ordering::SeqCst);
                    Ok::<u32, ErrorObjectOwned>(1)
                })
                .expect("register standard test method");

            let heavy_counter = heavy_calls.clone();
            module
                .register_method("strata_getRawBlocksRange", move |_, _, _| {
                    heavy_counter.fetch_add(1, Ordering::SeqCst);
                    Ok::<Vec<u8>, ErrorObjectOwned>(Vec::new())
                })
                .expect("register heavy test method");

            let (addr, handle) = start_public_rpc_server("127.0.0.1:0", false, limits, module)
                .await
                .expect("start public RPC test server");

            Self {
                addr,
                handle,
                standard_calls,
                heavy_calls,
            }
        }

        fn standard_count(&self) -> usize {
            self.standard_calls.load(Ordering::SeqCst)
        }

        fn heavy_count(&self) -> usize {
            self.heavy_calls.load(Ordering::SeqCst)
        }

        fn stop(self) {
            self.handle.stop().expect("stop test server");
        }
    }

    fn rpc_call(id: usize, method: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": [],
        })
    }

    async fn post_json(addr: SocketAddr, body: &str) -> (u16, Value) {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect to public RPC server");
        let request = format!(
            "POST / HTTP/1.1\r\n\
             Host: localhost\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n\
             {body}",
            body.len()
        );
        if let Err(err) = stream.write_all(request.as_bytes()).await {
            // Early rejection (such as 413 Payload Too Large) may close the socket
            // before the client finishes streaming an oversized body.
            assert!(
                matches!(
                    err.kind(),
                    ErrorKind::BrokenPipe | ErrorKind::ConnectionReset
                ),
                "unexpected write error: {err}"
            );
        }
        let _ = stream.flush().await;

        let mut raw = Vec::new();
        if let Err(err) = timeout(Duration::from_secs(5), stream.read_to_end(&mut raw))
            .await
            .expect("timed out reading HTTP response")
        {
            // macOS can report a reset after delivering the 413 when the server closes
            // with unread request bytes. Still parse and check the full JSON response.
            assert_eq!(err.kind(), ErrorKind::ConnectionReset);
            assert!(raw.starts_with(b"HTTP/1.1 413 "));
        }

        let response = String::from_utf8(raw).expect("HTTP response should be UTF-8");
        let (headers, body) = response
            .split_once("\r\n\r\n")
            .expect("HTTP response should contain header/body separator");
        let status = headers
            .lines()
            .next()
            .expect("HTTP response should have a status line")
            .split_whitespace()
            .nth(1)
            .expect("status line should have a status code")
            .parse::<u16>()
            .expect("status code should be numeric");
        let is_chunked = headers.lines().any(|line| {
            line.to_ascii_lowercase().starts_with("transfer-encoding:")
                && line.to_ascii_lowercase().contains("chunked")
        });
        let decoded_body = if is_chunked {
            decode_chunked_body(body)
        } else {
            body.to_owned()
        };
        let payload: Value = serde_json::from_str(&decoded_body)
            .unwrap_or_else(|e| panic!("invalid JSON body ({e}): {decoded_body:?}"));

        (status, payload)
    }

    fn decode_chunked_body(mut remaining: &str) -> String {
        let mut out = String::new();
        loop {
            let (size_line, rest) = remaining
                .split_once("\r\n")
                .expect("chunked body missing size delimiter");
            let size = usize::from_str_radix(size_line.trim(), 16)
                .expect("chunk size should be valid hex");
            if size == 0 {
                break;
            }
            out.push_str(&rest[..size]);
            remaining = &rest[size + 2..];
        }
        out
    }

    async fn connect_ws(addr: SocketAddr) -> TcpStream {
        let mut stream = TcpStream::connect(addr)
            .await
            .expect("connect to public RPC server for WebSocket");
        let handshake = "GET / HTTP/1.1\r\n\
                         Host: localhost\r\n\
                         Upgrade: websocket\r\n\
                         Connection: Upgrade\r\n\
                         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                         Sec-WebSocket-Version: 13\r\n\r\n";
        stream
            .write_all(handshake.as_bytes())
            .await
            .expect("write WebSocket handshake");

        let mut header_buf = Vec::new();
        let mut byte = [0u8; 1];
        timeout(Duration::from_secs(5), async {
            while !header_buf.ends_with(b"\r\n\r\n") {
                stream
                    .read_exact(&mut byte)
                    .await
                    .expect("read WebSocket handshake response");
                header_buf.push(byte[0]);
            }
        })
        .await
        .expect("timed out waiting for WebSocket upgrade");

        let header_str = String::from_utf8(header_buf).expect("handshake headers should be UTF-8");
        assert!(
            header_str.starts_with("HTTP/1.1 101 "),
            "expected 101 Switching Protocols, got {header_str:?}"
        );
        stream
    }

    async fn ws_send_text(stream: &mut TcpStream, payload: &str) {
        let bytes = payload.as_bytes();
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        let mut frame = Vec::with_capacity(bytes.len() + 14);
        frame.push(0x81); // FIN + text frame
        if bytes.len() < 126 {
            frame.push(0x80 | bytes.len() as u8);
        } else if bytes.len() <= u16::MAX as usize {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask);
        for (idx, b) in bytes.iter().enumerate() {
            frame.push(b ^ mask[idx % 4]);
        }
        stream
            .write_all(&frame)
            .await
            .expect("write WebSocket text frame");
    }

    async fn ws_recv_json(stream: &mut TcpStream) -> Value {
        timeout(Duration::from_secs(5), async {
            let mut header = [0u8; 2];
            stream
                .read_exact(&mut header)
                .await
                .expect("read WebSocket frame header");
            assert_eq!(header[0] & 0x0f, 0x01, "expected text frame");
            assert_eq!(header[1] & 0x80, 0, "server frames must not be masked");

            let len_code = header[1] & 0x7f;
            let len = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut ext = [0u8; 2];
                    stream
                        .read_exact(&mut ext)
                        .await
                        .expect("read 16-bit frame length");
                    usize::from(u16::from_be_bytes(ext))
                }
                127 => {
                    let mut ext = [0u8; 8];
                    stream
                        .read_exact(&mut ext)
                        .await
                        .expect("read 64-bit frame length");
                    usize::try_from(u64::from_be_bytes(ext)).expect("frame length should fit usize")
                }
                _ => unreachable!("7-bit length code"),
            };

            let mut body = vec![0u8; len];
            stream
                .read_exact(&mut body)
                .await
                .expect("read WebSocket payload");
            serde_json::from_slice(&body).expect("WebSocket response should be valid JSON")
        })
        .await
        .expect("timed out waiting for WebSocket response")
    }

    #[test]
    fn public_rpc_limits_invariants_hold() {
        const { assert!(PUBLIC_RPC_MAX_BATCH_CALLS > 0) };
        const { assert!(PUBLIC_RPC_MAX_BATCH_WORK >= HEAVY_METHOD_WORK_COST) };
        const { assert!(PUBLIC_RPC_MAX_BATCH_WORK >= PUBLIC_RPC_MAX_BATCH_CALLS) };
        const { assert!(PUBLIC_RPC_MAX_REQUEST_BODY_SIZE > 0) };
        const { assert!(PUBLIC_RPC_MAX_RESPONSE_BODY_SIZE >= PUBLIC_RPC_MAX_REQUEST_BODY_SIZE) };
        assert_eq!(
            classify_public_rpc_method("strata_getCheckpointInfo"),
            Some(PublicRpcMethodTier::Heavy)
        );
    }

    #[tokio::test]
    async fn http_accepts_batch_at_call_limit() {
        let server = CountingRpcServer::start().await;
        let cap = PUBLIC_RPC_LIMITS.max_batch_calls() as usize;
        let batch: Vec<Value> = (1..=cap)
            .map(|id| rpc_call(id, "strata_protocolVersion"))
            .collect();

        let (status, payload) = post_json(server.addr, &Value::Array(batch).to_string()).await;

        assert_eq!(status, 200);
        let responses = payload.as_array().expect("batch response should be array");
        assert_eq!(responses.len(), cap);
        assert_eq!(server.standard_count(), cap);
        server.stop();
    }

    #[tokio::test]
    async fn http_rejects_over_limit_batch_before_execution() {
        let server = CountingRpcServer::start().await;
        let over_cap = PUBLIC_RPC_LIMITS.max_batch_calls() as usize + 1;
        let batch: Vec<Value> = (1..=over_cap)
            .map(|id| rpc_call(id, "strata_protocolVersion"))
            .collect();

        let (status, payload) = post_json(server.addr, &Value::Array(batch).to_string()).await;

        assert_eq!(status, 200);
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(server.standard_count(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn http_accepts_batch_at_work_budget() {
        let server = CountingRpcServer::start().await;
        let max_heavy = (PUBLIC_RPC_LIMITS.max_batch_work() / HEAVY_METHOD_WORK_COST) as usize;

        // Exact heavy-only budget: 4 * 8 = 32.
        let heavy_batch: Vec<Value> = (1..=max_heavy)
            .map(|id| rpc_call(id, "strata_getRawBlocksRange"))
            .collect();
        let (status, payload) =
            post_json(server.addr, &Value::Array(heavy_batch).to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload.as_array().unwrap().len(), max_heavy);
        assert_eq!(server.heavy_count(), max_heavy);

        // Mixed batch at exact budget: 1 heavy (8) + 24 standard (24) = 32.
        let remaining_standard =
            (PUBLIC_RPC_LIMITS.max_batch_work() - HEAVY_METHOD_WORK_COST) as usize;
        let mut mixed = vec![rpc_call(1, "strata_getRawBlocksRange")];
        mixed.extend((2..=remaining_standard + 1).map(|id| rpc_call(id, "strata_protocolVersion")));

        let (status, payload) = post_json(server.addr, &Value::Array(mixed).to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload.as_array().unwrap().len(), remaining_standard + 1);
        assert_eq!(server.heavy_count(), max_heavy + 1);
        assert_eq!(server.standard_count(), remaining_standard);
        server.stop();
    }

    #[tokio::test]
    async fn http_rejects_over_budget_batch_before_execution() {
        let server = CountingRpcServer::start().await;
        let max_heavy = (PUBLIC_RPC_LIMITS.max_batch_work() / HEAVY_METHOD_WORK_COST) as usize;

        // 5 heavy calls: within the 32-call cap, but 40 > 32 work budget.
        let over_heavy: Vec<Value> = (1..=max_heavy + 1)
            .map(|id| rpc_call(id, "strata_getRawBlocksRange"))
            .collect();
        let (status, payload) = post_json(server.addr, &Value::Array(over_heavy).to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(
            payload["error"]["data"],
            json!({
                "resource": "batch_work",
                "actual": (max_heavy as u32 + 1) * HEAVY_METHOD_WORK_COST,
                "limit": PUBLIC_RPC_LIMITS.max_batch_work(),
            })
        );
        assert_eq!(server.heavy_count(), 0);

        // Leading cheap call followed by 4 heavy calls (1 + 32 = 33 > 32): even the
        // first cheap call must not execute.
        let mut mixed_over = vec![rpc_call(1, "strata_protocolVersion")];
        mixed_over.extend((2..=max_heavy + 1).map(|id| rpc_call(id, "strata_getRawBlocksRange")));
        let (status, payload) = post_json(server.addr, &Value::Array(mixed_over).to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(
            payload["error"]["data"],
            json!({
                "resource": "batch_work",
                "actual": PUBLIC_RPC_LIMITS.max_batch_work() + STANDARD_METHOD_WORK_COST,
                "limit": PUBLIC_RPC_LIMITS.max_batch_work(),
            })
        );
        assert_eq!(server.standard_count(), 0);
        assert_eq!(server.heavy_count(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn http_counts_notifications_and_invalid_entries_toward_work_budget() {
        let server = CountingRpcServer::start().await;
        let max_heavy = (PUBLIC_RPC_LIMITS.max_batch_work() / HEAVY_METHOD_WORK_COST) as usize;

        // 4 heavy calls + 1 notification = 33 > 32.
        let mut with_notification: Vec<Value> = (1..=max_heavy)
            .map(|id| rpc_call(id, "strata_getRawBlocksRange"))
            .collect();
        with_notification.push(json!({
            "jsonrpc": "2.0",
            "method": "strata_protocolVersion",
            "params": [],
        }));
        let (status, payload) =
            post_json(server.addr, &Value::Array(with_notification).to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(server.heavy_count(), 0);

        // 4 heavy calls + 1 invalid batch entry = 33 > 32.
        let mut with_invalid: Vec<Value> = (1..=max_heavy)
            .map(|id| rpc_call(id, "strata_getRawBlocksRange"))
            .collect();
        with_invalid.push(json!({ "invalid": true }));
        let (status, payload) =
            post_json(server.addr, &Value::Array(with_invalid).to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(server.heavy_count(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn http_allows_single_heavy_call_and_single_element_batch() {
        let server = CountingRpcServer::start().await;

        let single = rpc_call(1, "strata_getRawBlocksRange");
        let (status, payload) = post_json(server.addr, &single.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["result"], json!([]));
        assert_eq!(server.heavy_count(), 1);

        let batch = Value::Array(vec![rpc_call(2, "strata_getRawBlocksRange")]);
        let (status, payload) = post_json(server.addr, &batch.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload.as_array().unwrap().len(), 1);
        assert_eq!(server.heavy_count(), 2);
        server.stop();
    }

    #[tokio::test]
    async fn http_rejects_oversized_request_body_before_execution() {
        let server = CountingRpcServer::start().await;
        let base = rpc_call(1, "strata_protocolVersion").to_string();
        let padding_len = PUBLIC_RPC_LIMITS.max_request_body_size() as usize + 1 - base.len();
        let oversized = format!("{}{base}", " ".repeat(padding_len));
        assert!(oversized.len() > PUBLIC_RPC_LIMITS.max_request_body_size() as usize);

        let (status, payload) = post_json(server.addr, &oversized).await;

        assert_eq!(status, 413);
        assert_eq!(payload["error"]["code"], json!(OVERSIZED_REQUEST_CODE));
        assert_eq!(server.standard_count(), 0);
        server.stop();
    }

    #[tokio::test]
    async fn http_empty_batch_returns_invalid_request() {
        let server = CountingRpcServer::start().await;

        let (status, payload) = post_json(server.addr, "[]").await;

        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(INVALID_REQUEST_CODE));
        server.stop();
    }

    #[tokio::test]
    async fn ws_rejects_over_limit_and_over_budget_batches_before_execution() {
        let server = CountingRpcServer::start().await;
        let mut ws = connect_ws(server.addr).await;

        // Over call cap over WebSocket.
        let over_cap = PUBLIC_RPC_LIMITS.max_batch_calls() as usize + 1;
        let over_cap_batch: Vec<Value> = (1..=over_cap)
            .map(|id| rpc_call(id, "strata_protocolVersion"))
            .collect();
        ws_send_text(&mut ws, &Value::Array(over_cap_batch).to_string()).await;
        let payload = ws_recv_json(&mut ws).await;
        assert_eq!(payload["id"], Value::Null);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(server.standard_count(), 0);

        // Over work budget over WebSocket.
        let max_heavy = (PUBLIC_RPC_LIMITS.max_batch_work() / HEAVY_METHOD_WORK_COST) as usize;
        let over_work_batch: Vec<Value> = (1..=max_heavy + 1)
            .map(|id| rpc_call(id, "strata_getRawBlocksRange"))
            .collect();
        ws_send_text(&mut ws, &Value::Array(over_work_batch).to_string()).await;
        let payload = ws_recv_json(&mut ws).await;
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(payload["error"]["data"]["resource"], json!("batch_work"));
        assert_eq!(server.heavy_count(), 0);

        // Connection still processes a valid small batch afterwards.
        let valid_batch = Value::Array(vec![
            rpc_call(1, "strata_protocolVersion"),
            rpc_call(2, "strata_protocolVersion"),
        ]);
        ws_send_text(&mut ws, &valid_batch.to_string()).await;
        let payload = ws_recv_json(&mut ws).await;
        assert_eq!(payload.as_array().unwrap().len(), 2);
        assert_eq!(server.standard_count(), 2);

        server.stop();
    }

    fn default_test_client_config() -> ClientConfig {
        toml::from_str(
            r#"
            rpc_host = "127.0.0.1"
            l2_blocks_fetch_limit = 1_000
            db_retry_count = 5
            "#,
        )
        .expect("default client config should parse")
    }

    #[test]
    fn public_rpc_limits_from_client_config_defaults_and_overrides() {
        let defaults = default_test_client_config();
        let limits = PublicRpcLimits::from_client_config(&defaults).unwrap();
        assert_eq!(limits, PUBLIC_RPC_LIMITS);
        assert_eq!(
            limits.max_response_body_size(),
            PUBLIC_RPC_MAX_RESPONSE_BODY_SIZE
        );

        // Raising rpc_max_batch_calls without setting rpc_max_batch_work scales the work budget.
        let mut raised = default_test_client_config();
        raised.rpc_max_batch_calls = 64;
        let raised_limits = PublicRpcLimits::from_client_config(&raised).unwrap();
        assert_eq!(raised_limits.max_batch_calls(), 64);
        assert_eq!(raised_limits.max_batch_work(), 64);

        // Lowering rpc_max_batch_calls below HEAVY_METHOD_WORK_COST keeps a 1-call heavy batch
        // executable when rpc_max_batch_work is omitted.
        let mut small = default_test_client_config();
        small.rpc_max_batch_calls = 4;
        let small_limits = PublicRpcLimits::from_client_config(&small).unwrap();
        assert_eq!(small_limits.max_batch_calls(), 4);
        assert_eq!(small_limits.max_batch_work(), HEAVY_METHOD_WORK_COST);

        // Explicit rpc_max_batch_calls = 0 disables batching even if rpc_max_batch_work is set.
        let mut disabled = default_test_client_config();
        disabled.rpc_max_batch_calls = 0;
        disabled.rpc_max_batch_work = Some(32);
        let disabled_limits = PublicRpcLimits::from_client_config(&disabled).unwrap();
        assert_eq!(disabled_limits.max_batch_calls(), 0);
        assert_eq!(disabled_limits.max_batch_work(), 0);
    }

    #[test]
    fn public_rpc_limits_from_client_config_rejects_invalid_values() {
        let mut zero_req = default_test_client_config();
        zero_req.rpc_max_request_body_size = 0;
        assert_eq!(
            PublicRpcLimits::from_client_config(&zero_req),
            Err(PublicRpcLimitsError::ZeroRequestBodySize)
        );

        let mut zero_resp = default_test_client_config();
        zero_resp.rpc_max_response_body_size = 0;
        assert_eq!(
            PublicRpcLimits::from_client_config(&zero_resp),
            Err(PublicRpcLimitsError::ZeroResponseBodySize)
        );

        let mut low_work = default_test_client_config();
        low_work.rpc_max_batch_calls = 4;
        low_work.rpc_max_batch_work = Some(HEAVY_METHOD_WORK_COST - 1);
        assert_eq!(
            PublicRpcLimits::from_client_config(&low_work),
            Err(PublicRpcLimitsError::BatchWorkBelowHeavyCost {
                configured: HEAVY_METHOD_WORK_COST - 1,
                minimum: HEAVY_METHOD_WORK_COST,
            })
        );

        let mut disabled_zero_work = default_test_client_config();
        disabled_zero_work.rpc_max_batch_calls = 0;
        disabled_zero_work.rpc_max_batch_work = Some(0);
        assert_eq!(
            PublicRpcLimits::from_client_config(&disabled_zero_work),
            Err(PublicRpcLimitsError::BatchWorkBelowHeavyCost {
                configured: 0,
                minimum: HEAVY_METHOD_WORK_COST,
            })
        );

        let mut work_below_calls = default_test_client_config();
        work_below_calls.rpc_max_batch_calls = 32;
        work_below_calls.rpc_max_batch_work = Some(16);
        assert_eq!(
            PublicRpcLimits::from_client_config(&work_below_calls),
            Err(PublicRpcLimitsError::BatchWorkBelowBatchCalls {
                max_batch_work: 16,
                max_batch_calls: 32,
            })
        );
    }

    #[tokio::test]
    async fn http_enforces_configured_batch_disabled_and_custom_limits() {
        // Batching disabled via rpc_max_batch_calls = 0.
        let mut disabled_cfg = default_test_client_config();
        disabled_cfg.rpc_max_batch_calls = 0;
        let disabled_server = CountingRpcServer::start_with_limits(
            PublicRpcLimits::from_client_config(&disabled_cfg).unwrap(),
        )
        .await;

        let batch = Value::Array(vec![rpc_call(1, "strata_protocolVersion")]);
        let (status, payload) = post_json(disabled_server.addr, &batch.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(BATCHES_NOT_SUPPORTED_CODE));
        assert_eq!(disabled_server.standard_count(), 0);

        let single = rpc_call(2, "strata_protocolVersion");
        let (status, payload) = post_json(disabled_server.addr, &single.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["result"], json!(1));
        assert_eq!(disabled_server.standard_count(), 1);
        disabled_server.stop();

        // Custom batch, work, request-body, and response-body limits.
        let mut custom_cfg = default_test_client_config();
        custom_cfg.rpc_max_batch_calls = 2;
        custom_cfg.rpc_max_batch_work = Some(16);
        custom_cfg.rpc_max_request_body_size = 512;
        custom_cfg.rpc_max_response_body_size = 90;
        let custom_server = CountingRpcServer::start_with_limits(
            PublicRpcLimits::from_client_config(&custom_cfg).unwrap(),
        )
        .await;

        // 3 calls exceed custom cap of 2 before execution.
        let over_cap = Value::Array(vec![
            rpc_call(1, "strata_protocolVersion"),
            rpc_call(2, "strata_protocolVersion"),
            rpc_call(3, "strata_protocolVersion"),
        ]);
        let (status, payload) = post_json(custom_server.addr, &over_cap.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_REQUEST_CODE));
        assert_eq!(custom_server.standard_count(), 0);

        // 2 heavy calls fit custom work budget of 16 (and 90-byte response budget).
        let heavy_ok = Value::Array(vec![
            rpc_call(1, "strata_getRawBlocksRange"),
            rpc_call(2, "strata_getRawBlocksRange"),
        ]);
        let (status, payload) = post_json(custom_server.addr, &heavy_ok.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload.as_array().unwrap().len(), 2);
        assert_eq!(custom_server.heavy_count(), 2);

        // Request body > 512 bytes rejected with 413 before execution.
        let base = rpc_call(1, "strata_protocolVersion").to_string();
        let oversized = format!("{}{base}", " ".repeat(513 - base.len()));
        let (status, payload) = post_json(custom_server.addr, &oversized).await;
        assert_eq!(status, 413);
        assert_eq!(payload["error"]["code"], json!(OVERSIZED_REQUEST_CODE));
        assert_eq!(custom_server.standard_count(), 0);

        // Batch response > 90 bytes rejected with TOO_BIG_BATCH_RESPONSE_CODE.
        let large_id_batch = Value::Array(vec![
            json!({"jsonrpc": "2.0", "id": "a".repeat(30), "method": "strata_protocolVersion", "params": []}),
            json!({"jsonrpc": "2.0", "id": "b".repeat(30), "method": "strata_protocolVersion", "params": []}),
        ]);
        let (status, payload) = post_json(custom_server.addr, &large_id_batch.to_string()).await;
        assert_eq!(status, 200);
        assert_eq!(payload["error"]["code"], json!(TOO_BIG_BATCH_RESPONSE_CODE));
        custom_server.stop();
    }
}
