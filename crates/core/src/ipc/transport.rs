use crate::error::{CoreError, Result};
use crate::ipc::protocol::{IpcRequest, IpcResponse};
use serde::de::DeserializeOwned;
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::time::timeout;

pub const MAX_MESSAGE_SIZE: u32 = 32 * 1024 * 1024; // 32 MB guard

static AUTH_TOKEN_CACHE: OnceLock<StdMutex<Option<(PathBuf, String)>>> = OnceLock::new();

enum TransactionOutcome {
    Response(IpcResponse),
    StaleAuthToken(String),
}

pub async fn write_message<W: AsyncWriteExt + Unpin, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<()> {
    let payload = serde_json::to_vec(message)?;
    let length = payload.len() as u32;

    writer.write_all(&length.to_be_bytes()).await?;
    writer.write_all(&payload).await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_message<R: AsyncReadExt + Unpin, T: DeserializeOwned>(
    reader: &mut R,
) -> Result<T> {
    let mut len_buf = [0u8; 4];
    reader.read_exact(&mut len_buf).await?;
    let length = u32::from_be_bytes(len_buf);

    if length > MAX_MESSAGE_SIZE {
        return Err(CoreError::Ipc(format!(
            "Message length {} exceeds max payload size {}",
            length, MAX_MESSAGE_SIZE
        )));
    }

    let mut buf = Vec::with_capacity((length as usize).min(64 * 1024));
    let read_count = reader.take(length as u64).read_to_end(&mut buf).await?;
    if read_count != length as usize {
        return Err(CoreError::Ipc(format!(
            "Incomplete IPC payload: expected {} bytes, received {}",
            length, read_count
        )));
    }

    let message: T = serde_json::from_slice(&buf)?;
    Ok(message)
}

#[derive(Clone)]
pub struct IpcClient {
    socket_path: PathBuf,
    pending_stream: Arc<tokio::sync::Mutex<Option<UnixStream>>>,
}

impl std::fmt::Debug for IpcClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IpcClient")
            .field("socket_path", &self.socket_path)
            .finish()
    }
}

impl IpcClient {
    pub async fn connect() -> Result<Self> {
        let socket_path = crate::config::AppConfig::socket_path();
        if !socket_path.exists() {
            return Err(CoreError::Ipc(format!(
                "Daemon socket not found at {}",
                socket_path.display()
            )));
        }

        // Connect once and retain the stream so the first request reuses it
        match timeout(
            Duration::from_millis(250),
            UnixStream::connect(&socket_path),
        )
        .await
        {
            Ok(Ok(stream)) => Ok(Self {
                socket_path,
                pending_stream: Arc::new(tokio::sync::Mutex::new(Some(stream))),
            }),
            Ok(Err(e)) => Err(CoreError::Ipc(format!(
                "Cannot connect to socket {}: {}",
                socket_path.display(),
                e
            ))),
            Err(_) => Err(CoreError::Ipc(format!(
                "Connection to socket {} timed out",
                socket_path.display()
            ))),
        }
    }

