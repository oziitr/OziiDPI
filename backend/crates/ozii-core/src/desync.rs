//! Native user-mode DPI desync engine.
//!
//! No driver, no admin rights and no external binary. The adapter hands us
//! the client's complete TLS ClientHello; we open our own TCP connection to
//! the real server and send that ClientHello in a shape that mid-path DPI
//! (Türk Telekom, Superonline, Vodafone TR ...) cannot reassemble:
//!
//! * `tlsrec`  – the single TLS record is re-framed into several TLS records,
//!   cut in the middle of the SNI host name (ByeDPI `--tlsrec`).
//! * `split`   – the bytes are written as separate TCP segments with
//!   TCP_NODELAY (ByeDPI `--split`).
//! * `disorder`– the first segment leaves with IP TTL = 1, dies at the first
//!   hop and is retransmitted by the kernel *after* the rest, so DPI sees the
//!   stream out of order (ByeDPI `--disorder`, Windows compatible).
//!
//! Every connection probes the server's answer. When DPI resets or
//! black-holes the attempt, the next strategy is tried on a fresh TCP
//! connection with the same buffered ClientHello (ByeDPI `--auto=torst`).
//! The first strategy that works is remembered and persisted, so later
//! connections and later app starts use it immediately.
//!
//! DNS: Turkish ISP resolvers (and transparent port-53 interception) return
//! poisoned answers for blocked names. We therefore resolve through public
//! resolvers on *alternative ports* (Yandex 1253, AdGuard/OpenDNS 5353 ...)
//! and fall back to DNS-over-TCP and finally the system resolver, dropping
//! bogus/block-page answers at every step.

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use crate::engine::DpiMode;
use crate::tunnel::dev_log;

// ---------------------------------------------------------------------------
// Strategies

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// TLS record split inside SNI + TCP split after the first byte.
    TlsRecSplit,
    /// Plain TCP segmentation: 1 byte, then up to the middle of SNI, then rest.
    SniSplit,
    /// TLS record split + first segment sent with TTL 1 (out of order).
    TlsRecDisorder,
    /// TCP split with the first byte sent with TTL 1 (out of order).
    Disorder,
    /// Many small TLS records around the SNI, every record its own segment.
    TlsRecMulti,
    /// No manipulation at all (networks that only poison DNS).
    Plain,
}

impl Strategy {
    pub const ALL: [Strategy; 6] = [
        Strategy::TlsRecSplit,
        Strategy::SniSplit,
        Strategy::TlsRecDisorder,
        Strategy::Disorder,
        Strategy::TlsRecMulti,
        Strategy::Plain,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Strategy::TlsRecSplit => "tlsrec-split",
            Strategy::SniSplit => "sni-split",
            Strategy::TlsRecDisorder => "tlsrec-disorder",
            Strategy::Disorder => "disorder",
            Strategy::TlsRecMulti => "tlsrec-multi",
            Strategy::Plain => "plain",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|s| s.name().eq_ignore_ascii_case(name.trim()))
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|s| *s == self).unwrap_or(0)
    }
}

/// Bytes to write plus the offsets where a new TCP segment must start.
struct SendPlan {
    data: Vec<u8>,
    cuts: Vec<usize>,
    low_ttl_first: bool,
}

