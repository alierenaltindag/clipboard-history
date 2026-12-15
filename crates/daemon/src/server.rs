use clipboard_history_core::blob::BlobStore;
use clipboard_history_core::config::AppConfig;
use clipboard_history_core::domain::{ClipboardEntry, Snippet};
use clipboard_history_core::error::Result;
use clipboard_history_core::ipc::{
    read_message, write_message, DaemonStatus, DetailedPeerInfo, IpcRequest, IpcResponse,
    PendingPairingInfo,
};
use clipboard_history_core::security::CryptoEngine;
use clipboard_history_core::storage::SqliteRepository;
use clipboard_history_core::transforms::OcrEngine;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::RwLock;
use tracing::{debug, error, info};

pub struct PendingPairingItem {
    pub info: PendingPairingInfo,
    pub tx: tokio::sync::oneshot::Sender<bool>,
    pub notif_id: Option<u32>,
}

pub type PendingPairingsMap = Arc<RwLock<HashMap<String, PendingPairingItem>>>;

pub struct DaemonServer {
    repo: SqliteRepository,
    blob_store: BlobStore,
    crypto: Arc<CryptoEngine>,
    config: Arc<RwLock<AppConfig>>,
    is_paused: Arc<AtomicBool>,
    socket_path: PathBuf,
    start_time: Instant,
    peer_tracker: crate::peer_discovery::PeerTracker,
    pending_pairings: PendingPairingsMap,
    echo_tracker: crate::sync_service::SyncedEchoTracker,
    auth_token: Arc<String>,
}

