use clipboard_history_core::blob::BlobStore;
use clipboard_history_core::config::AppConfig;
use clipboard_history_core::storage::SqliteRepository;
use clipboard_history_core::sync::{
    build_candidate_sync_addrs, clean_ip_address, format_peer_socket_addr, is_public_pairing_pin,
    is_virtual_interface, normalize_ip, read_sync_message_with_pins, send_sync_message,
    split_host_and_port, SyncMessage,
};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::net::UdpSocket;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub device_name: String,
    pub address: String,
    pub last_seen: Instant,
}

#[derive(Clone, Default)]
pub struct PeerTracker {
    peers: Arc<RwLock<HashMap<String, DiscoveredPeer>>>,
    scan_notify: Arc<tokio::sync::Notify>,
}

impl PeerTracker {
    pub fn new() -> Self {
        Self {
            peers: Arc::new(RwLock::new(HashMap::new())),
            scan_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub async fn trigger_scan(&self) {
        self.scan_notify.notify_one();
    }

    pub async fn add_or_update(&self, address: String, device_name: String) -> bool {
        let mut map = self.peers.write().await;
        let is_new = !map.contains_key(&address);
        map.insert(
            address.clone(),
            DiscoveredPeer {
                device_name,
                address,
                last_seen: Instant::now(),
            },
        );
        is_new
    }

    pub async fn cleanup_stale(&self, timeout: Duration) {
        let mut map = self.peers.write().await;
        map.retain(|_, peer| peer.last_seen.elapsed() < timeout);
    }

    #[allow(dead_code)]
    pub async fn get_peer_addresses(&self) -> Vec<String> {
        let map = self.peers.read().await;
        map.keys().cloned().collect()
    }

    pub async fn get_peer_descriptions(&self) -> Vec<String> {
        let map = self.peers.read().await;
        map.values()
            .map(|p| format!("{} ({})", p.device_name, p.address))
            .collect()
    }

    pub async fn get_all_peers(&self) -> Vec<(String, String)> {
        let map = self.peers.read().await;
        map.values()
            .map(|p| (p.address.clone(), p.device_name.clone()))
            .collect()
    }

    /// Returns `(device_name, address, last_seen_secs)` deduplicated by normalized IP
    /// (preferring non-ephemeral listening ports and most recently seen entry).
    pub async fn get_detailed_entries(&self) -> Vec<(String, String, u64)> {
        let map = self.peers.read().await;
        let mut by_ip: HashMap<String, (String, String, Instant, bool)> = HashMap::new();
        for peer in map.values() {
            let clean = clean_ip_address(&peer.address);
            if clean.is_empty() {
                continue;
            }
            let (_, port_opt) = split_host_and_port(&peer.address);
            let is_listening =
                port_opt.is_some_and(|p| p == 54123 || p == 54124 || (p > 0 && p < 32768));
            let replace = match by_ip.get(&clean) {
                None => true,
                Some((_, _, prev_seen, prev_listening)) => {
                    (is_listening && !*prev_listening)
                        || (is_listening == *prev_listening && peer.last_seen > *prev_seen)
                }
            };
            if replace {
                by_ip.insert(
                    clean,
                    (
                        peer.device_name.clone(),
                        peer.address.clone(),
                        peer.last_seen,
                        is_listening,
                    ),
                );
            }
        }
        by_ip
            .into_values()
            .map(|(name, addr, seen, _)| (name, addr, seen.elapsed().as_secs()))
            .collect()
    }

    pub async fn remove_by_clean_ip(&self, clean_ip: &str) {
        let target = clean_ip_address(clean_ip);
        if target.is_empty() {
            return;
        }
        let mut map = self.peers.write().await;
        map.retain(|addr, _| clean_ip_address(addr) != target);
    }

    pub async fn clear_all(&self) {
        self.peers.write().await.clear();
    }

    pub async fn get_port_for_ip(&self, clean_ip: &str) -> Option<u16> {
        let target_ip = clean_ip_address(clean_ip);
        if target_ip.is_empty() {
            return None;
        }
        let map = self.peers.read().await;
        let mut best: Option<(u16, Instant)> = None;
        for peer in map.values() {
            let (host, port_opt) = split_host_and_port(&peer.address);
            if clean_ip_address(&host) == target_ip {
                if let Some(port) = port_opt {
                    let is_listening = port == 54123 || port == 54124 || (port > 0 && port < 32768);
                    if is_listening {
                        match best {
                            Some((_, best_seen)) if best_seen >= peer.last_seen => {}
                            _ => best = Some((port, peer.last_seen)),
                        }
                    }
                }
            }
        }
        best.map(|(p, _)| p)
    }

    pub async fn is_recently_seen(&self, clean_ip: &str, within: Duration) -> bool {
        let target_ip = clean_ip_address(clean_ip);
        if target_ip.is_empty() {
            return false;
        }
        let map = self.peers.read().await;
        map.values().any(|peer| {
            clean_ip_address(&peer.address) == target_ip && peer.last_seen.elapsed() < within
        })
    }

    pub async fn remove_peer(&self, identifier: &str) {
        let clean_id = clean_ip_address(identifier);
        let mut map = self.peers.write().await;
        map.retain(|addr, peer| {
            let clean_addr = clean_ip_address(addr);
            addr != identifier
                && (clean_id.is_empty() || clean_addr != clean_id)
                && peer.device_name != identifier
                && (clean_id.is_empty() || peer.device_name != clean_id)
        });
    }

    pub async fn find_aliases(&self, identifier: &str) -> (Vec<String>, Vec<String>) {
        let clean_id = clean_ip_address(identifier);
        let map = self.peers.read().await;
        let mut addrs = Vec::new();
        let mut names = Vec::new();
        for (addr, peer) in map.iter() {
            let clean_addr = clean_ip_address(addr);
            if (!identifier.is_empty() && (addr == identifier || peer.device_name == identifier))
                || (!clean_id.is_empty()
                    && (clean_addr == clean_id || peer.device_name == clean_id))
            {
                addrs.push(addr.clone());
                addrs.push(clean_addr);
                names.push(peer.device_name.clone());
            }
        }
        (addrs, names)
    }
}

/// Discovers active broadcast targets including universal 255.255.255.255, interface subnet broadcasts, and ARP neighbors
pub fn get_broadcast_addresses(port: u16) -> Vec<SocketAddr> {
    let mut targets = vec![SocketAddr::from(([255, 255, 255, 255], port))];

    // Read interface broadcast addresses via libc::getifaddrs
    unsafe {
        let mut ifaddrs: *mut libc::ifaddrs = std::ptr::null_mut();
        if libc::getifaddrs(&mut ifaddrs) == 0 && !ifaddrs.is_null() {
            let mut curr = ifaddrs;
            while !curr.is_null() {
                let ifa = *curr;
                if !ifa.ifa_addr.is_null() && !ifa.ifa_ifu.is_null() {
                    let family = (*ifa.ifa_addr).sa_family as i32;
                    let flags = ifa.ifa_flags as i32;
                    let if_name = if !ifa.ifa_name.is_null() {
                        std::ffi::CStr::from_ptr(ifa.ifa_name).to_string_lossy()
                    } else {
                        std::borrow::Cow::Borrowed("")
                    };
                    // IPv4, UP, BROADCAST, not LOOPBACK, not virtual bridge/VPN
                    if family == libc::AF_INET
                        && (flags & libc::IFF_UP != 0)
                        && (flags & libc::IFF_BROADCAST != 0)
                        && (flags & libc::IFF_LOOPBACK == 0)
                        && !is_virtual_interface(&if_name)
                    {
                        let sock_in = ifa.ifa_ifu as *const libc::sockaddr_in;
                        let ip_bytes = (*sock_in).sin_addr.s_addr.to_ne_bytes();
                        let ip = std::net::Ipv4Addr::from(ip_bytes);
                        let sa = SocketAddr::from((ip, port));
                        if !targets.contains(&sa) {
                            targets.push(sa);
                        }
                    }
                }
                curr = ifa.ifa_next;
            }
            libc::freeifaddrs(ifaddrs);
        }
    }

    // Also include active ARP neighbors from /proc/net/arp on non-virtual interfaces
    if let Ok(content) = std::fs::read_to_string("/proc/net/arp") {
        for line in content.lines().skip(1) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 6 {
                let arp_flags = parts[2];
                let dev = parts[5];
                if arp_flags != "0x0" && !is_virtual_interface(dev) {
                    if let Ok(ip) = parts[0].parse::<std::net::Ipv4Addr>() {
                        let sa = SocketAddr::from((ip, port));
                        if !targets.contains(&sa) {
                            targets.push(sa);
                        }
                    }
                }
            }
        }
    }

    targets
}

#[derive(Debug, PartialEq, Eq)]
enum DiscoveryKind {
    Beacon,
    Ack,
    Offline,
}

fn parse_discovery_packet(
    raw: &str,
) -> Option<(DiscoveryKind, String, Option<u16>, Option<String>)> {
    let trimmed = raw.trim();
    let (kind, is_v2, rest) = if let Some(r) = trimmed.strip_prefix("CH_BEACON:v2:") {
        (DiscoveryKind::Beacon, true, r)
    } else if let Some(r) = trimmed.strip_prefix("CH_ACK:v2:") {
        (DiscoveryKind::Ack, true, r)
    } else if let Some(r) = trimmed.strip_prefix("CH_OFFLINE:v2:") {
        (DiscoveryKind::Offline, true, r)
    } else if let Some(r) = trimmed.strip_prefix("CH_BEACON:v1:") {
        (DiscoveryKind::Beacon, false, r)
    } else {
        let r = trimmed.strip_prefix("CH_ACK:v1:")?;
        (DiscoveryKind::Ack, false, r)
    };

    if is_v2 {
        // Tail is `:<port>:<instance_id>` so colons inside device_name are preserved safely
        let mut iter = rest.rsplitn(3, ':');
        let instance_id = iter.next()?.trim().to_string();
        let port = iter.next()?.trim().parse::<u16>().ok();
        let name = iter.next()?.trim().to_string();
        if name.is_empty() {
            return None;
        }
        Some((kind, name, port, Some(instance_id)))
    } else {
        let mut iter = rest.rsplitn(2, ':');
        let port = iter.next()?.trim().parse::<u16>().ok();
        let name = iter.next()?.trim().to_string();
        if name.is_empty() {
            return None;
        }
        Some((kind, name, port, None))
    }
}

/// Sends a best-effort one-shot `CH_OFFLINE:v2` UDP notice before daemon shutdown
/// so paired LAN devices immediately flip this host to Offline (without removing the pairing).
pub async fn send_offline_beacon(device_name: &str, listen_port: u16, peer_addresses: &[String]) {
    let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await else {
        return;
    };
    let _ = sock.set_broadcast(true);
    let instance_id: u64 = rand::random();
    let payload = format!(
        "CH_OFFLINE:v2:{}:{}:{}",
        device_name, listen_port, instance_id
    );
    let mut targets = get_broadcast_addresses(listen_port);
    for peer in peer_addresses {
        let (host, port_opt) = split_host_and_port(peer);
        let clean_host = clean_ip_address(&host);
        if clean_host.is_empty() {
            continue;
        }
        let target_port = port_opt.unwrap_or(listen_port);
        let addr_str = format_peer_socket_addr(&clean_host, target_port);
        if let Ok(sa) = addr_str.parse::<SocketAddr>() {
            if !targets.contains(&sa) {
                targets.push(sa);
            }
        }
    }
    for target in targets {
        let _ = sock.send_to(payload.as_bytes(), target).await;
    }
}

pub fn get_local_ips() -> Vec<std::net::Ipv4Addr> {
    clipboard_history_core::sync::get_local_ips()
}

#[allow(clippy::too_many_arguments)]
pub async fn start_udp_discovery(
    listen_port: u16,
    peer_tracker: PeerTracker,
    sync_cfg_arc: Arc<RwLock<AppConfig>>,
    sync_repo: SqliteRepository,
    sync_blob_store: BlobStore,
    crypto: Arc<clipboard_history_core::security::CryptoEngine>,
    echo_tracker: crate::sync_service::SyncedEchoTracker,
) {
    let mut bound_addr = format!("0.0.0.0:{}", listen_port);
    let socket = match UdpSocket::bind(&bound_addr).await {
        Ok(s) => {
            let _ = s.set_broadcast(true);
            Arc::new(s)
        }
        Err(e) => {
            warn!(
                "Could not bind UDP discovery socket on {} ({}); trying fallback port",
                bound_addr, e
            );
            let fallback_port = if listen_port == 54123 { 54124 } else { 0 };
            let fallback_addr = format!("0.0.0.0:{}", fallback_port);
            match UdpSocket::bind(&fallback_addr).await {
                Ok(s) => {
                    let _ = s.set_broadcast(true);
                    bound_addr = fallback_addr;
                    Arc::new(s)
                }
                Err(_) => match UdpSocket::bind("0.0.0.0:0").await {
                    Ok(s) => {
                        let _ = s.set_broadcast(true);
                        bound_addr = "0.0.0.0:0".to_string();
                        Arc::new(s)
                    }
                    Err(e2) => {
                        warn!("Could not bind any UDP discovery socket: {}", e2);
                        return;
                    }
                },
            }
        }
    };

    info!("P2P UDP Peer Discovery listening on {}", bound_addr);

    let my_instance_id: u64 = rand::random();
    let my_instance_str = my_instance_id.to_string();

    // 1. Inbound Discovery Receiver Task
    let recv_socket = socket.clone();
    let recv_tracker = peer_tracker.clone();
    let recv_cfg_arc = sync_cfg_arc.clone();
    let recv_repo = sync_repo.clone();
    let recv_blob = sync_blob_store.clone();
    let recv_crypto = crypto.clone();
    let recv_echo_tracker = echo_tracker.clone();
    let my_instance_filter = my_instance_str.clone();

    tokio::spawn(async move {
        let mut buf = [0u8; 1024];
        let mut local_ips = get_local_ips();
        let mut last_ip_refresh = Instant::now();

        while let Ok((len, src_addr)) = recv_socket.recv_from(&mut buf).await {
            if last_ip_refresh.elapsed() >= Duration::from_secs(30) {
                local_ips = get_local_ips();
                last_ip_refresh = Instant::now();
            }

            let text = String::from_utf8_lossy(&buf[..len]);
            if let Some((kind, peer_dev_name, port_opt, instance_opt)) =
                parse_discovery_packet(&text)
            {
                // Drop broadcast loopbacks from our own daemon instance (while allowing distinct
                // local instances on different ports, such as isolated localhost E2E peers).
                let normalized_src_ip = normalize_ip(src_addr.ip());
                let is_from_own_ip = normalized_src_ip == "::1"
                    || local_ips
                        .iter()
                        .any(|ipv4| ipv4.to_string() == normalized_src_ip);

                let same_instance = match instance_opt.as_deref() {
                    Some(id) => id == my_instance_filter.as_str(),
                    None => is_from_own_ip,
                };
                let same_own_listener = is_from_own_ip && port_opt == Some(listen_port);

                if same_instance || same_own_listener {
                    continue;
                }

                if kind == DiscoveryKind::Offline {
                    info!(
                        "Received CH_OFFLINE notice from '{}' ({}); marking peer offline immediately",
                        peer_dev_name, normalized_src_ip
                    );
                    recv_tracker.remove_by_clean_ip(&normalized_src_ip).await;
                    continue;
                }

                let peer_port: u16 = port_opt.unwrap_or(listen_port);
                let peer_tcp_addr = format_peer_socket_addr(&normalized_src_ip, peer_port);

                let my_cfg = recv_cfg_arc.read().await.sync.clone();
                if !my_cfg.enabled {
                    continue;
                }

                // If peer has identical configured name as ours, disambiguate with its IP
                let display_name = if peer_dev_name == my_cfg.device_name {
                    format!("{} ({})", peer_dev_name, normalized_src_ip)
                } else {
                    peer_dev_name.clone()
                };

                let is_new = recv_tracker
                    .add_or_update(peer_tcp_addr.clone(), display_name.clone())
                    .await;

                // Reply to BEACON with ACK so the other peer registers us immediately
                if kind == DiscoveryKind::Beacon {
                    let ack = format!(
                        "CH_ACK:v2:{}:{}:{}",
                        my_cfg.device_name, my_cfg.listen_port, my_instance_filter
                    );
                    let _ = recv_socket.send_to(ack.as_bytes(), src_addr).await;
                }

                if is_new {
                    info!(
                        "Discovered new peer '{}' at {}",
                        display_name, peer_tcp_addr
                    );
                }

                if is_new && my_cfg.is_peer_trusted(&peer_tcp_addr, &peer_dev_name) {
                    let pin = my_cfg.pin_for_peer(&peer_tcp_addr, &peer_dev_name);
                    let dev_name = my_cfg.device_name.clone();
                    let repo_clone = recv_repo.clone();
                    let blob_clone = recv_blob.clone();
                    let crypto_clone = recv_crypto.clone();
                    let echo_tracker_clone = recv_echo_tracker.clone();
                    let target_addr = peer_tcp_addr.clone();
                    let cfg_arc_clone = recv_cfg_arc.clone();
                    let tracker_sync = recv_tracker.clone();

                    tokio::spawn(async move {
                        let (enc_enabled, max_entries) = {
                            let cfg = cfg_arc_clone.read().await;
                            (cfg.security.encryption_enabled, cfg.general.max_entries)
                        };
                        crate::sync_service::perform_mutual_history_sync_tracked(
                            &target_addr,
                            &pin,
                            &dev_name,
                            crate::sync_service::MutualSyncContext {
                                repo: repo_clone,
                                blob_store: blob_clone,
                                crypto: crypto_clone,
                                encryption_enabled: enc_enabled,
                                max_entries,
                                echo_tracker: echo_tracker_clone,
                                cleanup: Some((cfg_arc_clone, tracker_sync)),
                            },
                        )
                        .await;
                    });
                }
            }
        }
    });

    // 2. Outbound Beacon Broadcaster Task (every 5 seconds or upon manual scan trigger)
    let send_socket = socket.clone();
    let send_tracker = peer_tracker.clone();
    let send_cfg_arc = sync_cfg_arc.clone();
    let scan_notify = peer_tracker.scan_notify.clone();
    let broadcast_repo = sync_repo.clone();
    let broadcast_blob = sync_blob_store.clone();
    let broadcast_crypto = crypto.clone();
    let broadcast_echo_tracker = echo_tracker.clone();

    let in_flight_probes: Arc<tokio::sync::Mutex<HashSet<String>>> =
        Arc::new(tokio::sync::Mutex::new(HashSet::new()));

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(5)) => {},
                _ = scan_notify.notified() => {
                    info!("Manual LAN peer discovery scan requested via IPC");
                }
            }

            let current = send_cfg_arc.read().await.sync.clone();
            if current.enabled {
                let beacon = format!(
                    "CH_BEACON:v2:{}:{}:{}",
                    current.device_name, current.listen_port, my_instance_str
                );
                let mut targets = get_broadcast_addresses(listen_port);

                // Add configured manual peer addresses as direct unicast UDP targets (preserving port)
                for peer in &current.peer_addresses {
                    let (host, port_opt) = split_host_and_port(peer);
                    let clean_host = clean_ip_address(&host);
                    if clean_host.is_empty() {
                        continue;
                    }
                    let target_port = port_opt.unwrap_or(current.listen_port);
                    let addr_str = format_peer_socket_addr(&clean_host, target_port);
                    if let Ok(sa) = addr_str.parse::<SocketAddr>() {
                        if !targets.contains(&sa) {
                            targets.push(sa);
                        }
                    }
                }

                for target in targets {
                    let _ = send_socket.send_to(beacon.as_bytes(), target).await;
                }

                // If manual peers are configured, probe them directly via TCP if not recently seen
                let mut probed_hosts: Vec<String> = Vec::new();
                for peer in &current.peer_addresses {
                    let clean_host = clean_ip_address(peer);
                    if clean_host.is_empty() || probed_hosts.contains(&clean_host) {
                        continue;
                    }
                    probed_hosts.push(clean_host.clone());

                    if send_tracker
                        .is_recently_seen(&clean_host, Duration::from_secs(10))
                        .await
                    {
                        continue;
                    }

                    {
                        let mut guard = in_flight_probes.lock().await;
                        if !guard.insert(clean_host.clone()) {
                            continue;
                        }
                    }

                    let candidate_addrs = build_candidate_sync_addrs(peer, current.listen_port);
                    let known_name = current.name_for_peer(peer).unwrap_or_default();
                    let pin = current.pin_for_peer(peer, &known_name);
                    let default_pin = current.pairing_pin.clone();
                    let dev = current.device_name.clone();
                    let trk = send_tracker.clone();
                    let repo_clone = broadcast_repo.clone();
                    let blob_clone = broadcast_blob.clone();
                    let crypto_clone = broadcast_crypto.clone();
                    let echo_tracker_clone = broadcast_echo_tracker.clone();
                    let current_sync = current.clone();
                    let cfg_arc_clone = send_cfg_arc.clone();
                    let in_flight_ref = Arc::clone(&in_flight_probes);
                    let probe_key = clean_host.clone();

                    tokio::spawn(async move {
                        struct ProbeGuard {
                            set: Arc<tokio::sync::Mutex<HashSet<String>>>,
                            key: String,
                        }
                        impl Drop for ProbeGuard {
                            fn drop(&mut self) {
                                let set = Arc::clone(&self.set);
                                let key = std::mem::take(&mut self.key);
                                let removed = if let Ok(mut guard) = set.try_lock() {
                                    guard.remove(&key);
                                    true
                                } else {
                                    false
                                };
                                if !removed {
                                    tokio::spawn(async move {
                                        set.lock().await.remove(&key);
                                    });
                                }
                            }
                        }
                        let _probe_guard = ProbeGuard {
                            set: in_flight_ref,
                            key: probe_key,
                        };

                        for peer_addr in candidate_addrs {
                            let connect_fut = tokio::net::TcpStream::connect(&peer_addr);
                            if let Ok(Ok(mut stream)) =
                                tokio::time::timeout(Duration::from_secs(3), connect_fut).await
                            {
                                let (mut reader, mut writer) = stream.split();
                                let auth_req = SyncMessage::AuthRequest {
                                    device_name: dev.clone(),
                                    pairing_pin: pin.clone(),
                                    nonce: rand::random(),
                                };
                                let send_ok = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    send_sync_message(&mut writer, &pin, &auth_req),
                                )
                                .await
                                .is_ok_and(|r| r.is_ok());

                                if !send_ok {
                                    let _ = writer.shutdown().await;
                                    continue;
                                }

                                let read_res = tokio::time::timeout(
                                    Duration::from_secs(5),
                                    read_sync_message_with_pins(
                                        &mut reader,
                                        &[pin.as_str()],
                                        &default_pin,
                                    ),
                                )
                                .await;
                                let _ = writer.shutdown().await;

                                match read_res {
                                    Ok(Ok((
                                        SyncMessage::AuthResponse {
                                            success: true,
                                            device_name: peer_dev,
                                            ..
                                        },
                                        matched_pin,
                                    ))) => {
                                        let is_new = trk
                                            .add_or_update(peer_addr.clone(), peer_dev.clone())
                                            .await;
                                        if is_new
                                            && current_sync.is_peer_trusted(&peer_addr, &peer_dev)
                                        {
                                            let trk_sync = trk.clone();
                                            tokio::spawn(async move {
                                                let (enc_enabled, max_entries) = {
                                                    let cfg = cfg_arc_clone.read().await;
                                                    (
                                                        cfg.security.encryption_enabled,
                                                        cfg.general.max_entries,
                                                    )
                                                };
                                                crate::sync_service::perform_mutual_history_sync_tracked(
                                                    &peer_addr,
                                                    &matched_pin,
                                                    &dev,
                                                    crate::sync_service::MutualSyncContext {
                                                        repo: repo_clone,
                                                        blob_store: blob_clone,
                                                        crypto: crypto_clone,
                                                        encryption_enabled: enc_enabled,
                                                        max_entries,
                                                        echo_tracker: echo_tracker_clone,
                                                        cleanup: Some((cfg_arc_clone, trk_sync)),
                                                    },
                                                )
                                                .await;
                                            });
                                        }
                                        break;
                                    }
                                    Ok(Ok((
                                        SyncMessage::AuthResponse {
                                            success: false,
                                            device_name: peer_dev,
                                            message,
                                        },
                                        matched_pin,
                                    ))) if message.contains("not paired")
                                        && !is_public_pairing_pin(&matched_pin) =>
                                    {
                                        info!(
                                            "Peer at {} reported this device is not paired. Purging local pairing state.",
                                            peer_addr
                                        );
                                        crate::sync_service::purge_local_peer(
                                            &cfg_arc_clone,
                                            &trk,
                                            &[peer_addr.clone(), peer_dev],
                                        )
                                        .await;
                                        break;
                                    }
                                    Ok(Err(e)) => {
                                        debug!(
                                            "TCP probe AuthResponse decode error from {}: {}",
                                            peer_addr, e
                                        );
                                    }
                                    Err(_) => {
                                        debug!(
                                            "TCP probe timed out waiting for AuthResponse from {}",
                                            peer_addr
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                    });
                }
            }

            // Always evict stale peers even if sync was just disabled
            send_tracker.cleanup_stale(Duration::from_secs(30)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_peer_tracker_port_lookup_and_exact_remove() {
        let tracker = PeerTracker::new();
        tracker
            .add_or_update("192.168.1.1:54123".to_string(), "router-pc".to_string())
            .await;
        tracker
            .add_or_update("192.168.1.10:54124".to_string(), "cachyos".to_string())
            .await;
        tracker
            .add_or_update(
                "192.168.1.10:49382".to_string(),
                "cachyos-ephemeral".to_string(),
            )
            .await;

        assert_eq!(tracker.get_port_for_ip("192.168.1.10").await, Some(54124));
        assert!(
            tracker
                .is_recently_seen("192.168.1.10", Duration::from_secs(10))
                .await
        );

        tracker.remove_peer("192.168.1.1").await;
        let remaining = tracker.get_all_peers().await;
        assert!(remaining.iter().any(|(a, _)| a == "192.168.1.10:54124"));
        assert!(!remaining.iter().any(|(a, _)| a == "192.168.1.1:54123"));
    }
}