/// Returns (offset, length) of the SNI host name inside a TLS ClientHello
/// record buffer (offsets are absolute positions in `buf`).
pub fn sni_span(buf: &[u8]) -> Option<(usize, usize)> {
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    let rec_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    let end = buf.len().min(5 + rec_len);
    let mut p = 5;
    if p >= end || buf[p] != 0x01 {
        return None;
    }
    p += 1;
    if p + 3 > end {
        return None;
    }
    let hs_len = ((buf[p] as usize) << 16) | ((buf[p + 1] as usize) << 8) | buf[p + 2] as usize;
    p += 3;
    let hs_end = end.min(p + hs_len);
    p += 34; // version + random
    if p >= hs_end {
        return None;
    }
    let sid_len = buf[p] as usize;
    p += 1 + sid_len;
    if p + 2 > hs_end {
        return None;
    }
    let cs_len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2 + cs_len;
    if p >= hs_end {
        return None;
    }
    let cm_len = buf[p] as usize;
    p += 1 + cm_len;
    if p + 2 > hs_end {
        return None;
    }
    let ext_total = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
    p += 2;
    let ext_end = hs_end.min(p + ext_total);
    while p + 4 <= ext_end {
        let ext_type = u16::from_be_bytes([buf[p], buf[p + 1]]);
        let ext_len = u16::from_be_bytes([buf[p + 2], buf[p + 3]]) as usize;
        let data_start = p + 4;
        let data_end = ext_end.min(data_start + ext_len);
        if ext_type == 0x0000 {
            // server_name_list(2) + name_type(1) + name_len(2) + name
            let d = &buf[data_start..data_end];
            if d.len() >= 5 && d[2] == 0x00 {
                let name_len = u16::from_be_bytes([d[3], d[4]]) as usize;
                if name_len > 0 && d.len() >= 5 + name_len {
                    return Some((data_start + 5, name_len));
                }
            }
            return None;
        }
        p = data_end;
    }
    None
}

pub fn extract_sni(buf: &[u8]) -> Option<String> {
    let (start, len) = sni_span(buf)?;
    std::str::from_utf8(&buf[start..start + len])
        .ok()
        .map(str::to_string)
}

/// Total size of the first TLS record when the header is available.
pub fn first_record_len(buf: &[u8]) -> Option<usize> {
    if buf.len() < 5 || buf[0] != 0x16 {
        return None;
    }
    Some(5 + u16::from_be_bytes([buf[3], buf[4]]) as usize)
}

/// Re-frames the first TLS record of `buf` into several records cut at the
/// absolute offsets `points`. Returns the new bytes and the start offset of
/// every produced record. Trailing bytes after the first record are kept.
fn tls_record_split(buf: &[u8], points: &[usize]) -> Option<(Vec<u8>, Vec<usize>)> {
    let end = first_record_len(buf)?;
    if buf.len() < end {
        return None;
    }
    let mut pts: Vec<usize> = points
        .iter()
        .copied()
        .filter(|p| *p > 5 && *p < end)
        .collect();
    pts.sort_unstable();
    pts.dedup();
    if pts.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(buf.len() + 5 * pts.len());
    let mut starts = Vec::with_capacity(pts.len() + 1);
    let mut prev = 5;
    for p in pts.into_iter().chain(std::iter::once(end)) {
        starts.push(out.len());
        out.extend_from_slice(&buf[0..3]);
        out.extend_from_slice(&((p - prev) as u16).to_be_bytes());
        out.extend_from_slice(&buf[prev..p]);
        prev = p;
    }
    out.extend_from_slice(&buf[end..]);
    Some((out, starts))
}

