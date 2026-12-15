use clap::Subcommand;
use clipboard_history_core::config::AppConfig;
use clipboard_history_core::ipc::{IpcClient, IpcRequest, IpcResponse};
use clipboard_history_core::sync::{
    build_candidate_sync_addrs, clean_ip_address, is_public_pairing_pin, read_sync_message,
    send_sync_message, SyncMessage,
};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

#[derive(Subcommand, Debug)]
pub enum SyncAction {
    #[command(about = "List discovered and paired LAN sync peers")]
    Peers,
    #[command(about = "Send a pairing request to a peer IP[:port]")]
    Pair {
        #[arg(help = "Peer address (e.g. 192.168.1.50 or 192.168.1.50:54123)")]
        address: String,
    },
    #[command(about = "List pending incoming pairing requests")]
    Pending,
    #[command(about = "Accept a pending incoming pairing request")]
    Accept {
        #[arg(help = "Pending request ID")]
        request_id: String,
    },
    #[command(about = "Reject a pending incoming pairing request")]
    Reject {
        #[arg(help = "Pending request ID")]
        request_id: String,
    },
    #[command(about = "Unpair a paired peer by IP address or device name")]
    Unpair {
        #[arg(help = "Peer IP address or device name")]
        peer: String,
    },
    #[command(
        name = "unpair-all",
        about = "Notify all paired peers and remove every pairing locally"
    )]
    UnpairAll,
}

pub async fn handle_sync(socket_path: &Path, action: Option<SyncAction>) -> bool {
    match action.unwrap_or(SyncAction::Peers) {
        SyncAction::Peers => handle_peers(socket_path).await,
        SyncAction::Pair { address } => handle_pair(socket_path, &address).await,
        SyncAction::Pending => handle_pending(socket_path).await,
        SyncAction::Accept { request_id } => handle_respond(socket_path, &request_id, true).await,
        SyncAction::Reject { request_id } => handle_respond(socket_path, &request_id, false).await,
        SyncAction::Unpair { peer } => handle_unpair(socket_path, &peer).await,
        SyncAction::UnpairAll => handle_unpair_all(socket_path).await,
    }
}

async fn handle_pair(socket_path: &Path, address: &str) -> bool {
    match IpcClient::send_request(
        socket_path,
        &IpcRequest::SendPairingRequest {
            peer_address: address.to_string(),
        },
    )
    .await
    {
        Ok(IpcResponse::PairingResult {
            success,
            message,
            device_name,
            peer_address,
        }) => {
            if success {
                println!(
                    "Paired with '{}' ({}): {}",
                    device_name, peer_address, message
                );
            } else {
                eprintln!("Pairing failed ({}): {}", peer_address, message);
            }
            success
        }
        Ok(IpcResponse::Error(e)) => {
            eprintln!("Error: {}", e);
            false
        }
        Ok(_) => {
            eprintln!("Unexpected response from daemon.");
            false
        }
        Err(_) => {
            super::print_daemon_offline_error();
            false
        }
    }
}

async fn handle_pending(socket_path: &Path) -> bool {
    match IpcClient::send_request(socket_path, &IpcRequest::GetPendingPairingRequests).await {
        Ok(IpcResponse::PendingPairings(list)) => {
            if list.is_empty() {
                println!("No pending pairing requests.");
                return true;
            }
            for req in list {
                println!(
                    "{} | {} ({})",
                    req.request_id, req.device_name, req.peer_address
                );
            }
            true
        }
        Ok(IpcResponse::Error(e)) => {
            eprintln!("Error: {}", e);
            false
        }
        Ok(_) => {
            eprintln!("Unexpected response from daemon.");
            false
        }
        Err(_) => {
            super::print_daemon_offline_error();
            false
        }
    }
}

async fn handle_respond(socket_path: &Path, request_id: &str, accept: bool) -> bool {
    match IpcClient::send_request(
        socket_path,
        &IpcRequest::RespondPairingRequest {
            request_id: request_id.to_string(),
            accept,
        },
    )
    .await
    {
        Ok(IpcResponse::Success) => {
            println!(
                "{} pairing request '{}'.",
                if accept { "Accepted" } else { "Rejected" },
                request_id
            );
            true
        }
        Ok(IpcResponse::Error(e)) => {
            eprintln!("Error: {}", e);
            false
        }
        Ok(_) => {
            eprintln!("Unexpected response from daemon.");
            false
        }
        Err(_) => {
            super::print_daemon_offline_error();
            false
        }
    }
}

async fn handle_peers(socket_path: &Path) -> bool {
    match IpcClient::send_request(socket_path, &IpcRequest::GetDetailedPeers).await {
        Ok(IpcResponse::DetailedPeers(peers)) => {
            if peers.is_empty() {
                println!("No sync peers found.");
                return true;
            }
            for peer in peers {
                let status = match (peer.is_trusted, peer.is_online, peer.sync_enabled) {
                    (true, true, true) => "Paired | Online (Active Sync)",
                    (true, true, false) => "Paired | Online (Sync Disabled)",
                    (true, false, _) => "Paired | Offline",
                    (false, true, _) => "Discovered | Online",
                    (false, false, _) => "Unpaired | Offline",
                };
                let seen_info = peer
                    .last_seen_secs
                    .map(|s| format!(", last seen {}s ago", s))
                    .unwrap_or_default();
                println!(
                    "{} ({}) [{}]{}",
                    peer.device_name, peer.address, status, seen_info
                );
            }
            true
        }
        Ok(IpcResponse::Error(e)) => {
            eprintln!("Error: {}", e);
            false
        }
        Ok(_) => {
            eprintln!("Unexpected response from daemon.");
            false
        }
        Err(_) => {
            super::print_daemon_offline_error();
            false
        }
    }
}