impl DaemonServer {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        repo: SqliteRepository,
        blob_store: BlobStore,
        crypto: Arc<CryptoEngine>,
        config: Arc<RwLock<AppConfig>>,
        is_paused: Arc<AtomicBool>,
        socket_path: PathBuf,
        peer_tracker: crate::peer_discovery::PeerTracker,
        pending_pairings: PendingPairingsMap,
        echo_tracker: crate::sync_service::SyncedEchoTracker,
        auth_token: Arc<String>,
    ) -> Self {
        Self {
            repo,
            blob_store,
            crypto,
            config,
            is_paused,
            socket_path,
            start_time: Instant::now(),
            peer_tracker,
            pending_pairings,
            echo_tracker,
            auth_token,
        }
    }

    pub async fn run(self) -> Result<()> {
        if self.socket_path.exists() {
            debug!("Removing stale socket at {}", self.socket_path.display());
            let _ = fs::remove_file(&self.socket_path);
        }

        if let Some(parent) = self.socket_path.parent() {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }

        #[cfg(unix)]
        let old_umask = unsafe { libc::umask(0o077) };
        let listener_res = UnixListener::bind(&self.socket_path);
        #[cfg(unix)]
        unsafe {
            libc::umask(old_umask)
        };
        let listener = listener_res?;
        let _ = fs::set_permissions(&self.socket_path, fs::Permissions::from_mode(0o600));

        info!("IPC daemon listening on {}", self.socket_path.display());

        let repo = self.repo;
        let blob_store = self.blob_store;
        let crypto = self.crypto;
        let config = self.config;
        let is_paused = self.is_paused;
        let start_time = self.start_time;
        let peer_tracker = self.peer_tracker;
        let pending_pairings = self.pending_pairings;
        let echo_tracker = self.echo_tracker;
        let auth_token = self.auth_token;
        let current_uid = unsafe { libc::getuid() };

        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    match stream.peer_cred() {
                        Ok(cred) if cred.uid() == current_uid => {
                            // Verify peer executable identity to block unauthorized scripts running under same UID
                            if let Some(pid) = cred.pid() {
                                if let Ok(exe_path) =
                                    std::fs::read_link(format!("/proc/{}/exe", pid))
                                {
                                    let allowed = [
                                        "clipboard-history-gui",
                                        "clipboard-history",
                                        "clipboard-history-daemon",
                                        "bwrap",
                                        "flatpak-session-helper",
                                        "snap-confine",
                                        "snap",
                                    ];
                                    let path_str = exe_path.to_string_lossy();
                                    let is_allowed = exe_path
                                        .file_name()
                                        .and_then(|f| f.to_str())
                                        .map(|name| {
                                            allowed
                                                .iter()
                                                .any(|&a| name == a || name.starts_with(a))
                                        })
                                        .unwrap_or(false)
                                        || path_str.starts_with("/app/")
                                        || path_str.starts_with("/snap/")
                                        || path_str.contains(".var/app/")
                                        || std::path::Path::new("/.flatpak-info").exists();
                                    if !is_allowed {
                                        tracing::warn!(
                                            "Rejected unauthorized process attempting to access clipboard IPC: {:?} (PID {})",
                                            exe_path,
                                            pid
                                        );
                                        continue;
                                    }
                                }
                            }
                        }
                        Ok(cred) => {
                            tracing::warn!(
                                "Rejected unauthorized IPC connection from UID {} (expected UID {})",
                                cred.uid(),
                                current_uid
                            );
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!("Failed to query IPC peer credentials: {}", e);
                            continue;
                        }
                    }

                    let repo_cloned = repo.clone();
                    let blob_cloned = blob_store.clone();
                    let crypto_cloned = Arc::clone(&crypto);
                    let config_cloned = Arc::clone(&config);
                    let paused_cloned = Arc::clone(&is_paused);
                    let tracker_cloned = peer_tracker.clone();
                    let pending_cloned = Arc::clone(&pending_pairings);
                    let echo_tracker_cloned = echo_tracker.clone();
                    let auth_token_cloned = Arc::clone(&auth_token);

                    tokio::spawn(async move {
                        if let Err(e) = Self::handle_client(
                            stream,
                            repo_cloned,
                            blob_cloned,
                            crypto_cloned,
                            config_cloned,
                            paused_cloned,
                            start_time,
                            tracker_cloned,
                            pending_cloned,
                            echo_tracker_cloned,
                            auth_token_cloned,
                        )
                        .await
                        {
                            debug!("Client connection terminated: {}", e);
                        }
                    });
                }
                Err(e) => {
                    error!("Error accepting IPC connection: {}", e);
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn handle_client(
        stream: UnixStream,
        repo: SqliteRepository,
        blob_store: BlobStore,
        crypto: Arc<CryptoEngine>,
        config: Arc<RwLock<AppConfig>>,
        is_paused: Arc<AtomicBool>,
        start_time: Instant,
        peer_tracker: crate::peer_discovery::PeerTracker,
        pending_pairings: PendingPairingsMap,
        echo_tracker: crate::sync_service::SyncedEchoTracker,
        auth_token: Arc<String>,
    ) -> Result<()> {
        let mut authenticated = auth_token.is_empty();
        let (mut reader, mut writer) = stream.into_split();

        while let Ok(request) = read_message::<_, IpcRequest>(&mut reader).await {
            if let IpcRequest::Authenticate {
                auth_token: ref token,
            } = request
            {
                if token == auth_token.as_str() {
                    authenticated = true;
                    write_message(&mut writer, &IpcResponse::Authenticated).await?;
                } else {
                    tracing::warn!("Rejected IPC client: invalid ephemeral auth_token");
                    write_message(
                        &mut writer,
                        &IpcResponse::Error(
                            "Authentication failed: invalid session token".to_string(),
                        ),
                    )
                    .await?;
                    break;
                }
                continue;
            }

            if !authenticated {
                tracing::warn!(
                    "Rejected unauthenticated IPC request: ephemeral handshake required"
                );
                write_message(
                    &mut writer,
                    &IpcResponse::Error(
                        "Unauthenticated: ephemeral auth_token handshake required".to_string(),
                    ),
                )
                .await?;
                break;
            }
            let response = match request {
                IpcRequest::GetEntries {
                    limit,
                    offset,
                    filter,
                    pinned_only,
                } => {
                    let repo_c = repo.clone();
                    let crypto_c = Arc::clone(&crypto);
                    match tokio::task::spawn_blocking(move || {
                        let mut entries = repo_c.list(limit, offset, filter, pinned_only)?;
                        for e in &mut entries {
                            decrypt_entry(e, &repo_c, &crypto_c);
                        }
                        Ok::<_, clipboard_history_core::error::CoreError>(entries)
                    })
                    .await
                    {
                        Ok(Ok(entries)) => IpcResponse::Entries(entries),
                        Ok(Err(e)) => IpcResponse::Error(e.to_string()),
                        Err(e) => IpcResponse::Error(format!("Task join error: {}", e)),
                    }
                }

                IpcRequest::Search {
                    query,
                    limit,
                    offset,
                } => {
                    let repo_c = repo.clone();
                    let crypto_c = Arc::clone(&crypto);
                    match tokio::task::spawn_blocking(move || {
                        let mut entries = repo_c.search(&query, limit, offset)?;
                        for e in &mut entries {
                            decrypt_entry(e, &repo_c, &crypto_c);
                        }
                        Ok::<_, clipboard_history_core::error::CoreError>(entries)
                    })
                    .await
                    {
                        Ok(Ok(entries)) => IpcResponse::Entries(entries),
                        Ok(Err(e)) => IpcResponse::Error(e.to_string()),
                        Err(e) => IpcResponse::Error(format!("Task join error: {}", e)),
                    }
                }

                IpcRequest::GetEntry { id } => match repo.get_by_id(&id) {
                    Ok(mut entry) => {
                        decrypt_entry(&mut entry, &repo, &crypto);
                        IpcResponse::Entry(Box::new(Some(entry)))
                    }
                    Err(_) => IpcResponse::Entry(Box::new(None)),
                },

                IpcRequest::PinEntry { id } => {
                    let entry_res = repo.get_by_id(&id);
                    let (hash_opt, mut entry_opt) = match entry_res {
                        Ok(e) => (Some(e.content_hash.clone()), Some(e)),
                        Err(_) => {
                            if let Ok(Some(s)) = repo.get_snippet(&id) {
                                let hash = format!("snippet_{}", s.label);
                                let mut clip = ClipboardEntry::new_text(
                                    s.content.clone(),
                                    hash.clone(),
                                    vec!["text/plain".to_string()],
                                    Some("Snippet".to_string()),
                                );
                                clip.is_pinned = true;
                                (Some(hash), Some(clip))
                            } else {
                                (None, None)
                            }
                        }
                    };
                    match repo.set_pinned(&id, true) {
                        Ok(_) => {
                            if let Some(content_hash) = hash_opt {
                                let sync_cfg = config.read().await.sync.clone();
                                if sync_cfg.enabled {
                                    let active_peers = peer_tracker.get_all_peers().await;
                                    let (blob_payload, thumbnail_payload) =
                                        if let Some(ref mut entry) = entry_opt {
                                            entry.is_pinned = true;
                                            crate::sync_service::decrypt_entry_for_transit(
                                                entry, &repo, &crypto,
                                            );
                                            if entry.entry_type
                                                == clipboard_history_core::domain::EntryType::Image
                                            {
                                                let enc =
                                                    config.read().await.security.encryption_enabled;
                                                let b = crate::sync_service::read_image_blob(
                                                    entry,
                                                    &blob_store,
                                                    &crypto,
                                                    enc,
                                                );
                                                let t = crate::sync_service::read_thumbnail_blob(
                                                    entry,
                                                    b.as_deref(),
                                                    &blob_store,
                                                    &crypto,
                                                    enc,
                                                );
                                                (b, t)
                                            } else {
                                                (None, None)
                                            }
                                        } else {
                                            (None, None)
                                        };
                                    let msg = clipboard_history_core::sync::SyncMessage::PinSync {
                                        origin_device: sync_cfg.device_name.clone(),
                                        content_hash,
                                        is_pinned: true,
                                        entry: entry_opt.map(Box::new),
                                        blob_payload,
                                        thumbnail_payload,
                                    };
                                    crate::sync_service::broadcast_sync_message_tracked(
                                        &sync_cfg,
                                        &active_peers,
                                        msg,
                                        Some((Arc::clone(&config), peer_tracker.clone())),
                                    );
                                }
                            }
                            IpcResponse::Success
                        }
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::UnpinEntry { id } => {
                    let hash_opt = match repo.get_by_id(&id) {
                        Ok(e) => Some(e.content_hash),
                        Err(_) => repo
                            .get_snippet(&id)
                            .ok()
                            .flatten()
                            .map(|s| format!("snippet_{}", s.label)),
                    };
                    match repo.set_pinned(&id, false) {
                        Ok(_) => {
                            if let Some(content_hash) = hash_opt {
                                let sync_cfg = config.read().await.sync.clone();
                                if sync_cfg.enabled {
                                    let active_peers = peer_tracker.get_all_peers().await;
                                    let msg = clipboard_history_core::sync::SyncMessage::PinSync {
                                        origin_device: sync_cfg.device_name.clone(),
                                        content_hash,
                                        is_pinned: false,
                                        entry: None,
                                        blob_payload: None,
                                        thumbnail_payload: None,
                                    };
                                    crate::sync_service::broadcast_sync_message_tracked(
                                        &sync_cfg,
                                        &active_peers,
                                        msg,
                                        Some((Arc::clone(&config), peer_tracker.clone())),
                                    );
                                }
                            }
                            IpcResponse::Success
                        }
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::DeleteEntry { id } => match repo.delete(&id) {
                    Ok(_) => IpcResponse::Success,
                    Err(e) => IpcResponse::Error(e.to_string()),
                },

                IpcRequest::ClearHistory { include_pinned } => {
                    let repo_c = repo.clone();
                    let blob_c = blob_store.clone();
                    let clear_res = tokio::task::spawn_blocking(move || {
                        repo_c.clear(include_pinned)?;
                        if let Ok(active_hashes) = repo_c.get_all_blob_hashes() {
                            let _ = blob_c.cleanup_orphans(&active_hashes);
                        }
                        Ok::<_, clipboard_history_core::error::CoreError>(())
                    })
                    .await;

                    match clear_res {
                        Ok(Ok(())) => {
                            // If Network Sync is enabled, broadcast ClearHistorySync to all paired devices
                            let sync_cfg = config.read().await.sync.clone();
                            if sync_cfg.enabled {
                                let active_peers = peer_tracker.get_all_peers().await;
                                let clear_msg =
                                    clipboard_history_core::sync::SyncMessage::ClearHistorySync {
                                        origin_device: sync_cfg.device_name.clone(),
                                        include_pinned,
                                    };
                                crate::sync_service::broadcast_sync_message_tracked(
                                    &sync_cfg,
                                    &active_peers,
                                    clear_msg,
                                    Some((Arc::clone(&config), peer_tracker.clone())),
                                );
                            }

                            IpcResponse::Success
                        }
                        Ok(Err(e)) => IpcResponse::Error(e.to_string()),
                        Err(e) => IpcResponse::Error(format!("Task join error: {}", e)),
                    }
                }

                IpcRequest::GetStatus => {
                    let total = repo.count().unwrap_or(0);
                    let db_size = fs::metadata(repo.db_path()).map(|m| m.len()).unwrap_or(0);
                    let status = DaemonStatus {
                        total_entries: total,
                        is_paused: is_paused.load(Ordering::Relaxed),
                        uptime_secs: start_time.elapsed().as_secs(),
                        db_size_bytes: db_size,
                    };
                    IpcResponse::Status(status)
                }

                IpcRequest::SetPause { paused } => {
                    is_paused.store(paused, Ordering::Relaxed);
                    info!("Clipboard monitoring set to paused={}", paused);
                    IpcResponse::Success
                }

                IpcRequest::GetConfig => {
                    let cfg = config.read().await.clone();
                    IpcResponse::Config(Box::new(cfg))
                }

                IpcRequest::UpdateConfig { config: new_cfg } => {
                    let mut guard = config.write().await;
                    let preserved_trusted = guard.sync.trusted_peers.clone();
                    let preserved_pins = guard.sync.peer_pins.clone();
                    let preserved_names = guard.sync.peer_names.clone();
                    let preserved_trusted_addrs: Vec<String> = guard
                        .sync
                        .peer_addresses
                        .iter()
                        .filter(|addr| {
                            let name = preserved_names
                                .get(addr.as_str())
                                .map(String::as_str)
                                .unwrap_or("");
                            guard.sync.is_peer_trusted(addr, name)
                        })
                        .cloned()
                        .collect();
                    *guard = *new_cfg;
                    guard.sync.trusted_peers = preserved_trusted;
                    guard.sync.peer_pins = preserved_pins;
                    guard.sync.peer_names = preserved_names;
                    for addr in preserved_trusted_addrs {
                        let clean = clipboard_history_core::sync::clean_ip_address(&addr);
                        if !clean.is_empty()
                            && !guard.sync.peer_addresses.iter().any(|existing| {
                                clipboard_history_core::sync::clean_ip_address(existing) == clean
                            })
                        {
                            guard.sync.peer_addresses.push(addr);
                        }
                    }
                    let save_res = guard.save(AppConfig::config_path());
                    if let Err(e) = save_res {
                        IpcResponse::Error(e.to_string())
                    } else {
                        IpcResponse::Success
                    }
                }

                IpcRequest::GetSyncPeers => {
                    let peers = peer_tracker.get_peer_descriptions().await;
                    IpcResponse::SyncPeers(peers)
                }

                IpcRequest::GetDetailedPeers => {
                    use clipboard_history_core::sync::{clean_ip_address, format_peer_socket_addr};

                    let sync_cfg = config.read().await.sync.clone();
                    let sync_enabled = sync_cfg.enabled;
                    let tracker_entries = peer_tracker.get_detailed_entries().await;

                    let mut by_ip: HashMap<String, DetailedPeerInfo> = HashMap::new();
                    let mut name_only_peers: Vec<DetailedPeerInfo> = Vec::new();

                    for (dev_name, addr, last_seen_secs) in tracker_entries {
                        let clean_ip = clean_ip_address(&addr);
                        if clean_ip.is_empty() {
                            continue;
                        }
                        let resolved_name = if !dev_name.trim().is_empty() {
                            dev_name
                        } else {
                            sync_cfg
                                .name_for_peer(&addr)
                                .or_else(|| sync_cfg.name_for_peer(&clean_ip))
                                .unwrap_or_else(|| clean_ip.clone())
                        };
                        let is_trusted = sync_cfg.is_peer_trusted(&addr, &resolved_name);
                        by_ip.insert(
                            clean_ip.clone(),
                            DetailedPeerInfo {
                                device_name: resolved_name,
                                address: addr,
                                clean_ip,
                                is_trusted,
                                is_online: true,
                                last_seen_secs: Some(last_seen_secs),
                                sync_enabled,
                            },
                        );
                    }

                    for peer_addr in &sync_cfg.peer_addresses {
                        let clean_ip = clean_ip_address(peer_addr);
                        if clean_ip.is_empty() || by_ip.contains_key(&clean_ip) {
                            continue;
                        }
                        let resolved_name = sync_cfg
                            .name_for_peer(peer_addr)
                            .or_else(|| sync_cfg.name_for_peer(&clean_ip))
                            .unwrap_or_else(|| clean_ip.clone());
                        let is_trusted = sync_cfg.is_peer_trusted(peer_addr, &resolved_name);
                        by_ip.insert(
                            clean_ip.clone(),
                            DetailedPeerInfo {
                                device_name: resolved_name,
                                address: peer_addr.clone(),
                                clean_ip,
                                is_trusted,
                                is_online: false,
                                last_seen_secs: None,
                                sync_enabled,
                            },
                        );
                    }

                    for trusted in &sync_cfg.trusted_peers {
                        if trusted.contains('.') || trusted.contains(':') {
                            let clean_ip = clean_ip_address(trusted);
                            if !clean_ip.is_empty()
                                && clean_ip.parse::<std::net::IpAddr>().is_ok()
                                && !by_ip.contains_key(&clean_ip)
                            {
                                let resolved_name = sync_cfg
                                    .name_for_peer(trusted)
                                    .or_else(|| sync_cfg.name_for_peer(&clean_ip))
                                    .unwrap_or_else(|| clean_ip.clone());
                                by_ip.insert(
                                    clean_ip.clone(),
                                    DetailedPeerInfo {
                                        device_name: resolved_name,
                                        address: format_peer_socket_addr(
                                            &clean_ip,
                                            sync_cfg.listen_port,
                                        ),
                                        clean_ip,
                                        is_trusted: true,
                                        is_online: false,
                                        last_seen_secs: None,
                                        sync_enabled,
                                    },
                                );
                            }
                        } else {
                            let already_present = by_ip
                                .values()
                                .any(|p| p.device_name == *trusted || p.clean_ip == *trusted);
                            if !already_present
                                && !name_only_peers.iter().any(|p| p.device_name == *trusted)
                            {
                                name_only_peers.push(DetailedPeerInfo {
                                    device_name: trusted.clone(),
                                    address: trusted.clone(),
                                    clean_ip: String::new(),
                                    is_trusted: true,
                                    is_online: false,
                                    last_seen_secs: None,
                                    sync_enabled,
                                });
                            }
                        }
                    }

                    let mut detailed: Vec<DetailedPeerInfo> =
                        by_ip.into_values().chain(name_only_peers).collect();
                    detailed.sort_by(|a, b| {
                        (!a.is_trusted, !a.is_online, a.device_name.to_lowercase()).cmp(&(
                            !b.is_trusted,
                            !b.is_online,
                            b.device_name.to_lowercase(),
                        ))
                    });
                    IpcResponse::DetailedPeers(detailed)
                }

                IpcRequest::TriggerSyncScan => {
                    peer_tracker.trigger_scan().await;

                    let (sync_cfg, enc_enabled, max_entries) = {
                        let c = config.read().await;
                        (
                            c.sync.clone(),
                            c.security.encryption_enabled,
                            c.general.max_entries,
                        )
                    };
                    let active_peers = peer_tracker.get_all_peers().await;
                    let repo_clone = repo.clone();
                    let blob_clone = blob_store.clone();
                    let crypto_clone = crypto.clone();
                    let echo_tracker_clone = echo_tracker.clone();
                    let cfg_arc_scan = config.clone();
                    let tracker_scan = peer_tracker.clone();

                    tokio::spawn(async move {
                        let mut targets: Vec<(String, String)> = Vec::new();
                        let mut seen_ips: Vec<String> = Vec::new();

                        let mut push_target = |addr: &str, dev_name: &str| {
                            let clean = clipboard_history_core::sync::clean_ip_address(addr);
                            if clean.is_empty() || seen_ips.contains(&clean) {
                                return;
                            }
                            if clean.parse::<std::net::IpAddr>().is_ok()
                                || addr.contains('.')
                                || addr.contains(':')
                            {
                                seen_ips.push(clean);
                                targets.push((addr.to_string(), dev_name.to_string()));
                            }
                        };

                        for (addr, dev_name) in &active_peers {
                            if sync_cfg.is_peer_trusted(addr, dev_name) {
                                push_target(addr, dev_name);
                            }
                        }
                        for peer in &sync_cfg.peer_addresses {
                            let known_name = sync_cfg.name_for_peer(peer).unwrap_or_default();
                            if sync_cfg.is_peer_trusted(peer, &known_name) {
                                push_target(peer, &known_name);
                            }
                        }
                        for peer in &sync_cfg.trusted_peers {
                            if peer.contains('.') || peer.contains(':') {
                                let known_name = sync_cfg.name_for_peer(peer).unwrap_or_default();
                                push_target(peer, &known_name);
                            }
                        }

                        for (peer, dev_name) in targets {
                            let pin = sync_cfg.pin_for_peer(&peer, &dev_name);
                            let _ = crate::sync_service::perform_mutual_history_sync_tracked(
                                &peer,
                                &pin,
                                &sync_cfg.device_name,
                                crate::sync_service::MutualSyncContext {
                                    repo: repo_clone.clone(),
                                    blob_store: blob_clone.clone(),
                                    crypto: crypto_clone.clone(),
                                    encryption_enabled: enc_enabled,
                                    max_entries,
                                    echo_tracker: echo_tracker_clone.clone(),
                                    cleanup: Some((
                                        Arc::clone(&cfg_arc_scan),
                                        tracker_scan.clone(),
                                    )),
                                },
                            )
                            .await;
                        }
                    });

                    IpcResponse::Success
                }

                IpcRequest::GetTrustedPeers => {
                    let peers = config.read().await.sync.trusted_peers.clone();
                    IpcResponse::TrustedPeers(peers)
                }

                IpcRequest::GetPendingPairingRequests => {
                    let map = pending_pairings.read().await;
                    let list = map.values().map(|v| v.info.clone()).collect();
                    IpcResponse::PendingPairings(list)
                }

                IpcRequest::RespondPairingRequest { request_id, accept } => {
                    let mut map = pending_pairings.write().await;
                    if let Some(item) = map.remove(&request_id) {
                        if let Some(nid) = item.notif_id {
                            tokio::spawn(async move {
                                crate::notification::close_notification(nid).await;
                            });
                        }
                        let _ = item.tx.send(accept);
                    }
                    IpcResponse::Success
                }

                IpcRequest::UnpairPeer { peer_identifier } => {
                    let clean_id = clipboard_history_core::sync::clean_ip_address(&peer_identifier);
                    let (matching_addrs, matching_names) =
                        peer_tracker.find_aliases(&peer_identifier).await;

                    let mut identifiers =
                        Vec::with_capacity(1 + matching_addrs.len() + matching_names.len());
                    identifiers.push(peer_identifier.clone());
                    identifiers.extend(matching_addrs.iter().cloned());
                    identifiers.extend(matching_names.iter().cloned());

                    let (removed_keys, known_pin, my_dev, listen_port) = {
                        let mut cfg = config.write().await;
                        let name_hint = matching_names
                            .first()
                            .cloned()
                            .or_else(|| cfg.sync.name_for_peer(&peer_identifier))
                            .unwrap_or_default();
                        let pin = cfg.sync.pin_for_peer(&peer_identifier, &name_hint);
                        let removed = cfg.sync.purge_peer(&identifiers);
                        let _ = cfg.save(AppConfig::config_path());
                        (
                            removed,
                            pin,
                            cfg.sync.device_name.clone(),
                            cfg.sync.listen_port,
                        )
                    };

                    peer_tracker.remove_peer(&peer_identifier).await;
                    if !clean_id.is_empty() {
                        peer_tracker.remove_by_clean_ip(&clean_id).await;
                    }
                    for a in &matching_addrs {
                        peer_tracker.remove_peer(a).await;
                        peer_tracker.remove_by_clean_ip(a).await;
                    }
                    for n in &matching_names {
                        peer_tracker.remove_peer(n).await;
                    }
                    for k in &removed_keys {
                        peer_tracker.remove_peer(k).await;
                        peer_tracker.remove_by_clean_ip(k).await;
                    }

                    let mut candidate_addrs = Vec::new();
                    let mut add_candidate = |addr: &str| {
                        if addr.is_empty() {
                            return;
                        }
                        for candidate in clipboard_history_core::sync::build_candidate_sync_addrs(
                            addr,
                            listen_port,
                        ) {
                            if !candidate_addrs.contains(&candidate) {
                                candidate_addrs.push(candidate);
                            }
                        }
                    };

                    add_candidate(&peer_identifier);
                    for a in &matching_addrs {
                        add_candidate(a);
                    }
                    for k in &removed_keys {
                        add_candidate(k);
                    }
                    for n in &matching_names {
                        add_candidate(n);
                    }

                    tokio::spawn(async move {
                        let _ = notify_peer_unpair(
                            &candidate_addrs,
                            &my_dev,
                            &known_pin,
                            std::time::Duration::from_secs(3),
                        )
                        .await;
                    });

                    IpcResponse::Success
                }

                IpcRequest::UnpairAllPeers => {
                    use clipboard_history_core::sync::{
                        build_candidate_sync_addrs, clean_ip_address,
                    };

                    let tracker_peers = peer_tracker.get_all_peers().await;
                    let (targets, my_dev) = {
                        let mut cfg = config.write().await;
                        let my_dev = cfg.sync.device_name.clone();
                        let listen_port = cfg.sync.listen_port;
                        let mut by_key: HashMap<String, (Vec<String>, String)> = HashMap::new();

                        let mut push_target = |raw_addr: &str, name_hint: &str| {
                            let clean = clean_ip_address(raw_addr);
                            if clean.is_empty() {
                                return;
                            }
                            let key = if clean.parse::<std::net::IpAddr>().is_ok()
                                || raw_addr.contains('.')
                                || raw_addr.contains(':')
                            {
                                clean.clone()
                            } else if !name_hint.is_empty() {
                                name_hint.to_string()
                            } else {
                                return;
                            };
                            let pin = cfg.sync.pin_for_peer(raw_addr, name_hint);
                            let entry = by_key
                                .entry(key)
                                .or_insert_with(|| (Vec::new(), pin.clone()));
                            if clipboard_history_core::sync::is_public_pairing_pin(&entry.1)
                                && !clipboard_history_core::sync::is_public_pairing_pin(&pin)
                            {
                                entry.1 = pin;
                            }
                            for candidate in build_candidate_sync_addrs(raw_addr, listen_port) {
                                if entry.0.len() < 2 && !entry.0.contains(&candidate) {
                                    entry.0.push(candidate);
                                }
                            }
                        };

                        for (addr, dev_name) in &tracker_peers {
                            if cfg.sync.is_peer_trusted(addr, dev_name) {
                                push_target(addr, dev_name);
                            }
                        }
                        let addr_list = cfg.sync.peer_addresses.clone();
                        for addr in &addr_list {
                            let name_hint = cfg.sync.name_for_peer(addr).unwrap_or_default();
                            if cfg.sync.is_peer_trusted(addr, &name_hint) {
                                push_target(addr, &name_hint);
                            }
                        }
                        let trusted_list = cfg.sync.trusted_peers.clone();
                        for trusted in &trusted_list {
                            if trusted.contains('.') || trusted.contains(':') {
                                let name_hint = cfg.sync.name_for_peer(trusted).unwrap_or_default();
                                push_target(trusted, &name_hint);
                            }
                        }

                        cfg.sync.trusted_peers.clear();
                        cfg.sync.peer_pins.clear();
                        cfg.sync.peer_names.clear();
                        cfg.sync.peer_addresses.clear();
                        cfg.sync.enabled = false;
                        let _ = cfg.save(AppConfig::config_path());

                        let list: Vec<(Vec<String>, String)> = by_key.into_values().collect();
                        (list, my_dev)
                    };

                    peer_tracker.clear_all().await;

                    let total = targets.len();
                    let mut join_set = tokio::task::JoinSet::new();
                    for (candidates, pin) in targets {
                        let dev = my_dev.clone();
                        join_set.spawn(async move {
                            notify_peer_unpair(
                                &candidates,
                                &dev,
                                &pin,
                                std::time::Duration::from_millis(1500),
                            )
                            .await
                        });
                    }

                    let mut notified = 0usize;
                    while let Some(res) = join_set.join_next().await {
                        if matches!(res, Ok(true)) {
                            notified += 1;
                        }
                    }

                    IpcResponse::UnpairAllResult { total, notified }
                }

                IpcRequest::SendPairingRequest { peer_address } => {
                    use clipboard_history_core::sync::{
                        build_candidate_sync_addrs, clean_ip_address, format_peer_socket_addr,
                        read_sync_message, send_sync_message, split_host_and_port, SyncMessage,
                    };
                    use std::time::Duration;
                    use tokio::io::AsyncWriteExt;

                    let current = config.read().await.sync.clone();
                    let my_dev = current.device_name.clone();
                    let my_pin = current.pairing_pin.clone();
                    let request_id = format!("{:x}", rand::random::<u128>());

                    let candidate_addrs =
                        build_candidate_sync_addrs(&peer_address, current.listen_port);

                    let mut connected: Option<(tokio::net::TcpStream, String)> = None;
                    for addr in &candidate_addrs {
                        if let Ok(Ok(stream)) = tokio::time::timeout(
                            Duration::from_secs(4),
                            tokio::net::TcpStream::connect(addr),
                        )
                        .await
                        {
                            connected = Some((stream, addr.clone()));
                            break;
                        }
                    }

                    if let Some((mut stream, connected_addr)) = connected {
                        let socket_clean_ip = stream
                            .peer_addr()
                            .ok()
                            .map(|sa| clean_ip_address(&sa.ip().to_string()))
                            .filter(|s| !s.is_empty());
                        let (mut reader, mut writer) = stream.split();
                        let pair_req = SyncMessage::PairingRequest {
                            origin_device: my_dev.clone(),
                            pairing_pin: my_pin.clone(),
                            request_id: request_id.clone(),
                            listen_port: Some(current.listen_port),
                        };

                        let send_res = tokio::time::timeout(
                            Duration::from_secs(5),
                            send_sync_message(&mut writer, "CH_PAIRING_V1", &pair_req),
                        )
                        .await;
                        match send_res {
                            Err(_) => {
                                let _ = writer.shutdown().await;
                                IpcResponse::PairingResult {
                                    success: false,
                                    message: "Timed out sending pairing request".to_string(),
                                    peer_address: peer_address.clone(),
                                    device_name: String::new(),
                                }
                            }
                            Ok(Err(e)) => {
                                let _ = writer.shutdown().await;
                                IpcResponse::PairingResult {
                                    success: false,
                                    message: format!("Failed to send pairing request: {}", e),
                                    peer_address: peer_address.clone(),
                                    device_name: String::new(),
                                }
                            }
                            Ok(Ok(())) => {
                                // Wait up to 50 seconds for peer's user to accept/reject
                                let response_fut = read_sync_message(&mut reader, "CH_PAIRING_V1");
                                let resp_result =
                                    tokio::time::timeout(Duration::from_secs(50), response_fut)
                                        .await;
                                let _ = writer.shutdown().await;

                                match resp_result {
                                    Ok(Ok(SyncMessage::PairingResponse {
                                        accepted: true,
                                        device_name,
                                        pairing_pin: resp_pairing_pin,
                                        listen_port: resp_listen_port,
                                        ..
                                    })) => {
                                        let (raw_host, port_opt) =
                                            split_host_and_port(&connected_addr);
                                        let clean_ip = socket_clean_ip
                                            .unwrap_or_else(|| clean_ip_address(&raw_host));
                                        let connected_port = resp_listen_port
                                            .or(port_opt)
                                            .unwrap_or(current.listen_port);
                                        let normalized_peer_addr = format_peer_socket_addr(
                                            &clean_ip,
                                            connected_port,
                                        );

                                        let mut cfg = config.write().await;
                                        if !clean_ip.is_empty()
                                            && !cfg.sync.trusted_peers.contains(&clean_ip)
                                        {
                                            cfg.sync.trusted_peers.push(clean_ip.clone());
                                        }
                                        if !device_name.is_empty()
                                            && !cfg.sync.trusted_peers.contains(&device_name)
                                        {
                                            cfg.sync.trusted_peers.push(device_name.clone());
                                        }
                                        cfg.sync.peer_addresses.retain(|p| {
                                            clean_ip_address(p) != clean_ip
                                        });
                                        if !normalized_peer_addr.is_empty() {
                                            cfg.sync
                                                .peer_addresses
                                                .push(normalized_peer_addr.clone());
                                        }
                                        cfg.sync.set_peer_name(&clean_ip, &device_name);
                                        if let Some(ref remote_pin) = resp_pairing_pin {
                                            let trimmed_pin = remote_pin.trim();
                                            if !trimmed_pin.is_empty() {
                                                if !clean_ip.is_empty() {
                                                    cfg.sync.peer_pins.insert(
                                                        clean_ip.clone(),
                                                        trimmed_pin.to_string(),
                                                    );
                                                }
                                                if !device_name.is_empty() {
                                                    cfg.sync.peer_pins.insert(
                                                        device_name.clone(),
                                                        trimmed_pin.to_string(),
                                                    );
                                                }
                                            }
                                        }
                                        cfg.sync.enabled = true;
                                        let sync_pin = cfg
                                            .sync
                                            .pin_for_peer(&normalized_peer_addr, &device_name);
                                        let _ = cfg.save(AppConfig::config_path());
                                        drop(cfg);

                                        peer_tracker
                                            .add_or_update(
                                                normalized_peer_addr.clone(),
                                                device_name.clone(),
                                            )
                                            .await;

                                        // Trigger immediate mutual history sync with newly paired peer
                                        let repo_sync = repo.clone();
                                        let blob_sync = blob_store.clone();
                                        let crypto_sync = crypto.clone();
                                        let peer_sync = normalized_peer_addr.clone();
                                        let my_dev_sync = my_dev.clone();
                                        let (enc_enabled, max_entries) = {
                                            let c = config.read().await;
                                            (c.security.encryption_enabled, c.general.max_entries)
                                        };
                                        let echo_tracker_sync = echo_tracker.clone();
                                        let cfg_arc_sync = Arc::clone(&config);
                                        let tracker_sync = peer_tracker.clone();

                                        tokio::spawn(async move {
                                            crate::sync_service::perform_mutual_history_sync_tracked(
                                                &peer_sync,
                                                &sync_pin,
                                                &my_dev_sync,
                                                crate::sync_service::MutualSyncContext {
                                                    repo: repo_sync,
                                                    blob_store: blob_sync,
                                                    crypto: crypto_sync,
                                                    encryption_enabled: enc_enabled,
                                                    max_entries,
                                                    echo_tracker: echo_tracker_sync,
                                                    cleanup: Some((cfg_arc_sync, tracker_sync)),
                                                },
                                            )
                                            .await;
                                        });

                                        IpcResponse::PairingResult {
                                            success: true,
                                            message: format!(
                                                "Successfully paired with '{}'!",
                                                device_name
                                            ),
                                            peer_address: normalized_peer_addr,
                                            device_name,
                                        }
                                    }
                                    Ok(Ok(SyncMessage::PairingResponse {
                                        accepted: false,
                                        message,
                                        ..
                                    })) => IpcResponse::PairingResult {
                                        success: false,
                                        message: format!("Pairing rejected: {}", message),
                                        peer_address: peer_address.clone(),
                                        device_name: String::new(),
                                    },
                                    Ok(Err(e)) => IpcResponse::PairingResult {
                                        success: false,
                                        message: format!(
                                            "Protocol error while receiving response: {}",
                                            e
                                        ),
                                        peer_address: peer_address.clone(),
                                        device_name: String::new(),
                                    },
                                    Err(_) => IpcResponse::PairingResult {
                                        success: false,
                                        message: "No response received from remote device (timeout). Ensure the device is powered on and connected to the network.".to_string(),
                                        peer_address: peer_address.clone(),
                                        device_name: String::new(),
                                    },
                                    _ => IpcResponse::PairingResult {
                                        success: false,
                                        message: "Unknown response type received.".to_string(),
                                        peer_address: peer_address.clone(),
                                        device_name: String::new(),
                                    },
                                }
                            }
                        }
                    } else {
                        IpcResponse::PairingResult {
                            success: false,
                            message: format!(
                                "Failed to connect to target device ({}). Ensure the device is powered on and on the same network.",
                                peer_address
                            ),
                            peer_address: peer_address.clone(),
                            device_name: String::new(),
                        }
                    }
                }

                IpcRequest::GetBlob { hash } => {
                    let enc = config.read().await.security.encryption_enabled;
                    let blob_c = blob_store.clone();
                    let crypto_c = Arc::clone(&crypto);
                    match tokio::task::spawn_blocking(move || {
                        if enc {
                            blob_c
                                .read_decrypted(&hash, &crypto_c)
                                .or_else(|_| blob_c.read(&hash))
                        } else {
                            blob_c.read(&hash)
                        }
                    })
                    .await
                    {
                        Ok(Ok(bytes)) => IpcResponse::Blob(bytes),
                        Ok(Err(e)) => IpcResponse::Error(e.to_string()),
                        Err(e) => IpcResponse::Error(format!("Task join error: {}", e)),
                    }
                }

                IpcRequest::AddManualEntry { text } => {
                    let enc_enabled = config.read().await.security.encryption_enabled;
                    let hash = BlobStore::compute_hash(text.as_bytes());
                    let mut entry = ClipboardEntry::new_text(
                        text,
                        hash.clone(),
                        vec!["text/plain".to_string()],
                        Some("cli".to_string()),
                    );
                    let orig_id = entry.id.clone();
                    let mut wrapped_dek_opt = None;
                    if enc_enabled {
                        let already_exists = repo.get_by_hash(&hash).ok().flatten().is_some();
                        if !already_exists {
                            if let Ok(wrapped_dek) = crypto.encrypt_entry_envelope(&mut entry) {
                                wrapped_dek_opt = Some(wrapped_dek);
                            } else {
                                entry.preview =
                                    crypto.encrypt_str(&entry.preview).unwrap_or(entry.preview);
                                entry.text_content =
                                    entry.text_content.and_then(|t| crypto.encrypt_str(&t).ok());
                                entry.html_content =
                                    entry.html_content.and_then(|h| crypto.encrypt_str(&h).ok());
                            }
                        } else {
                            entry.preview =
                                crypto.encrypt_str(&entry.preview).unwrap_or(entry.preview);
                            entry.text_content =
                                entry.text_content.and_then(|t| crypto.encrypt_str(&t).ok());
                            entry.html_content =
                                entry.html_content.and_then(|h| crypto.encrypt_str(&h).ok());
                        }
                    }

                    match repo.insert_or_update(&entry) {
                        Ok(mut saved) => {
                            if let Some(wrapped_dek) = wrapped_dek_opt {
                                if saved.id == orig_id {
                                    let _ = repo.insert_entry_dek(&saved.id, &wrapped_dek, &[]);
                                }
                            }
                            let sync_cfg = config.read().await.sync.clone();
                            if sync_cfg.enabled {
                                crate::sync_service::decrypt_entry_for_transit(
                                    &mut saved, &repo, &crypto,
                                );
                                let active_peers = peer_tracker.get_all_peers().await;
                                let msg = clipboard_history_core::sync::SyncMessage::EntrySync {
                                    origin_device: sync_cfg.device_name.clone(),
                                    entry: Box::new(saved),
                                    blob_payload: None,
                                    thumbnail_payload: None,
                                    is_history_batch: false,
                                };
                                crate::sync_service::broadcast_sync_message_tracked(
                                    &sync_cfg,
                                    &active_peers,
                                    msg,
                                    Some((Arc::clone(&config), peer_tracker.clone())),
                                );
                            }
                            IpcResponse::Success
                        }
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::ListSnippets { category } => {
                    match repo.list_snippets(category.as_deref()) {
                        Ok(snippets) => IpcResponse::Snippets(snippets),
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::CreateSnippet {
                    label,
                    content,
                    category,
                } => {
                    let snippet = Snippet::new(label, content, category);
                    match repo.insert_snippet(&snippet) {
                        Ok(s) => IpcResponse::Snippet(Box::new(s)),
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::UpdateSnippet { snippet } => match repo.update_snippet(&snippet) {
                    Ok(_) => IpcResponse::Success,
                    Err(e) => IpcResponse::Error(e.to_string()),
                },

                IpcRequest::DeleteSnippet { id } => match repo.delete_snippet(&id) {
                    Ok(_) => IpcResponse::Success,
                    Err(e) => IpcResponse::Error(e.to_string()),
                },

                IpcRequest::UseSnippet { id } => {
                    let _ = repo.touch_snippet(&id);
                    IpcResponse::Success
                }

                IpcRequest::CheckFirewall => {
                    match tokio::task::spawn_blocking(clipboard_history_core::check_firewall_status)
                        .await
                    {
                        Ok(result) => IpcResponse::FirewallStatus(result),
                        Err(e) => IpcResponse::Error(format!("Task join error: {}", e)),
                    }
                }

                IpcRequest::PerformOcr { blob_hash } => {
                    let is_encrypted = config.read().await.security.encryption_enabled;
                    let image_res = if is_encrypted {
                        blob_store
                            .read_decrypted(&blob_hash, &crypto)
                            .or_else(|_| blob_store.read(&blob_hash))
                    } else {
                        blob_store.read(&blob_hash)
                    };

                    match image_res {
                        Ok(image_bytes) => match OcrEngine::extract_text(&image_bytes).await {
                            Ok(extracted_text) => {
                                if !extracted_text.trim().is_empty() {
                                    let hash = BlobStore::compute_hash(extracted_text.as_bytes());
                                    let mut entry = ClipboardEntry::new_text(
                                        extracted_text.clone(),
                                        hash,
                                        vec!["text/plain".to_string()],
                                        Some("OCR".to_string()),
                                    );

                                    if is_encrypted {
                                        if let Ok(wrapped_dek) =
                                            crypto.encrypt_entry_envelope(&mut entry)
                                        {
                                            let _ =
                                                repo.insert_entry_dek(&entry.id, &wrapped_dek, &[]);
                                        } else {
                                            entry.preview = crypto
                                                .encrypt_str(&entry.preview)
                                                .unwrap_or(entry.preview);
                                            entry.text_content = entry
                                                .text_content
                                                .and_then(|t| crypto.encrypt_str(&t).ok());
                                            entry.html_content = entry
                                                .html_content
                                                .and_then(|h| crypto.encrypt_str(&h).ok());
                                        }
                                    }

                                    let _ = repo.insert_or_update(&entry);
                                }
                                IpcResponse::OcrResult {
                                    text: extracted_text,
                                }
                            }
                            Err(e) => IpcResponse::Error(e.to_string()),
                        },
                        Err(e) => IpcResponse::Error(format!("Failed to read image blob: {}", e)),
                    }
                }

                IpcRequest::BatchDelete { ids } => {
                    let repo_c = repo.clone();
                    match tokio::task::spawn_blocking(move || repo_c.batch_delete(&ids)).await {
                        Ok(Ok(count)) => IpcResponse::BatchSuccess { count },
                        Ok(Err(e)) => IpcResponse::Error(e.to_string()),
                        Err(e) => IpcResponse::Error(format!("Task join error: {}", e)),
                    }
                }

                IpcRequest::BatchPin { ids, pinned } => {
                    let mut items = Vec::new();
                    for id in &ids {
                        if let Ok(mut e) = repo.get_by_id(id) {
                            let hash = e.content_hash.clone();
                            e.is_pinned = pinned;
                            crate::sync_service::decrypt_entry_for_transit(&mut e, &repo, &crypto);
                            items.push((hash, Some(e)));
                        } else if let Ok(Some(s)) = repo.get_snippet(id) {
                            let hash = format!("snippet_{}", s.label);
                            let mut clip = ClipboardEntry::new_text(
                                s.content.clone(),
                                hash.clone(),
                                vec!["text/plain".to_string()],
                                Some("Snippet".to_string()),
                            );
                            clip.is_pinned = pinned;
                            items.push((hash, Some(clip)));
                        }
                    }
                    match repo.batch_set_pinned(&ids, pinned) {
                        Ok(count) => {
                            let sync_cfg = config.read().await.sync.clone();
                            if sync_cfg.enabled && !items.is_empty() {
                                let active_peers = peer_tracker.get_all_peers().await;
                                let enc = config.read().await.security.encryption_enabled;
                                for (content_hash, entry_opt) in items {
                                    let (blob_payload, thumbnail_payload) =
                                        if let Some(ref entry) = entry_opt {
                                            if entry.entry_type
                                                == clipboard_history_core::domain::EntryType::Image
                                            {
                                                let b = crate::sync_service::read_image_blob(
                                                    entry,
                                                    &blob_store,
                                                    &crypto,
                                                    enc,
                                                );
                                                let t = crate::sync_service::read_thumbnail_blob(
                                                    entry,
                                                    b.as_deref(),
                                                    &blob_store,
                                                    &crypto,
                                                    enc,
                                                );
                                                (b, t)
                                            } else {
                                                (None, None)
                                            }
                                        } else {
                                            (None, None)
                                        };
                                    let msg = clipboard_history_core::sync::SyncMessage::PinSync {
                                        origin_device: sync_cfg.device_name.clone(),
                                        content_hash,
                                        is_pinned: pinned,
                                        entry: if pinned {
                                            entry_opt.map(Box::new)
                                        } else {
                                            None
                                        },
                                        blob_payload,
                                        thumbnail_payload,
                                    };
                                    crate::sync_service::broadcast_sync_message_tracked(
                                        &sync_cfg,
                                        &active_peers,
                                        msg,
                                        Some((Arc::clone(&config), peer_tracker.clone())),
                                    );
                                }
                            }
                            IpcResponse::BatchSuccess { count }
                        }
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::ComputeDiff { id_a, id_b } => {
                    let text_a = match repo.get_by_id(&id_a) {
                        Ok(mut entry) => {
                            decrypt_entry(&mut entry, &repo, &crypto);
                            entry.text_content.unwrap_or(entry.preview)
                        }
                        Err(_) => String::new(),
                    };
                    let text_b = match repo.get_by_id(&id_b) {
                        Ok(mut entry) => {
                            decrypt_entry(&mut entry, &repo, &crypto);
                            entry.text_content.unwrap_or(entry.preview)
                        }
                        Err(_) => String::new(),
                    };
                    let diff_res = clipboard_history_core::transforms::DiffEngine::compute_diff(
                        &text_a, &text_b,
                    );
                    IpcResponse::DiffResult(Box::new(diff_res))
                }

                IpcRequest::PreparePaste { content_hash } => {
                    echo_tracker.record_echo(content_hash).await;
                    IpcResponse::Success
                }

                IpcRequest::TouchEntry { id } => {
                    let _ = repo.touch_entry(&id);
                    IpcResponse::Success
                }

                IpcRequest::CheckForUpdates => {
                    let current_version = env!("CARGO_PKG_VERSION");
                    match clipboard_history_core::updater::check_for_updates(current_version).await
                    {
                        Ok(Some(release)) => IpcResponse::UpdateCheckResult {
                            update_available: true,
                            current_version: current_version.to_string(),
                            latest_version: release.version,
                            release_notes: release.release_notes,
                        },
                        Ok(None) => IpcResponse::UpdateCheckResult {
                            update_available: false,
                            current_version: current_version.to_string(),
                            latest_version: current_version.to_string(),
                            release_notes: None,
                        },
                        Err(e) => IpcResponse::Error(e.to_string()),
                    }
                }

                IpcRequest::ApplyUpdate => {
                    let current_version = env!("CARGO_PKG_VERSION");
                    match clipboard_history_core::updater::check_for_updates(current_version).await {
                        Ok(Some(release)) => {
                            match clipboard_history_core::updater::download_and_verify(&release).await {
                                Ok(tar_path) => {
                                    match clipboard_history_core::updater::install_update_from_tarball(&tar_path) {
                                        Ok(_) => {
                                            crate::notification::dispatch_update_success_notification(&release.version).await;
                                            tokio::spawn(async {
                                                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                                                let _ = clipboard_history_core::updater::restart_daemon_service().await;
                                            });
                                            IpcResponse::UpdateApplyResult {
                                                success: true,
                                                message: format!("Successfully installed version {}", release.version),
                                            }
                                        }
                                        Err(e) => IpcResponse::UpdateApplyResult {
                                            success: false,
                                            message: format!("Failed to install update: {}", e),
                                        },
                                    }
                                }
                                Err(e) => IpcResponse::UpdateApplyResult {
                                    success: false,
                                    message: format!("Failed to download update: {}", e),
                                },
                            }
                        }
                        Ok(None) => IpcResponse::UpdateApplyResult {
                            success: false,
                            message: "Already running the latest version.".to_string(),
                        },
                        Err(e) => IpcResponse::UpdateApplyResult {
                            success: false,
                            message: format!("Check failed: {}", e),
                        },
                    }
                }

                IpcRequest::ToggleWindow => {
                    static LAST_TOGGLE_MS: std::sync::atomic::AtomicU64 =
                        std::sync::atomic::AtomicU64::new(0);
                    let now_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_millis() as u64;
                    let prev_ms = LAST_TOGGLE_MS.load(Ordering::Relaxed);
                    if now_ms.saturating_sub(prev_ms) < 350 {
                        debug!("IPC ToggleWindow debounced");
                        IpcResponse::Success
                    } else {
                        LAST_TOGGLE_MS.store(now_ms, Ordering::Relaxed);
                        info!("Received ToggleWindow request. Spawning GUI with --toggle...");
                        match spawn_detached_gui(&["--toggle"]) {
                            Ok(()) => IpcResponse::Success,
                            Err(e) => IpcResponse::Error(format!("Failed to spawn GUI: {}", e)),
                        }
                    }
                }

                IpcRequest::ShowWindow => {
                    info!("Received ShowWindow request. Spawning GUI...");
                    match spawn_detached_gui(&[]) {
                        Ok(()) => IpcResponse::Success,
                        Err(e) => IpcResponse::Error(format!("Failed to spawn GUI: {}", e)),
                    }
                }

                IpcRequest::HideWindow | IpcRequest::SelectAndPaste { .. } => IpcResponse::Success,
                IpcRequest::Authenticate { .. } => IpcResponse::Authenticated,
            };

            write_message(&mut writer, &response).await?;
        }

        Ok(())
    }
}

fn spawn_detached_gui(args: &[&str]) -> std::io::Result<()> {
    let bin = crate::tray::get_executable_path("clipboard-history-gui");
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .envs(clipboard_history_core::clipboard::resolved_display_env())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn()?;
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

async fn notify_peer_unpair(
    candidate_addrs: &[String],
    my_dev: &str,
    known_pin: &str,
    timeout: std::time::Duration,
) -> bool {
    use clipboard_history_core::sync::{
        is_public_pairing_pin, read_sync_message, send_sync_message, SyncMessage,
    };
    use tokio::io::AsyncWriteExt;

    let mut pins: Vec<String> = Vec::new();
    if !known_pin.trim().is_empty() && !is_public_pairing_pin(known_pin) {
        pins.push(known_pin.to_string());
    }
    pins.push("CH_PAIRING_V1".to_string());

    for target_addr in candidate_addrs {
        for pin in &pins {
            if let Ok(Ok(mut stream)) =
                tokio::time::timeout(timeout, tokio::net::TcpStream::connect(target_addr)).await
            {
                let (mut reader, mut writer) = stream.split();
                let unpair_req = SyncMessage::UnpairRequest {
                    origin_device: my_dev.to_string(),
                };
                let send_ok =
                    tokio::time::timeout(timeout, send_sync_message(&mut writer, pin, &unpair_req))
                        .await
                        .is_ok_and(|r| r.is_ok());

                if send_ok {
                    let read_ok =
                        tokio::time::timeout(timeout, read_sync_message(&mut reader, pin))
                            .await
                            .is_ok_and(|r| r.is_ok());
                    let _ = writer.shutdown().await;
                    if read_ok {
                        return true;
                    }
                } else {
                    let _ = writer.shutdown().await;
                }
            } else {
                // Connection to target_addr failed/timed out; trying alternate PIN won't connect.
                break;
            }
        }
    }
    false
}

fn decrypt_entry(entry: &mut ClipboardEntry, repo: &SqliteRepository, crypto: &CryptoEngine) {
    if let Ok(Some((wrapped_dek, _))) = repo.get_entry_dek(&entry.id) {
        if crypto.decrypt_entry_envelope(entry, &wrapped_dek).is_ok() {
            return;
        }
    }
    if let Some(ref text) = entry.text_content {
        if let Ok(dec) = crypto.decrypt_str(text) {
            entry.text_content = Some(dec);
        }
    }
    if let Some(ref html) = entry.html_content {
        if let Ok(dec) = crypto.decrypt_str(html) {
            entry.html_content = Some(dec);
        }
    }
    if let Ok(dec_preview) = crypto.decrypt_str(&entry.preview) {
        entry.preview = dec_preview;
    }
}