fn build_plan(strategy: Strategy, hello: &[u8]) -> SendPlan {
    let (sni_start, sni_len) = sni_span(hello).unwrap_or_else(|| {
        let mid = (hello.len() / 2).clamp(1, 64);
        (mid.saturating_sub(1).max(1), 2)
    });
    let mid = sni_start + (sni_len / 2).max(1);

    let plain_cuts = |cuts: Vec<usize>| -> Vec<usize> {
        let mut c: Vec<usize> = cuts
            .into_iter()
            .filter(|c| *c > 0 && *c < hello.len())
            .collect();
        c.sort_unstable();
        c.dedup();
        c
    };

    let tlsrec = |points: &[usize]| tls_record_split(hello, points);

    match strategy {
        Strategy::Plain => SendPlan {
            data: hello.to_vec(),
            cuts: Vec::new(),
            low_ttl_first: false,
        },
        Strategy::SniSplit => SendPlan {
            data: hello.to_vec(),
            cuts: plain_cuts(vec![1, mid]),
            low_ttl_first: false,
        },
        Strategy::Disorder => SendPlan {
            data: hello.to_vec(),
            cuts: plain_cuts(vec![1, mid]),
            low_ttl_first: true,
        },
        Strategy::TlsRecSplit | Strategy::TlsRecDisorder => match tlsrec(&[mid][..]) {
            Some((data, starts)) => {
                let mut cuts = vec![1];
                cuts.extend(starts.into_iter().skip(1));
                SendPlan {
                    data,
                    cuts,
                    low_ttl_first: strategy == Strategy::TlsRecDisorder,
                }
            }
            None => SendPlan {
                data: hello.to_vec(),
                cuts: plain_cuts(vec![1, mid]),
                low_ttl_first: strategy == Strategy::TlsRecDisorder,
            },
        },
        Strategy::TlsRecMulti => {
            let points = [6, sni_start + 1, mid, sni_start + sni_len.saturating_sub(1)];
            match tlsrec(&points[..]) {
                Some((data, starts)) => {
                    let mut cuts = vec![1];
                    cuts.extend(starts.into_iter().skip(1));
                    // every record boundary +2 bytes as an extra segment
                    let extra: Vec<usize> = cuts.iter().map(|c| c + 2).collect();
                    cuts.extend(extra);
                    let len = data.len();
                    let mut cuts: Vec<usize> =
                        cuts.into_iter().filter(|c| *c > 0 && *c < len).collect();
                    cuts.sort_unstable();
                    cuts.dedup();
                    SendPlan {
                        data,
                        cuts,
                        low_ttl_first: false,
                    }
                }
                None => SendPlan {
                    data: hello.to_vec(),
                    cuts: plain_cuts(vec![1, sni_start + 1, mid]),
                    low_ttl_first: false,
                },
            }
        }
    }
}

fn send_plan(stream: &mut TcpStream, plan: &SendPlan) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    if plan.cuts.is_empty() {
        return stream.write_all(&plan.data);
    }
    let original_ttl = stream.ttl().unwrap_or(128);
    let mut prev = 0usize;
    for (i, cut) in plan
        .cuts
        .iter()
        .copied()
        .chain(std::iter::once(plan.data.len()))
        .enumerate()
    {
        if cut <= prev {
            continue;
        }
        let low = plan.low_ttl_first && i == 0;
        if low {
            let _ = stream.set_ttl(1);
        }
        stream.write_all(&plan.data[prev..cut])?;
        if low {
            // Let the segment leave with TTL 1 before restoring the TTL
            // used for the remaining segments and the retransmission.
            std::thread::sleep(Duration::from_millis(3));
            let _ = stream.set_ttl(original_ttl);
        }
        prev = cut;
        // Keeps Windows from coalescing the segments.
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Secure-ish resolver (std only, no ISP DNS)

/// (address, tcp?) in priority order. Alternative ports first: they are not
/// subject to the transparent port-53 interception used by Turkish ISPs.
const DNS_SERVERS: &[(&str, bool)] = &[
    ("77.88.8.8:1253", false),      // Yandex, alt port (GoodbyeDPI-Turkey default)
    ("77.88.8.1:1253", false),      // Yandex secondary
    ("94.140.14.140:5353", false),  // AdGuard unfiltered, alt port
    ("208.67.222.222:5353", false), // OpenDNS, alt port
    ("208.67.220.220:443", false),  // OpenDNS, port 443
    ("1.1.1.1:53", true),           // Cloudflare over TCP
    ("8.8.8.8:53", true),           // Google over TCP
    ("9.9.9.9:53", true),           // Quad9 over TCP
];
/// Answers from these servers are accepted immediately.
const PREFERRED_DNS: usize = 5;

/// Known ISP block-page / sinkhole addresses.
const BLOCK_IPS: &[Ipv4Addr] = &[
    Ipv4Addr::new(195, 175, 254, 2), // Türk Telekom warning page
    Ipv4Addr::new(195, 175, 254, 6),
];

pub fn is_bogus_ip(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || o[0] == 0
        || o[0] >= 224
        || (o[0] == 100 && (o[1] & 0xC0) == 64)
        || BLOCK_IPS.contains(&ip)
}

static DNS_ID: AtomicU16 = AtomicU16::new(0);

fn next_dns_id() -> u16 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    (nanos as u16) ^ DNS_ID.fetch_add(0x9E37, Ordering::Relaxed)
}

