#![allow(clippy::collapsible_if)]
//! Local HTTP CONNECT adapter (127.0.0.1 only).
//!
//! Discord / Chrome are pointed at this proxy. For allowlisted hosts the
//! TLS ClientHello is captured and delivered by the native desync engine
//! (`crate::desync`), which also resolves names through non-ISP DNS. Other
//! hosts are relayed directly and untouched. Private / loopback targets are
//! always refused so the proxy can never be abused to reach the LAN.

use crate::desync::{DesyncEngine, extract_sni, first_record_len};
use crate::diagnostics::DiagnosticsState;
use crate::domain::DomainAllowlist;
use crate::tunnel::{dev_log, relay_streams};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub struct AdapterProxy {
    pub port: u16,
    running: Arc<AtomicBool>,
}

impl AdapterProxy {
    pub fn start(
        port: u16,
        engine: Arc<DesyncEngine>,
        allowlist: Arc<DomainAllowlist>,
        diagnostics: Arc<Mutex<DiagnosticsState>>,
    ) -> Self {
        let running = Arc::new(AtomicBool::new(true));
        let r_flag = running.clone();

        thread::spawn(move || {
            let listener = match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => listener,
                Err(e) => {
                    dev_log(&format!("[ADAPTER] bind 127.0.0.1:{port} failed: {e}"));
                    return;
                }
            };
            if listener.set_nonblocking(true).is_err() {
                return;
            }

            while r_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client_stream, _)) => {
                        // Windows: accepted sockets inherit the listener's
                        // non-blocking mode. Without this, a CONNECT that is
                        // not yet in the buffer reads as WouldBlock and the
                        // connection was silently dropped (random failures).
                        let _ = client_stream.set_nonblocking(false);
                        let _ = client_stream.set_nodelay(true);
                        let al = Arc::clone(&allowlist);
                        let diag = Arc::clone(&diagnostics);
                        let eng = Arc::clone(&engine);
                        thread::spawn(move || {
                            let mut client_stream = client_stream;
                            handle_connection(&mut client_stream, &eng, &al, &diag);
                        });
                    }
                    Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(20)),
                }
            }
        });

        Self { port, running }
    }

    pub fn stop(&self) {
        self.running.store(false, Ordering::Relaxed);
    }
}

/// True for loopback / private / link-local targets and local names.
fn is_private_target(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".local") {
        return true;
    }
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.octets()[0] == 0
        }
        Ok(IpAddr::V6(v6)) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || (first & 0xfe00) == 0xfc00 // unique local
                || (first & 0xffc0) == 0xfe80 // link local
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_private() || v4.is_loopback())
        }
        Err(_) => false,
    }
}

/// Splits "host:port" / "[v6]:port". Port defaults to `default_port`.
fn split_host_port(value: &str, default_port: u16) -> (String, u16) {
    if let Some(rest) = value.strip_prefix('[') {
        if let Some((host, tail)) = rest.split_once(']') {
            let port = tail
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port);
            return (host.to_string(), port);
        }
    }
    match value.rsplit_once(':') {
        Some((host, port)) if !host.contains(':') => (
            host.to_string(),
            port.parse().unwrap_or(default_port),
        ),
        _ => (value.to_string(), default_port),
    }
}

/// Reads from `client` until `buf` holds the complete first TLS record.
fn read_tls_record(client: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    let mut tmp = [0u8; 8192];
    loop {
        if let Some(total) = first_record_len(buf) {
            if buf.len() >= total {
                return true;
            }
        } else if buf.len() >= 5 {
            return false; // not TLS
        }
        if buf.len() > 64 * 1024 {
            return false;
        }
        match client.read(&mut tmp) {
            Ok(0) => return false,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return false,
        }
    }
}