async fn handle_unpair(socket_path: &Path, peer: &str) -> bool {
    match IpcClient::send_request(
        socket_path,
        &IpcRequest::UnpairPeer {
            peer_identifier: peer.to_string(),
        },
    )
    .await
    {
        Ok(IpcResponse::Success) => {
            println!("Unpaired '{}'.", peer);
            true
        }
        Ok(IpcResponse::Error(e)) => {
            eprintln!("Error: {}", e);
            false
        }
        Ok(_) => {
            eprintln!("Unexpected response from daemon.");
            false
        }
        Err(_) => {
            super::print_daemon_offline_error();
            false
        }
    }
}

async fn handle_unpair_all(socket_path: &Path) -> bool {
    match IpcClient::send_request(socket_path, &IpcRequest::UnpairAllPeers).await {
        Ok(IpcResponse::UnpairAllResult { total, notified }) => {
            println!("Unpaired {} peer(s) ({} notified).", total, notified);
            true
        }
        Ok(IpcResponse::Error(e)) => {
            eprintln!("Error: {}", e);
            false
        }
        Ok(_) => {
            eprintln!("Unexpected response from daemon.");
            false
        }
        Err(_) => unpair_all_offline().await,
    }
}

async fn unpair_all_offline() -> bool {
    let config_path = AppConfig::config_path();
    if !config_path.exists() {
        println!("Unpaired 0 peer(s) (0 notified).");
        return true;
    }

    let mut cfg = AppConfig::load_or_default();
    let my_dev = cfg.sync.device_name.clone();
    let listen_port = cfg.sync.listen_port;
    let mut by_ip: HashMap<String, (Vec<String>, String)> = HashMap::new();

    let mut push_target = |raw_addr: &str| {
        let clean = clean_ip_address(raw_addr);
        if clean.is_empty() {
            return;
        }
        if clean.parse::<std::net::IpAddr>().is_err()
            && !raw_addr.contains('.')
            && !raw_addr.contains(':')
        {
            return;
        }
        let name_hint = cfg.sync.name_for_peer(raw_addr).unwrap_or_default();
        let pin = cfg.sync.pin_for_peer(raw_addr, &name_hint);
        let entry = by_ip
            .entry(clean)
            .or_insert_with(|| (Vec::new(), pin.clone()));
        if is_public_pairing_pin(&entry.1) && !is_public_pairing_pin(&pin) {
            entry.1 = pin;
        }
        for candidate in build_candidate_sync_addrs(raw_addr, listen_port) {
            if entry.0.len() < 2 && !entry.0.contains(&candidate) {
                entry.0.push(candidate);
            }
        }
    };

    let addrs = cfg.sync.peer_addresses.clone();
    for addr in &addrs {
        let name_hint = cfg.sync.name_for_peer(addr).unwrap_or_default();
        if cfg.sync.is_peer_trusted(addr, &name_hint) {
            push_target(addr);
        }
    }
    let trusted = cfg.sync.trusted_peers.clone();
    for t in &trusted {
        if t.contains('.') || t.contains(':') {
            push_target(t);
        }
    }

    let had_state = !cfg.sync.trusted_peers.is_empty()
        || !cfg.sync.peer_pins.is_empty()
        || !cfg.sync.peer_names.is_empty()
        || !cfg.sync.peer_addresses.is_empty()
        || cfg.sync.enabled;

    cfg.sync.trusted_peers.clear();
    cfg.sync.peer_pins.clear();
    cfg.sync.peer_names.clear();
    cfg.sync.peer_addresses.clear();
    cfg.sync.enabled = false;
    if had_state {
        let _ = cfg.save(&config_path);
    }

    let targets: Vec<(Vec<String>, String)> = by_ip.into_values().collect();
    let total = targets.len();
    let mut join_set = tokio::task::JoinSet::new();
    for (candidates, pin) in targets {
        let dev = my_dev.clone();
        join_set.spawn(async move { notify_peer_unpair_offline(&candidates, &dev, &pin).await });
    }

    let mut notified = 0usize;
    while let Some(res) = join_set.join_next().await {
        if matches!(res, Ok(true)) {
            notified += 1;
        }
    }

    println!(
        "Unpaired {} peer(s) ({} notified, offline fallback).",
        total, notified
    );
    true
}

async fn notify_peer_unpair_offline(candidates: &[String], my_dev: &str, known_pin: &str) -> bool {
    let timeout = Duration::from_millis(1500);
    let mut pins: Vec<String> = Vec::new();
    if !known_pin.trim().is_empty() && !is_public_pairing_pin(known_pin) {
        pins.push(known_pin.to_string());
    }
    pins.push("CH_PAIRING_V1".to_string());

    for target_addr in candidates {
        for pin in &pins {
            if let Ok(Ok(mut stream)) =
                tokio::time::timeout(timeout, tokio::net::TcpStream::connect(target_addr)).await
            {
                let (mut reader, mut writer) = stream.split();
                let req = SyncMessage::UnpairRequest {
                    origin_device: my_dev.to_string(),
                };
                let send_ok =
                    tokio::time::timeout(timeout, send_sync_message(&mut writer, pin, &req))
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
                break;
            }
        }
    }
    false
}