fn build_query(id: u16, host: &str) -> Option<Vec<u8>> {
    let host = host.trim_end_matches('.');
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    let mut q = Vec::with_capacity(18 + host.len());
    q.extend_from_slice(&id.to_be_bytes());
    q.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in host.split('.') {
        if label.is_empty() || label.len() > 63 {
            return None;
        }
        q.push(label.len() as u8);
        q.extend_from_slice(label.as_bytes());
    }
    q.push(0);
    q.extend_from_slice(&[0, 1, 0, 1]); // A, IN
    Some(q)
}

fn skip_name(b: &[u8], mut p: usize) -> Option<usize> {
    for _ in 0..128 {
        let l = *b.get(p)? as usize;
        if l == 0 {
            return Some(p + 1);
        }
        if l & 0xC0 == 0xC0 {
            return Some(p + 2);
        }
        p += 1 + l;
    }
    None
}

/// Parses A records. Returns (addresses, ttl seconds).
fn parse_response(id: u16, r: &[u8]) -> Option<(Vec<Ipv4Addr>, u32)> {
    if r.len() < 12 || r[0..2] != id.to_be_bytes() {
        return None;
    }
    if r[2] & 0x80 == 0 || r[3] & 0x0F != 0 {
        return None; // not a response, or rcode != NOERROR
    }
    let qd = u16::from_be_bytes([r[4], r[5]]);
    let an = u16::from_be_bytes([r[6], r[7]]);
    let mut p = 12;
    for _ in 0..qd {
        p = skip_name(r, p)? + 4;
    }
    let mut ips = Vec::new();
    let mut ttl = u32::MAX;
    for _ in 0..an {
        p = skip_name(r, p)?;
        if p + 10 > r.len() {
            return None;
        }
        let typ = u16::from_be_bytes([r[p], r[p + 1]]);
        let class = u16::from_be_bytes([r[p + 2], r[p + 3]]);
        let rttl = u32::from_be_bytes([r[p + 4], r[p + 5], r[p + 6], r[p + 7]]);
        let rdlen = u16::from_be_bytes([r[p + 8], r[p + 9]]) as usize;
        p += 10;
        if p + rdlen > r.len() {
            return None;
        }
        if typ == 1 && class == 1 && rdlen == 4 {
            ips.push(Ipv4Addr::new(r[p], r[p + 1], r[p + 2], r[p + 3]));
            ttl = ttl.min(rttl);
        }
        p += rdlen;
    }
    if ips.is_empty() || ips.iter().any(|ip| is_bogus_ip(*ip)) {
        return None;
    }
    Some((ips, ttl))
}

fn query_udp(server: &str, host: &str) -> Option<(Vec<Ipv4Addr>, u32)> {
    let addr: SocketAddr = server.parse().ok()?;
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.set_read_timeout(Some(Duration::from_millis(1200))).ok()?;
    let id = next_dns_id();
    let q = build_query(id, host)?;
    for _ in 0..2 {
        sock.send_to(&q, addr).ok()?;
        let mut buf = [0u8; 1500];
        let deadline = Instant::now() + Duration::from_millis(1200);
        while Instant::now() < deadline {
            match sock.recv_from(&mut buf) {
                Ok((n, from)) if from == addr => {
                    if let Some(answer) = parse_response(id, &buf[..n]) {
                        return Some(answer);
                    }
                }
                Ok(_) => {}
                Err(_) => break,
            }
        }
    }
    None
}

fn query_tcp(server: &str, host: &str) -> Option<(Vec<Ipv4Addr>, u32)> {
    let addr: SocketAddr = server.parse().ok()?;
    let mut s = TcpStream::connect_timeout(&addr, Duration::from_millis(1500)).ok()?;
    s.set_read_timeout(Some(Duration::from_millis(2000))).ok()?;
    s.set_write_timeout(Some(Duration::from_millis(2000))).ok()?;
    let id = next_dns_id();
    let q = build_query(id, host)?;
    let mut framed = (q.len() as u16).to_be_bytes().to_vec();
    framed.extend_from_slice(&q);
    s.write_all(&framed).ok()?;
    let mut len = [0u8; 2];
    s.read_exact(&mut len).ok()?;
    let mut body = vec![0u8; u16::from_be_bytes(len) as usize];
    s.read_exact(&mut body).ok()?;
    parse_response(id, &body)
}

