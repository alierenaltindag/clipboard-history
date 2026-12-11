use crate::ipc::protocol::FirewallCheckResult;
use std::process::Command;

fn is_private_rfc1918_cidr(cidr: &str) -> bool {
    let Some((ip_part, prefix_part)) = cidr.split_once('/') else {
        return false;
    };
    if prefix_part.parse::<u8>().is_err() {
        return false;
    }
    let Ok(ip) = ip_part.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    let octets = ip.octets();
    octets[0] == 10
        || (octets[0] == 172 && (16..=31).contains(&octets[1]))
        || (octets[0] == 192 && octets[1] == 168)
}

/// Detects the host's active local network subnet (e.g., 192.168.1.0/24).
/// Filters out virtual interfaces (docker, br-, veth, tun, wg, tailscale, podman) to find the physical LAN.
pub fn detect_local_subnet() -> String {
    let default_dev = Command::new("ip")
        .args(["-4", "route", "show", "default"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let text = String::from_utf8_lossy(&o.stdout);
            text.lines().find_map(|line| {
                let parts: Vec<&str> = line.split_whitespace().collect();
                parts
                    .windows(2)
                    .find(|w| w[0] == "dev")
                    .map(|w| w[1].to_string())
            })
        });

    // 1. Try reading routes via `ip -4 route show scope link`
    if let Ok(output) = Command::new("ip")
        .args(["-4", "route", "show", "scope", "link"])
        .output()
    {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            let mut fallback_cidr: Option<String> = None;
            for line in text.lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 3 && parts[1] == "dev" {
                    let dev = parts[2];
                    if !crate::sync::is_virtual_interface(dev) {
                        let cidr = parts[0];
                        if is_private_rfc1918_cidr(cidr) {
                            if default_dev.as_deref() == Some(dev) {
                                return cidr.to_string();
                            }
                            if fallback_cidr.is_none() {
                                fallback_cidr = Some(cidr.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(cidr) = fallback_cidr {
                return cidr;
            }
        }
    }

    // 2. Fallback to standard private Class C / B subnets (RFC 1918)
    "192.168.0.0/16".to_string()
}

/// Checks the host system's firewall status and port rules for Network Sync (54123 UDP/TCP and 54124 TCP)
pub fn check_firewall_status() -> FirewallCheckResult {
    let subnet = detect_local_subnet();

    // 1. Check Firewalld (Fedora / RHEL / CentOS / Arch with firewalld)
    if is_service_active("firewalld") {
        let has_rule = check_firewalld_allowed(54123);

        if has_rule {
            return FirewallCheckResult {
                is_firewall_active: true,
                firewall_name: "Firewalld".to_string(),
                has_issue: false,
                description: format!(
                    "Firewalld is active and sync ports are allowed for local network ({}).",
                    subnet
                ),
                recommended_command: None,
            };
        } else {
            let cmd = format!(
                "sudo firewall-cmd --permanent --add-rich-rule='rule family=\"ipv4\" source address=\"{}\" port port=\"54123\" protocol=\"udp\" accept' && sudo firewall-cmd --permanent --add-rich-rule='rule family=\"ipv4\" source address=\"{}\" port port=\"54123\" protocol=\"tcp\" accept' && sudo firewall-cmd --permanent --add-rich-rule='rule family=\"ipv4\" source address=\"{}\" port port=\"54124\" protocol=\"tcp\" accept' && sudo firewall-cmd --reload",
                subnet, subnet, subnet
            );
            return FirewallCheckResult {
                is_firewall_active: true,
                firewall_name: "Firewalld".to_string(),
                has_issue: true,
                description: format!(
                    "Firewalld is active. Port permissions must be granted for sync to work from your local network ({}).",
                    subnet
                ),
                recommended_command: Some(cmd),
            };
        }
    }

    // 2. Check UFW (Ubuntu / Debian / Linux Mint)
    if is_ufw_active() {
        let (ports_open, is_certain) = check_ufw_ports();
        if is_certain && ports_open {
            return FirewallCheckResult {
                is_firewall_active: true,
                firewall_name: "UFW".to_string(),
                has_issue: false,
                description: format!(
                    "UFW is active and 54123/54124 port rules are configured for local network ({}).",
                    subnet
                ),
                recommended_command: None,
            };
        } else {
            let cmd = format!(
                "sudo ufw allow from {} to any port 54123 && sudo ufw allow from {} to any port 54124",
                subnet, subnet
            );
            return FirewallCheckResult {
                is_firewall_active: true,
                firewall_name: "UFW".to_string(),
                has_issue: true,
                description: format!(
                    "UFW is active. For security, port permissions for 54123 and 54124 should only be granted to devices on your local network ({}).",
                    subnet
                ),
                recommended_command: Some(cmd),
            };
        }
    }

    // 3. Check nftables (Arch / CachyOS / Debian)
    if is_service_active("nftables") {
        if check_nftables_allowed() {
            return FirewallCheckResult {
                is_firewall_active: true,
                firewall_name: "nftables".to_string(),
                has_issue: false,
                description: format!(
                    "nftables is active and sync port 54123 is allowed for local network ({}).",
                    subnet
                ),
                recommended_command: None,
            };
        }
        let cmd = format!(
            "sudo nft add rule inet filter input ip saddr {} udp dport 54123 accept && sudo nft add rule inet filter input ip saddr {} tcp dport {{ 54123, 54124 }} accept",
            subnet, subnet
        );
        return FirewallCheckResult {
            is_firewall_active: true,
            firewall_name: "nftables".to_string(),
            has_issue: true,
            description: format!(
                "nftables service is active. Ensure sync ports are open for your local network ({}).",
                subnet
            ),
            recommended_command: Some(cmd),
        };
    }

    // 4. Check iptables
    if is_service_active("iptables") {
        let cmd = format!(
            "sudo iptables -A INPUT -s {} -p udp --dport 54123 -j ACCEPT && sudo iptables -A INPUT -s {} -p tcp -m multiport --dports 54123,54124 -j ACCEPT",
            subnet, subnet
        );
        return FirewallCheckResult {
            is_firewall_active: true,
            firewall_name: "iptables".to_string(),
            has_issue: true,
            description: format!(
                "iptables service is active. Sync ports must be allowed for your local network ({}).",
                subnet
            ),
            recommended_command: Some(cmd),
        };
    }

    // 5. No active firewall service detected
    FirewallCheckResult {
        is_firewall_active: false,
        firewall_name: "None / Inactive".to_string(),
        has_issue: false,
        description:
            "No active firewall restriction detected on your system (Ports are unblocked)."
                .to_string(),
        recommended_command: None,
    }
}

fn is_service_active(service: &str) -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", service])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn check_firewalld_allowed(port: u16) -> bool {
    // 1. Direct query-port check
    let port_str = port.to_string();
    let udp_ok = query_firewalld_port(port, "udp");
    let tcp_ok = query_firewalld_port(port, "tcp");
    if udp_ok && tcp_ok {
        return true;
    }

    // 2. Rich rules or zone list inspection (including Fedora Workstation 1025-65535 high-port range)
    if let Ok(output) = Command::new("firewall-cmd").arg("--list-all").output() {
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if text.contains(&port_str)
                || text.contains("54124")
                || text.contains("1025-65535")
                || text.contains("1024-65535")
            {
                return true;
            }
        }
    }
    false
}

fn query_firewalld_port(port: u16, proto: &str) -> bool {
    let port_arg = format!("{}/{}", port, proto);
    Command::new("firewall-cmd")
        .args(["--query-port", &port_arg])
        .output()
        .map(|o| {
            if o.status.success() {
                String::from_utf8_lossy(&o.stdout).trim() == "yes"
            } else {
                false
            }
        })
        .unwrap_or(false)
}

fn is_ufw_active() -> bool {
    // 1. On Debian/Ubuntu systems, ufw.service runs on boot and remains in 'active (exited)' state
    // due to RemainAfterExit=yes. However, ufw-init immediately exits without applying any iptables
    // rules if ENABLED=no in /etc/ufw/ufw.conf.
    // Therefore, systemctl is-active ufw returns true even when UFW is completely inactive!
    if let Ok(content) = std::fs::read_to_string("/etc/ufw/ufw.conf") {
        for line in content.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("ENABLED=") {
                let v = val
                    .trim_matches('"')
                    .trim_matches('\'')
                    .trim()
                    .to_lowercase();
                return v == "yes" || v == "true";
            }
        }
        return false;
    }

    // 2. If ufw.conf cannot be read or doesn't exist, check systemd and try passwordless sudo ufw status
    if is_service_active("ufw") {
        if let Ok(output) = Command::new("sudo").args(["-n", "ufw", "status"]).output() {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                return text.contains("Status: active");
            }
        }
    }

    false
}