/// Delivers a ClientHello through the desync engine and relays the session.
fn tunnel_tls(
    client: &mut TcpStream,
    engine: &DesyncEngine,
    host: &str,
    port: u16,
    hello: &[u8],
    diagnostics: &Arc<Mutex<DiagnosticsState>>,
) {
    match engine.establish_tls(host, port, hello) {
        Ok((mut server, first_answer)) => {
            diagnostics.lock().unwrap().discord_forwarded += 1;
            if client.write_all(&first_answer).is_ok() {
                relay_streams(client, &mut server, Some(format!("{host}:{port}")));
            }
        }
        Err(error) => {
            diagnostics.lock().unwrap().discord_failed += 1;
            dev_log(&format!("[FAILED] {host}:{port} {error}"));
        }
    }
}

/// Direct relay (no DPI bypass) using the system resolver.
fn relay_direct(client: &mut TcpStream, host: &str, port: u16, early: &[u8]) -> bool {
    let addrs: Vec<_> = match (host, port).to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(_) => return false,
    };
    for addr in addrs.iter().take(4) {
        if is_private_target(&addr.ip().to_string()) {
            continue;
        }
        if let Ok(mut direct) = TcpStream::connect_timeout(addr, Duration::from_secs(8)) {
            if !early.is_empty() && direct.write_all(early).is_err() {
                return false;
            }
            dev_log(&format!("[PASSTHROUGH] {host}:{port}"));
            relay_streams(client, &mut direct, Some(format!("{host}:{port}")));
            return true;
        }
    }
    false
}

fn handle_connection(
    client: &mut TcpStream,
    engine: &Arc<DesyncEngine>,
    allowlist: &DomainAllowlist,
    diagnostics: &Arc<Mutex<DiagnosticsState>>,
) {
    let _ = client.set_read_timeout(Some(Duration::from_secs(15)));
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];

    // Read the proxy request header (or a raw ClientHello from the
    // transparent receiver).
    let header_end = loop {
        match client.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => return,
        }
        if buf[0] == 0x16 {
            // Raw TLS (reflected flow): route by SNI.
            if !read_tls_record(client, &mut buf) {
                return;
            }
            let Some(sni) = extract_sni(&buf) else {
                return;
            };
            diagnostics
                .lock()
                .unwrap()
                .observed_hosts
                .insert(sni.clone());
            if is_private_target(&sni) {
                return;
            }
            if allowlist.is_allowed(&sni) {
                tunnel_tls(client, engine, &sni, 443, &buf, diagnostics);
            } else {
                relay_direct(client, &sni, 443, &buf);
            }
            return;
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16 * 1024 {
            return;
        }
    };

    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut req = httparse::Request::new(&mut headers);
    if req.parse(&buf).is_err() {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        return;
    }
    let method = req.method.unwrap_or_default().to_string();
    let path = req.path.unwrap_or_default().to_string();
    let host_header = req
        .headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("host"))
        .and_then(|h| std::str::from_utf8(h.value).ok())
        .map(str::to_string);

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(&path, 443);
        let early = buf[header_end..].to_vec();
        handle_connect(client, engine, allowlist, diagnostics, &host, port, early);
        return;
    }

    // Plain HTTP proxy request (absolute-form). Discord never needs it, but
    // keep it working for completeness.
    let authority = path
        .strip_prefix("http://")
        .map(|rest| rest.split('/').next().unwrap_or_default().to_string())
        .or(host_header)
        .unwrap_or_default();
    if authority.is_empty() {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n");
        return;
    }
    let (host, port) = split_host_port(&authority, 80);
    diagnostics
        .lock()
        .unwrap()
        .observed_hosts
        .insert(host.clone());
    if is_private_target(&host) {
        diagnostics.lock().unwrap().non_discord_rejected += 1;
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
        return;
    }
    if allowlist.is_allowed(&host) {
        match engine.connect_plain(&host, port) {
            Ok(mut server) => {
                if server.write_all(&buf).is_ok() {
                    diagnostics.lock().unwrap().discord_forwarded += 1;
                    relay_streams(client, &mut server, Some(format!("{host}:{port}")));
                }
            }
            Err(e) => {
                diagnostics.lock().unwrap().discord_failed += 1;
                dev_log(&format!("[FAILED] http {host}:{port} {e}"));
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
            }
        }
    } else if !relay_direct(client, &host, port, &buf) {
        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
    }
}