#[derive(Default)]
pub struct SecureResolver {
    cache: Mutex<HashMap<String, (Vec<Ipv4Addr>, Instant)>>,
}

impl SecureResolver {
    pub fn resolve(&self, host: &str) -> Vec<Ipv4Addr> {
        if let Ok(ip) = host.parse::<Ipv4Addr>() {
            return vec![ip];
        }
        let key = host.trim_end_matches('.').to_ascii_lowercase();
        {
            let cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            if let Some((ips, expires)) = cache.get(&key)
                && *expires > Instant::now()
            {
                return ips.clone();
            }
        }

        let resolved = Self::race(&key).or_else(|| Self::system(&key));
        match resolved {
            Some((ips, ttl)) => {
                let ttl = Duration::from_secs(u64::from(ttl.clamp(60, 900)));
                dev_log(&format!("[DNS] {key} -> {ips:?}"));
                self.cache
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(key, (ips.clone(), Instant::now() + ttl));
                ips
            }
            None => {
                dev_log(&format!("[DNS] {key} -> unresolved"));
                Vec::new()
            }
        }
    }

    /// Queries every server in parallel. Answers from preferred servers win
    /// immediately; others are accepted after a short grace period.
    fn race(host: &str) -> Option<(Vec<Ipv4Addr>, u32)> {
        let (tx, rx) = mpsc::channel::<(usize, Vec<Ipv4Addr>, u32)>();
        for (index, (server, tcp)) in DNS_SERVERS.iter().enumerate() {
            let tx = tx.clone();
            let host = host.to_string();
            let server = *server;
            let tcp = *tcp;
            std::thread::spawn(move || {
                let answer = if tcp {
                    query_tcp(server, &host)
                } else {
                    query_udp(server, &host)
                };
                if let Some((ips, ttl)) = answer {
                    let _ = tx.send((index, ips, ttl));
                }
            });
        }
        drop(tx);

        let started = Instant::now();
        let grace = Duration::from_millis(1500);
        let hard = Duration::from_millis(4000);
        let mut best: Option<(usize, Vec<Ipv4Addr>, u32)> = None;
        loop {
            let elapsed = started.elapsed();
            if elapsed >= hard || (best.is_some() && elapsed >= grace) {
                break;
            }
            let limit = if best.is_some() { grace } else { hard };
            let wait = limit.saturating_sub(elapsed);
            match rx.recv_timeout(wait) {
                Ok((index, ips, ttl)) => {
                    if index < PREFERRED_DNS {
                        return Some((ips, ttl));
                    }
                    if best.as_ref().is_none_or(|b| index < b.0) {
                        best = Some((index, ips, ttl));
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        best.map(|(_, ips, ttl)| (ips, ttl))
    }

    fn system(host: &str) -> Option<(Vec<Ipv4Addr>, u32)> {
        let ips: Vec<Ipv4Addr> = (host, 443)
            .to_socket_addrs()
            .ok()?
            .filter_map(|a| match a.ip() {
                IpAddr::V4(v4) if !is_bogus_ip(v4) => Some(v4),
                _ => None,
            })
            .collect();
        (!ips.is_empty()).then_some((ips, 120))
    }
}

// ---------------------------------------------------------------------------
// Engine

pub struct DesyncEngine {
    pub resolver: SecureResolver,
    best: AtomicUsize,
}

fn strategy_file() -> PathBuf {
    let base = std::env::var("LOCALAPPDATA")
        .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
    PathBuf::from(base).join("OziiDPI").join("strategy.txt")
}

impl DesyncEngine {
    pub fn new(mode: &DpiMode) -> Arc<Self> {
        let hinted = match mode {
            DpiMode::Turbo => Strategy::SniSplit,
            DpiMode::Balanced { .. } => Strategy::TlsRecSplit,
            DpiMode::Strong => Strategy::TlsRecDisorder,
            DpiMode::StrongAdvanced { .. } => Strategy::TlsRecMulti,
        };
        let learned = std::fs::read_to_string(strategy_file())
            .ok()
            .and_then(|s| Strategy::from_name(&s));
        let start = learned.unwrap_or(hinted);
        dev_log(&format!("[DESYNC] starting strategy {}", start.name()));
        Arc::new(Self {
            resolver: SecureResolver::default(),
            best: AtomicUsize::new(start.index()),
        })
    }

    pub fn current_strategy(&self) -> Strategy {
        Strategy::ALL[self.best.load(Ordering::Relaxed) % Strategy::ALL.len()]
    }

    fn remember(&self, strategy: Strategy) {
        let previous = self.best.swap(strategy.index(), Ordering::Relaxed);
        if previous != strategy.index() {
            dev_log(&format!("[DESYNC] learned strategy {}", strategy.name()));
            let path = strategy_file();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, strategy.name());
        }
    }

    fn addresses(&self, host: &str, port: u16) -> Vec<SocketAddr> {
        self.resolver
            .resolve(host)
            .into_iter()
            .map(|ip| SocketAddr::new(IpAddr::V4(ip), port))
            .collect()
    }

    /// Plain TCP connection using the secure resolver (non-TLS traffic).
    pub fn connect_plain(&self, host: &str, port: u16) -> Result<TcpStream, String> {
        let addrs = self.addresses(host, port);
        if addrs.is_empty() {
            return Err(format!("{host}: DNS çözülemedi"));
        }
        for addr in addrs.iter().take(4) {
            if let Ok(s) = TcpStream::connect_timeout(addr, Duration::from_secs(6)) {
                return Ok(s);
            }
        }
        Err(format!("{host}:{port}: bağlantı kurulamadı"))
    }

    /// Opens a connection to `host:port`, delivers `hello` with a DPI
    /// desync strategy and verifies that the server answered with a TLS
    /// handshake. Returns the stream plus the server bytes already read.
    pub fn establish_tls(
        &self,
        host: &str,
        port: u16,
        hello: &[u8],
    ) -> Result<(TcpStream, Vec<u8>), String> {
        let addrs = self.addresses(host, port);
        if addrs.is_empty() {
            return Err(format!("{host}: DNS çözülemedi"));
        }
        let first = self.best.load(Ordering::Relaxed) % Strategy::ALL.len();
        let order: Vec<Strategy> = (0..Strategy::ALL.len())
            .map(|i| Strategy::ALL[(first + i) % Strategy::ALL.len()])
            .collect();

        let mut last_error = String::from("no attempt");
        for (attempt, strategy) in order.into_iter().enumerate() {
            // First (learned) strategy gets more patience; fallbacks are fast.
            let probe_timeout = if attempt == 0 {
                Duration::from_secs(6)
            } else {
                Duration::from_secs(4)
            };
            let plan = build_plan(strategy, hello);
            let mut connected = false;
            for i in 0..addrs.len().min(3) {
                let target = addrs[(attempt + i) % addrs.len()];
                let mut stream = match TcpStream::connect_timeout(&target, Duration::from_secs(6))
                {
                    Ok(s) => s,
                    Err(e) => {
                        last_error = format!("connect {target}: {e}");
                        continue;
                    }
                };
                connected = true;
                if let Err(e) = send_plan(&mut stream, &plan) {
                    last_error = format!("{} send: {e}", strategy.name());
                    break;
                }
                match probe(&mut stream, probe_timeout) {
                    Ok(answer) => {
                        let _ = stream.set_read_timeout(None);
                        self.remember(strategy);
                        dev_log(&format!(
                            "[DESYNC] {host}:{port} via {target} OK strategy={}",
                            strategy.name()
                        ));
                        return Ok((stream, answer));
                    }
                    Err(e) => {
                        last_error = format!("{} probe: {e}", strategy.name());
                        dev_log(&format!(
                            "[DESYNC] {host}:{port} via {target} FAIL strategy={} ({e})",
                            strategy.name()
                        ));
                        break;
                    }
                }
            }
            if !connected {
                // TCP itself failed for every address; changing the payload
                // strategy cannot help.
                break;
            }
        }
        Err(format!("{host}:{port}: {last_error}"))
    }
}

/// Waits for the first server bytes. Success only when the server replied
/// with a TLS handshake record (ServerHello / HelloRetryRequest).
fn probe(stream: &mut TcpStream, timeout: Duration) -> Result<Vec<u8>, String> {
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; 16 * 1024];
    match stream.read(&mut buf) {
        Ok(0) => Err("bağlantı kapatıldı (DPI RST/FIN)".to_string()),
        Ok(n) if buf[0] == 0x16 => {
            buf.truncate(n);
            Ok(buf)
        }
        Ok(_) => Err(format!("TLS dışı/alert yanıt (0x{:02x})", buf[0])),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Err("zaman aşımı (DPI drop)".to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Minimal ClientHello with SNI "discord.com".
    fn sample_hello() -> Vec<u8> {
        let host = b"discord.com";
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[7u8; 32]);
        body.push(0); // session id
        body.extend_from_slice(&[0x00, 0x02, 0x13, 0x01]);
        body.extend_from_slice(&[0x01, 0x00]);
        let mut sni = vec![];
        sni.extend_from_slice(&((host.len() + 3) as u16).to_be_bytes());
        sni.push(0);
        sni.extend_from_slice(&(host.len() as u16).to_be_bytes());
        sni.extend_from_slice(host);
        let mut ext = vec![0x00, 0x00];
        ext.extend_from_slice(&(sni.len() as u16).to_be_bytes());
        ext.extend_from_slice(&sni);
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);
        let mut hs = vec![0x01, 0, 0, body.len() as u8];
        hs.extend_from_slice(&body);
        let mut rec = vec![0x16, 0x03, 0x01];
        rec.extend_from_slice(&(hs.len() as u16).to_be_bytes());
        rec.extend_from_slice(&hs);
        rec
    }

    /// Joins re-framed TLS records back into one handshake payload.
    fn unframe(buf: &[u8]) -> Vec<u8> {
        let mut p = 0;
        let mut out = Vec::new();
        while p + 5 <= buf.len() {
            let len = u16::from_be_bytes([buf[p + 3], buf[p + 4]]) as usize;
            out.extend_from_slice(&buf[p + 5..p + 5 + len]);
            p += 5 + len;
        }
        out
    }

    #[test]
    fn sni_is_found() {
        let hello = sample_hello();
        assert_eq!(extract_sni(&hello).as_deref(), Some("discord.com"));
    }

    #[test]
    fn tls_record_split_preserves_handshake() {
        let hello = sample_hello();
        let (start, len) = sni_span(&hello).unwrap();
        let (out, starts) = tls_record_split(&hello, &[start + len / 2]).unwrap();
        assert_eq!(starts.len(), 2);
        assert_eq!(out.len(), hello.len() + 5);
        assert_eq!(unframe(&out), hello[5..].to_vec());
        // SNI no longer appears contiguously
        assert!(!out.windows(11).any(|w| w == b"discord.com"));
    }

    #[test]
    fn every_plan_carries_the_same_handshake() {
        let hello = sample_hello();
        for s in Strategy::ALL {
            let plan = build_plan(s, &hello);
            assert_eq!(unframe(&plan.data), hello[5..].to_vec(), "{}", s.name());
            assert!(plan.cuts.iter().all(|c| *c > 0 && *c < plan.data.len()));
        }
    }

    #[test]
    fn dns_roundtrip() {
        let q = build_query(0x1234, "discord.com").unwrap();
        let mut r = q.clone();
        r[2] = 0x81;
        r[3] = 0x80;
        r[7] = 1; // ancount
        r.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 1, 0, 0, 4, 162, 159, 128, 233]);
        let (ips, ttl) = parse_response(0x1234, &r).unwrap();
        assert_eq!(ips, vec![Ipv4Addr::new(162, 159, 128, 233)]);
        assert_eq!(ttl, 256);
        // block-page answers are rejected
        let n = r.len();
        r[n - 4..].copy_from_slice(&[195, 175, 254, 2]);
        assert!(parse_response(0x1234, &r).is_none());
    }
}