    pub fn new<P: Into<PathBuf>>(socket_path: P) -> Self {
        Self {
            socket_path: socket_path.into(),
            pending_stream: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }

    pub fn invalidate_auth_token_cache() {
        let mut guard = AUTH_TOKEN_CACHE
            .get_or_init(|| StdMutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    fn read_auth_token_from_disk(token_path: &Path) -> Option<String> {
        std::fs::read_to_string(token_path)
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    }

    pub fn get_auth_token() -> Option<String> {
        let token_path = crate::config::AppConfig::auth_token_path();
        Self::get_auth_token_at(&token_path)
    }

    fn get_auth_token_at(token_path: &Path) -> Option<String> {
        {
            let guard = AUTH_TOKEN_CACHE
                .get_or_init(|| StdMutex::new(None))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((cached_path, cached_token)) = guard.as_ref() {
                if cached_path == token_path {
                    return Some(cached_token.clone());
                }
            }
        }

        let token = Self::read_auth_token_from_disk(token_path)?;
        let mut guard = AUTH_TOKEN_CACHE
            .get_or_init(|| StdMutex::new(None))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some((token_path.to_path_buf(), token.clone()));
        Some(token)
    }

    pub async fn prepare_paste(&self, content_hash: &str) -> Result<()> {
        let _ = self
            .send(&IpcRequest::PreparePaste {
                content_hash: content_hash.to_string(),
            })
            .await?;
        Ok(())
    }

    pub async fn touch_entry(&self, id: &str) -> Result<()> {
        let _ = self
            .send(&IpcRequest::TouchEntry { id: id.to_string() })
            .await?;
        Ok(())
    }

    pub async fn send(&self, request: &IpcRequest) -> Result<IpcResponse> {
        let preconnected = self.pending_stream.lock().await.take();
        Self::send_request_inner(&self.socket_path, request, preconnected).await
    }

    pub async fn send_request<P: AsRef<Path>>(
        socket_path: P,
        request: &IpcRequest,
    ) -> Result<IpcResponse> {
        Self::send_request_inner(socket_path.as_ref(), request, None).await
    }

    pub fn timeout_for_request(request: &IpcRequest) -> Duration {
        match request {
            IpcRequest::SendPairingRequest { .. } => Duration::from_secs(60),
            IpcRequest::UnpairAllPeers | IpcRequest::ApplyUpdate | IpcRequest::CheckForUpdates => {
                Duration::from_secs(20)
            }
            IpcRequest::TriggerSyncScan | IpcRequest::PerformOcr { .. } => Duration::from_secs(10),
            _ => Duration::from_millis(3000),
        }
    }

    pub fn is_safe_to_retry_on_io_error(request: &IpcRequest) -> bool {
        !matches!(
            request,
            IpcRequest::SendPairingRequest { .. }
                | IpcRequest::UnpairAllPeers
                | IpcRequest::UnpairPeer { .. }
                | IpcRequest::ApplyUpdate
        )
    }

    async fn execute_on_stream(
        stream: UnixStream,
        request: &IpcRequest,
        token: Option<&str>,
    ) -> Result<TransactionOutcome> {
        let req_timeout = Self::timeout_for_request(request);
        let (mut reader, mut writer) = stream.into_split();
        timeout(req_timeout, async {
            if !matches!(request, IpcRequest::Authenticate { .. }) {
                if let Some(tok) = token {
                    let auth_req = IpcRequest::Authenticate {
                        auth_token: tok.to_string(),
                    };
                    write_message(&mut writer, &auth_req).await?;
                    let auth_res: IpcResponse = read_message(&mut reader).await?;
                    if let IpcResponse::Error(err) = auth_res {
                        return Ok(TransactionOutcome::StaleAuthToken(err));
                    }
                }
            }

            write_message(&mut writer, request).await?;
            let response: IpcResponse = read_message(&mut reader).await?;
            if let IpcResponse::Error(ref err) = response {
                if err.contains("Unauthenticated") || err.contains("Authentication failed") {
                    return Ok(TransactionOutcome::StaleAuthToken(err.clone()));
                }
            }
            Ok(TransactionOutcome::Response(response))
        })
        .await
        .map_err(|_| {
            CoreError::Ipc(format!(
                "IPC transaction timed out after {}ms",
                req_timeout.as_millis()
            ))
        })?
    }

    async fn send_request_inner(
        socket_path: &Path,
        request: &IpcRequest,
        initial_stream: Option<UnixStream>,
    ) -> Result<IpcResponse> {
        let token_path = crate::config::AppConfig::auth_token_path();
        Self::send_request_inner_with_token_path(socket_path, &token_path, request, initial_stream)
            .await
    }

    async fn send_request_inner_with_token_path(
        socket_path: &Path,
        token_path: &Path,
        request: &IpcRequest,
        initial_stream: Option<UnixStream>,
    ) -> Result<IpcResponse> {
        if tokio::runtime::Handle::try_current().is_err() {
            return Err(CoreError::Ipc(
                "Cannot perform IPC: No active Tokio runtime on this thread".to_string(),
            ));
        }

        let used_preconnected = initial_stream.is_some();
        let stream = match initial_stream {
            Some(s) => s,
            None => timeout(
                Duration::from_millis(3000),
                UnixStream::connect(socket_path),
            )
            .await
            .map_err(|_| CoreError::Ipc("Connection timed out".to_string()))?
            .map_err(|e| CoreError::Ipc(format!("Failed to connect to daemon socket: {}", e)))?,
        };

        let cached_token = Self::get_auth_token_at(token_path);
        let outcome = match Self::execute_on_stream(stream, request, cached_token.as_deref()).await
        {
            Ok(out) => out,
            Err(_) if used_preconnected && Self::is_safe_to_retry_on_io_error(request) => {
                // Preconnected stream may have gone stale (e.g. daemon restarted); open a fresh stream once.
                let fresh_stream = timeout(
                    Duration::from_millis(3000),
                    UnixStream::connect(socket_path),
                )
                .await
                .map_err(|_| CoreError::Ipc("Connection timed out".to_string()))?
                .map_err(|e| {
                    CoreError::Ipc(format!("Failed to connect to daemon socket: {}", e))
                })?;
                Self::execute_on_stream(fresh_stream, request, cached_token.as_deref()).await?
            }
            Err(e) => return Err(e),
        };

        match outcome {
            TransactionOutcome::Response(resp) => Ok(resp),
            TransactionOutcome::StaleAuthToken(err) => {
                Self::invalidate_auth_token_cache();
                let refreshed = Self::get_auth_token_at(token_path);
                if refreshed.is_some() && refreshed != cached_token {
                    let retry_stream = timeout(
                        Duration::from_millis(3000),
                        UnixStream::connect(socket_path),
                    )
                    .await
                    .map_err(|_| CoreError::Ipc("Connection timed out".to_string()))?
                    .map_err(|e| {
                        CoreError::Ipc(format!("Failed to connect to daemon socket: {}", e))
                    })?;
                    match Self::execute_on_stream(retry_stream, request, refreshed.as_deref())
                        .await?
                    {
                        TransactionOutcome::Response(resp) => Ok(resp),
                        TransactionOutcome::StaleAuthToken(retry_err) => Err(CoreError::Ipc(
                            format!("Daemon IPC handshake rejected: {}", retry_err),
                        )),
                    }
                } else {
                    Err(CoreError::Ipc(format!(
                        "Daemon IPC handshake rejected: {}",
                        err
                    )))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    static CACHE_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    #[tokio::test]
    async fn test_ipc_client_connect_reuses_single_stream_and_caches_token() {
        let _lock = CACHE_TEST_MUTEX.lock().await;
        let dir = tempfile::tempdir().expect("tempdir");
        IpcClient::invalidate_auth_token_cache();

        let token_path = dir.path().join("clipboard-history.token");
        std::fs::write(&token_path, "token_initial").expect("write token");
        assert_eq!(
            IpcClient::get_auth_token_at(&token_path).as_deref(),
            Some("token_initial")
        );

        // Overwrite on disk without invalidation -> cache serves previous value
        std::fs::write(&token_path, "token_rotated").expect("overwrite token");
        assert_eq!(
            IpcClient::get_auth_token_at(&token_path).as_deref(),
            Some("token_initial")
        );

        let sock_path = dir.path().join("clipboard-history.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind socket");

        let server = tokio::spawn(async move {
            // Connection 1 (reused from connect()): rejects stale cached token
            let (mut s1, _) = listener.accept().await.expect("accept 1");
            let r1: IpcRequest = read_message(&mut s1).await.expect("read auth 1");
            assert!(matches!(
                r1,
                IpcRequest::Authenticate { ref auth_token } if auth_token == "token_initial"
            ));
            write_message(&mut s1, &IpcResponse::Error("stale token".to_string()))
                .await
                .expect("write reject");

            // Connection 2: automatic retry with refreshed token
            let (mut s2, _) = listener.accept().await.expect("accept 2");
            let r2: IpcRequest = read_message(&mut s2).await.expect("read auth 2");
            assert!(matches!(
                r2,
                IpcRequest::Authenticate { ref auth_token } if auth_token == "token_rotated"
            ));
            write_message(&mut s2, &IpcResponse::Authenticated)
                .await
                .expect("write auth ok");
            let r3: IpcRequest = read_message(&mut s2).await.expect("read req");
            assert!(matches!(r3, IpcRequest::GetConfig));
            write_message(&mut s2, &IpcResponse::Config(Box::default()))
                .await
                .expect("write config");
        });

        let stream = UnixStream::connect(&sock_path).await.expect("connect");
        let resp = IpcClient::send_request_inner_with_token_path(
            &sock_path,
            &token_path,
            &IpcRequest::GetConfig,
            Some(stream),
        )
        .await
        .expect("send");
        assert!(matches!(resp, IpcResponse::Config(_)));
        server.await.expect("server done");

        IpcClient::invalidate_auth_token_cache();
    }

    #[test]
    fn test_ipc_timeout_and_retry_policies() {
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::SendPairingRequest {
                peer_address: "192.168.1.50:54123".to_string(),
            }),
            Duration::from_secs(60)
        );
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::UnpairAllPeers),
            Duration::from_secs(20)
        );
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::ApplyUpdate),
            Duration::from_secs(20)
        );
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::CheckForUpdates),
            Duration::from_secs(20)
        );
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::TriggerSyncScan),
            Duration::from_secs(10)
        );
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::PerformOcr {
                blob_hash: "abc".to_string(),
            }),
            Duration::from_secs(10)
        );
        assert_eq!(
            IpcClient::timeout_for_request(&IpcRequest::GetStatus),
            Duration::from_millis(3000)
        );

        assert!(!IpcClient::is_safe_to_retry_on_io_error(
            &IpcRequest::SendPairingRequest {
                peer_address: "192.168.1.50:54123".to_string(),
            }
        ));
        assert!(!IpcClient::is_safe_to_retry_on_io_error(
            &IpcRequest::UnpairAllPeers
        ));
        assert!(!IpcClient::is_safe_to_retry_on_io_error(
            &IpcRequest::UnpairPeer {
                peer_identifier: "cachyos".to_string(),
            }
        ));
        assert!(!IpcClient::is_safe_to_retry_on_io_error(
            &IpcRequest::ApplyUpdate
        ));
        assert!(IpcClient::is_safe_to_retry_on_io_error(
            &IpcRequest::GetStatus
        ));
        assert!(IpcClient::is_safe_to_retry_on_io_error(
            &IpcRequest::GetDetailedPeers
        ));
    }
}