fn check_ufw_ports() -> (bool, bool) {
    // 1. Check if /etc/ufw/user.rules can be read directly
    if let Ok(rules) = std::fs::read_to_string("/etc/ufw/user.rules") {
        let has_rule = rules.contains("54123");
        return (has_rule, true);
    }
    // 2. Try running ufw status if passwordless sudo is configured
    if let Ok(output) = Command::new("sudo").args(["-n", "ufw", "status"]).output() {
        if output.status.success() {
            let out_str = String::from_utf8_lossy(&output.stdout);
            let has_rule = out_str.contains("54123") && out_str.contains("ALLOW");
            return (has_rule, true);
        }
    }
    (false, false)
}

fn ruleset_allows_sync_port(ruleset: &str) -> bool {
    ruleset.lines().any(|line| {
        let trimmed = line.trim();
        !trimmed.starts_with('#') && trimmed.contains("54123") && trimmed.contains("accept")
    })
}

fn check_nftables_allowed() -> bool {
    let probes: &[(&str, &[&str])] = &[
        ("nft", &["list", "ruleset"]),
        ("sudo", &["-n", "nft", "list", "ruleset"]),
    ];
    for (bin, args) in probes {
        if let Ok(output) = Command::new(bin).args(*args).output() {
            if output.status.success() {
                let text = String::from_utf8_lossy(&output.stdout);
                if ruleset_allows_sync_port(&text) {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_local_subnet_format() {
        let subnet = detect_local_subnet();
        assert!(subnet.contains('/'));
        assert!(
            subnet.starts_with("192.168.")
                || subnet.starts_with("10.")
                || subnet.starts_with("172.")
        );
    }

    #[test]
    fn test_check_firewall_status_runs_without_panicking() {
        let result = check_firewall_status();
        assert!(!result.firewall_name.is_empty());
        assert!(!result.description.is_empty());
        if result.has_issue {
            assert!(result.recommended_command.is_some());
            let cmd = result.recommended_command.unwrap();
            assert!(cmd.contains("54123"));
        }
    }

    #[test]
    fn test_ufw_detection_logic() {
        let active = is_ufw_active();
        if let Ok(content) = std::fs::read_to_string("/etc/ufw/ufw.conf") {
            if content.contains("ENABLED=no") {
                assert!(!active, "UFW should not be reported active when ENABLED=no");
            }
        }
    }

    #[test]
    fn test_nftables_ruleset_allows_sync_port() {
        let allowed = r#"
table inet filter {
    chain input {
        type filter hook input priority filter; policy drop;
        ip saddr 192.168.1.0/24 udp dport 54123 accept
        ip saddr 192.168.1.0/24 tcp dport { 54123, 54124 } accept
    }
}
"#;
        assert!(ruleset_allows_sync_port(allowed));

        let blocked = r#"
table inet filter {
    chain input {
        type filter hook input priority filter; policy drop;
        # udp dport 54123 accept
        tcp dport 54123 drop
    }
}
"#;
        assert!(!ruleset_allows_sync_port(blocked));
    }
}