fn handle_connect(
    client: &mut TcpStream,
    engine: &Arc<DesyncEngine>,
    allowlist: &DomainAllowlist,
    diagnostics: &Arc<Mutex<DiagnosticsState>>,
    host: &str,
    port: u16,
    early: Vec<u8>,
) {
    diagnostics
        .lock()
        .unwrap()
        .observed_hosts
        .insert(host.to_string());

    if host.is_empty() || is_private_target(host) {
        diagnostics.lock().unwrap().non_discord_rejected += 1;
        let _ = client.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n");
        dev_log(&format!("[REJECT] {host}:{port} private target"));
        return;
    }

    if !allowlist.is_allowed(host) {
        // Not a bypass target: plain relay, untouched.
        let addrs: Vec<_> = match (host, port).to_socket_addrs() {
            Ok(a) => a.filter(|a| !is_private_target(&a.ip().to_string())).collect(),
            Err(_) => Vec::new(),
        };
        let direct = addrs
            .iter()
            .take(4)
            .find_map(|a| TcpStream::connect_timeout(a, Duration::from_secs(8)).ok());
        match direct {
            Some(mut direct) => {
                diagnostics.lock().unwrap().non_discord_forwarded += 1;
                if client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .is_err()
                {
                    return;
                }
                if !early.is_empty() && direct.write_all(&early).is_err() {
                    return;
                }
                dev_log(&format!("[PASSTHROUGH] {host}:{port}"));
                relay_streams(client, &mut direct, Some(format!("{host}:{port}")));
            }
            None => {
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n");
                dev_log(&format!("[FAILED] {host}:{port} direct_unreachable"));
            }
        }
        return;
    }

    // Bypass target: accept the tunnel first so the client sends its
    // ClientHello, then let the desync engine deliver it.
    if client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .is_err()
    {
        return;
    }
    let mut first = early;
    if first.is_empty() {
        let mut tmp = [0u8; 8192];
        match client.read(&mut tmp) {
            Ok(n) if n > 0 => first.extend_from_slice(&tmp[..n]),
            _ => return,
        }
    }

    if first[0] == 0x16 {
        read_tls_record(client, &mut first);
        tunnel_tls(client, engine, host, port, &first, diagnostics);
        return;
    }

    // Non-TLS payload inside CONNECT (rare): plain connection, secure DNS.
    match engine.connect_plain(host, port) {
        Ok(mut server) => {
            if server.write_all(&first).is_ok() {
                diagnostics.lock().unwrap().discord_forwarded += 1;
                relay_streams(client, &mut server, Some(format!("{host}:{port}")));
            }
        }
        Err(e) => {
            diagnostics.lock().unwrap().discord_failed += 1;
            dev_log(&format!("[FAILED] {host}:{port} {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_targets_are_refused() {
        for host in [
            "localhost",
            "127.0.0.1",
            "::1",
            "[::1]",
            "10.0.0.5",
            "172.16.4.4",
            "192.168.1.1",
            "169.254.1.1",
            "0.0.0.0",
            "printer.local",
            "fd00::1",
        ] {
            assert!(is_private_target(host), "{host} should be private");
        }
        for host in ["discord.com", "162.159.128.233", "172.15.0.1", "2606:4700::1"] {
            assert!(!is_private_target(host), "{host} should be public");
        }
    }

    #[test]
    fn host_port_parsing() {
        assert_eq!(
            split_host_port("discord.com:443", 80),
            ("discord.com".to_string(), 443)
        );
        assert_eq!(
            split_host_port("[2606:4700::1]:8443", 443),
            ("2606:4700::1".to_string(), 8443)
        );
        assert_eq!(
            split_host_port("gateway.discord.gg", 443),
            ("gateway.discord.gg".to_string(), 443)
        );
    }
}
