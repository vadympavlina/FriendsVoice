//! Connecting through home routers without a VPN.
//!
//! No server is involved. Each friend creates an invitation code that contains the
//! public address of their router (found with STUN) and sends it to the other friend by
//! any messenger. When both have imported each other's code, both computers start sending
//! packets to each other at the same time. Every router sees "outgoing traffic to that
//! address" first and therefore lets the answers in: this is "UDP hole punching".
//!
//! It works with most home routers. It cannot work when a router gives a new public port
//! for every destination (a "symmetric NAT", usual for mobile internet and some
//! providers); the app then says so plainly instead of failing silently.
use crate::policy::{is_private_ip, is_private_network, is_public_ip, is_public_unicast};
use crate::transport::{Channel, Transport};
use std::{
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket},
    time::{Duration, Instant},
};

// ── Invitation codes ───────────────────────────────────────────────────────

const CODE_PREFIX: &str = "FV";
const CODE_VERSION: u8 = 2;
const MAX_ENDPOINTS: usize = 8;
const MAX_NAME_BYTES: usize = 16;
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InviteCode {
    pub id: u64,
    pub name: String,
    pub endpoints: Vec<SocketAddr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodeError {
    /// Not a Friends Voice code or damaged while copying.
    Damaged,
    /// A code from a different version of the format.
    UnknownVersion,
    /// A well-formed code that contains no usable address.
    NoAddress,
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn base32_encode(data: &[u8]) -> String {
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in data {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            out.push(ALPHABET[((buffer >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 { out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char); }
    out
}

fn base32_decode(text: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for c in text.chars() {
        let value = ALPHABET.iter().position(|a| *a as char == c)? as u32;
        buffer = (buffer << 5) | value;
        bits += 5;
        if bits >= 8 {
            out.push(((buffer >> (bits - 8)) & 0xFF) as u8);
            bits -= 8;
        }
    }
    Some(out)
}

/// Keeps a short, printable nickname inside the code.
fn short_name(name: &str) -> String {
    let mut result = String::new();
    for c in name.trim().chars().filter(|c| !c.is_control()) {
        if result.len() + c.len_utf8() > MAX_NAME_BYTES { break; }
        result.push(c);
    }
    result
}

impl InviteCode {
    pub fn encode(&self) -> String {
        let endpoints: Vec<SocketAddr> = self.endpoints.iter().copied().take(MAX_ENDPOINTS).collect();
        let name = short_name(&self.name);
        let mut bytes = vec![CODE_VERSION];
        bytes.extend_from_slice(&self.id.to_be_bytes());
        bytes.push(endpoints.len() as u8);
        for endpoint in &endpoints {
            match endpoint.ip() {
                IpAddr::V4(ip) => { bytes.push(4); bytes.extend_from_slice(&ip.octets()); }
                IpAddr::V6(ip) => { bytes.push(6); bytes.extend_from_slice(&ip.octets()); }
            }
            bytes.extend_from_slice(&endpoint.port().to_be_bytes());
        }
        bytes.push(name.len() as u8);
        bytes.extend_from_slice(name.as_bytes());
        let crc = crc32(&bytes);
        bytes.extend_from_slice(&crc.to_be_bytes());
        let text = base32_encode(&bytes);
        let groups: Vec<&str> = text.as_bytes().chunks(5).map(|c| std::str::from_utf8(c).unwrap_or("")).collect();
        format!("{CODE_PREFIX}-{}", groups.join("-"))
    }

    /// Accepts the code with or without dashes, spaces, line breaks and in any case.
    pub fn decode(text: &str) -> Result<Self, CodeError> {
        let cleaned: String = text.chars().filter(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_uppercase();
        let body = cleaned.strip_prefix(CODE_PREFIX).ok_or(CodeError::Damaged)?;
        let bytes = base32_decode(body).ok_or(CodeError::Damaged)?;
        if bytes.len() < 1 + 8 + 1 + 1 + 4 { return Err(CodeError::Damaged); }
        let (payload, crc) = bytes.split_at(bytes.len() - 4);
        // Base32 pads the last symbol with zero bits; extra trailing bytes would break the
        // checksum position, so the checksum also protects against truncated codes.
        let crc_ok = crc.len() == 4 && crc32(payload).to_be_bytes() == crc;
        if !crc_ok { return Err(CodeError::Damaged); }
        if payload[0] != CODE_VERSION { return Err(CodeError::UnknownVersion); }
        let id = u64::from_be_bytes(payload[1..9].try_into().map_err(|_| CodeError::Damaged)?);
        let count = payload[9] as usize;
        let mut at = 10;
        if count > MAX_ENDPOINTS { return Err(CodeError::Damaged); }
        let mut endpoints = Vec::new();
        for _ in 0..count {
            let family = *payload.get(at).ok_or(CodeError::Damaged)?;
            let size = match family { 4 => 4, 6 => 16, _ => return Err(CodeError::Damaged) };
            let raw = payload.get(at + 1..at + 1 + size + 2).ok_or(CodeError::Damaged)?;
            at += 1 + size + 2;
            let ip = if family == 4 {
                IpAddr::V4(Ipv4Addr::new(raw[0], raw[1], raw[2], raw[3]))
            } else {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&raw[..16]);
                IpAddr::V6(Ipv6Addr::from(octets))
            };
            let port = u16::from_be_bytes([raw[size], raw[size + 1]]);
            if port != 0 && (is_public_ip(ip) || is_private_ip(ip)) && !ip.is_loopback() {
                endpoints.push(SocketAddr::new(ip, port));
            }
        }
        if payload.len() < at + 1 { return Err(CodeError::Damaged); }
        let name_len = payload[at] as usize;
        at += 1;
        if name_len > MAX_NAME_BYTES || payload.len() != at + name_len { return Err(CodeError::Damaged); }
        let name = String::from_utf8(payload[at..].to_vec()).map_err(|_| CodeError::Damaged)?;
        if endpoints.is_empty() { return Err(CodeError::NoAddress); }
        Ok(Self { id, name, endpoints })
    }
}

// ── STUN: what is my public address? ───────────────────────────────────────

const STUN_COOKIE: [u8; 4] = [0x21, 0x12, 0xA4, 0x42];
const STUN_SERVERS: [&str; 3] = ["stun.l.google.com:19302", "stun.cloudflare.com:3478", "stun1.l.google.com:19302"];

fn stun_request(transaction: &[u8; 12]) -> [u8; 20] {
    let mut packet = [0u8; 20];
    packet[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // Binding request
    packet[4..8].copy_from_slice(&STUN_COOKIE);
    packet[8..20].copy_from_slice(transaction);
    packet
}

/// Reads the address a STUN server saw us at, if the answer belongs to `transaction`.
fn parse_stun_answer(data: &[u8], transaction: &[u8; 12]) -> Option<SocketAddr> {
    if data.len() < 20 || data[0..2] != [0x01, 0x01] || data[4..8] != STUN_COOKIE || data[8..20] != transaction[..] {
        return None;
    }
    let length = u16::from_be_bytes([data[2], data[3]]) as usize;
    let body = data.get(20..20 + length)?;
    let mut at = 0;
    let mut plain = None;
    while at + 4 <= body.len() {
        let kind = u16::from_be_bytes([body[at], body[at + 1]]);
        let size = u16::from_be_bytes([body[at + 2], body[at + 3]]) as usize;
        let value = body.get(at + 4..at + 4 + size)?;
        if (kind == 0x0020 || kind == 0x0001) && size >= 8 && value[1] == 0x01 {
            let mut port = u16::from_be_bytes([value[2], value[3]]);
            let mut ip = [value[4], value[5], value[6], value[7]];
            if kind == 0x0020 {
                port ^= 0x2112;
                for (byte, key) in ip.iter_mut().zip(STUN_COOKIE) { *byte ^= key; }
                return Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port));
            }
            plain = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port));
        }
        at += 4 + size.div_ceil(4) * 4;
    }
    plain
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum NatKind {
    #[default]
    Unknown,
    /// The router keeps one public port for our socket: direct connections are possible.
    Friendly,
    /// The public port changes with every destination: hole punching will not work.
    Symmetric,
    /// STUN servers could not be reached at all.
    Offline,
}

#[derive(Clone, Debug, Default)]
pub struct NetworkReport {
    /// Our public address as seen from the internet.
    pub public: Option<SocketAddr>,
    pub kind: NatKind,
    /// An address reached through a port forwarded with UPnP, if the router allowed it.
    pub forwarded: Option<SocketAddr>,
    /// Our public IPv6 address, if this computer has one. There is no NAT to get through.
    pub ipv6: Option<Ipv6Addr>,
    pub upnp_note: String,
}

/// Asks several STUN servers from the shared socket and compares the answers.
fn probe_stun(transport: &Transport) -> (Option<SocketAddr>, NatKind) {
    let answers = transport.subscribe(Channel::Stun);
    let mut seen: Vec<SocketAddr> = Vec::new();
    let mut transactions = Vec::new();
    for server in STUN_SERVERS {
        let Some(address) = server.to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4())) else { continue; };
        let mut transaction = [0u8; 12];
        for byte in &mut transaction { *byte = rand::random(); }
        transactions.push(transaction);
        let _ = transport.send_to(&stun_request(&transaction), address);
    }
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline && seen.len() < transactions.len() {
        let Ok(datagram) = answers.recv_timeout(Duration::from_millis(200)) else { continue; };
        if let Some(found) = transactions.iter().find_map(|t| parse_stun_answer(&datagram.data, t)) {
            seen.push(found);
        }
    }
    classify_answers(&seen)
}

fn classify_answers(seen: &[SocketAddr]) -> (Option<SocketAddr>, NatKind) {
    let Some(first) = seen.first().copied() else { return (None, NatKind::Offline); };
    if seen.len() < 2 { return (Some(first), NatKind::Unknown); }
    if seen.iter().all(|a| *a == first) { (Some(first), NatKind::Friendly) } else { (Some(first), NatKind::Symmetric) }
}

// ── UPnP: ask the router to open the port ──────────────────────────────────

fn split_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host.to_string(), port.parse().ok()?),
        None => (authority.to_string(), 80),
    };
    Some((host, port, path))
}

fn header_value(response: &str, name: &str) -> Option<String> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.trim().eq_ignore_ascii_case(name).then(|| value.trim().to_string())
    })
}

fn tag_value<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let start = xml.find(&format!("<{tag}>"))? + tag.len() + 2;
    let end = xml[start..].find(&format!("</{tag}>"))? + start;
    Some(xml[start..end].trim())
}

/// Finds the control URL of the router's "WAN connection" service in its description.
fn control_path(description: &str) -> Option<(String, String)> {
    for service in ["WANIPConnection:1", "WANIPConnection:2", "WANPPPConnection:1"] {
        let marker = format!("urn:schemas-upnp-org:service:{service}");
        if let Some(at) = description.find(&marker) {
            let tail = &description[at..];
            if let Some(path) = tag_value(tail, "controlURL") { return Some((marker, path.to_string())); }
        }
    }
    None
}

fn soap_body(service: &str, action: &str, arguments: &[(&str, String)]) -> String {
    let inner: String = arguments.iter().map(|(k, v)| format!("<{k}>{v}</{k}>")).collect();
    format!(
        "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
         s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body>\
         <u:{action} xmlns:u=\"{service}\">{inner}</u:{action}></s:Body></s:Envelope>")
}

fn http(method: &str, host: &str, port: u16, path: &str, extra: &str, body: &str) -> Option<String> {
    let address = (host, port).to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_millis(1500)).ok()?;
    stream.set_read_timeout(Some(Duration::from_millis(2500))).ok()?;
    stream.set_write_timeout(Some(Duration::from_millis(1500))).ok()?;
    let request = format!("{method} {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n{extra}Content-Length: {}\r\n\r\n{body}", body.len());
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = Vec::new();
    let _ = stream.read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response).into_owned();
    let ok = text.starts_with("HTTP/1.1 2") || text.starts_with("HTTP/1.0 2");
    ok.then_some(text)
}

fn find_gateway() -> Option<String> {
    let socket = UdpSocket::bind(("0.0.0.0", 0)).ok()?;
    socket.set_read_timeout(Some(Duration::from_millis(1200))).ok()?;
    let search = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\n\
                  ST: urn:schemas-upnp-org:device:InternetGatewayDevice:1\r\n\r\n";
    socket.send_to(search.as_bytes(), "239.255.255.250:1900").ok()?;
    let mut buffer = [0u8; 2048];
    let (size, _) = socket.recv_from(&mut buffer).ok()?;
    header_value(&String::from_utf8_lossy(&buffer[..size]), "location")
}

/// Asks the router to forward `port` to this computer. Returns the router's public IP.
fn forward_port(port: u16) -> Result<Ipv4Addr, String> {
    let location = find_gateway().ok_or("the router does not answer UPnP")?;
    let (host, http_port, path) = split_url(&location).ok_or("unexpected router address")?;
    let description = http("GET", &host, http_port, &path, "", "").ok_or("could not read the router description")?;
    let (service, control) = control_path(&description).ok_or("the router has no port forwarding service")?;
    let local = {
        let probe = UdpSocket::bind(("0.0.0.0", 0)).map_err(|e| e.to_string())?;
        probe.connect((host.as_str(), http_port)).map_err(|e| e.to_string())?;
        match probe.local_addr().map_err(|e| e.to_string())?.ip() {
            IpAddr::V4(ip) => ip,
            _ => return Err("no IPv4 address".into()),
        }
    };
    let control = if control.starts_with('/') { control } else { format!("/{control}") };
    let call = |action: &str, arguments: &[(&str, String)]| {
        let extra = format!("Content-Type: text/xml; charset=\"utf-8\"\r\nSOAPAction: \"{service}#{action}\"\r\n");
        http("POST", &host, http_port, &control, &extra, &soap_body(&service, action, arguments))
    };
    call("AddPortMapping", &[
        ("NewRemoteHost", String::new()),
        ("NewExternalPort", port.to_string()),
        ("NewProtocol", "UDP".into()),
        ("NewInternalPort", port.to_string()),
        ("NewInternalClient", local.to_string()),
        ("NewEnabled", "1".into()),
        ("NewPortMappingDescription", "Friends Voice".into()),
        ("NewLeaseDuration", "0".into()),
    ]).ok_or("the router refused to open the port")?;
    let answer = call("GetExternalIPAddress", &[]).ok_or("the router did not report its address")?;
    tag_value(&answer, "NewExternalIPAddress").and_then(|ip| ip.parse().ok()).ok_or_else(|| "no public address".to_string())
}

/// Keeps the router's mapping for our port alive and fresh: without traffic a router forgets
/// it after ~30 s, and the next one may get a different public port.
pub fn keep_mapping_alive(transport: &Transport) {
    let mut transaction = [0u8; 12];
    for byte in &mut transaction { *byte = rand::random(); }
    if let Some(address) = STUN_SERVERS[0].to_socket_addrs().ok().and_then(|mut a| a.find(|a| a.is_ipv4())) {
        let _ = transport.send_to(&stun_request(&transaction), address);
    }
}

/// The IPv6 address this computer uses towards the internet, if it has a public one.
/// Connecting a UDP socket sends nothing: it only makes the system choose the source address.
fn public_ipv6() -> Option<Ipv6Addr> {
    let socket = UdpSocket::bind("[::]:0").ok()?;
    socket.connect("[2001:4860:4860::8888]:53").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V6(ip) if is_public_ip(IpAddr::V6(ip)) => Some(ip),
        _ => None,
    }
}

/// Everything we can learn about our connection to the internet. Takes a few seconds.
pub fn inspect(transport: &Transport) -> NetworkReport {
    let (public, kind) = probe_stun(transport);
    let mut report = NetworkReport { public, kind, ipv6: transport.has_ipv6().then(public_ipv6).flatten(), ..Default::default() };
    let port = transport.local_port();
    match forward_port(port) {
        Ok(ip) => {
            let address = SocketAddr::new(IpAddr::V4(ip), port);
            if is_public_unicast(ip) { report.forwarded = Some(address); }
            report.upnp_note = format!("UPnP ok: {address}");
        }
        Err(reason) => report.upnp_note = reason,
    }
    report
}

/// Builds our invitation code from what `inspect` found plus our local addresses.
pub fn make_code(id: u64, name: &str, report: &NetworkReport, local_ips: &[Ipv4Addr], port: u16) -> InviteCode {
    let mut endpoints: Vec<SocketAddr> = Vec::new();
    // IPv6 first: no router in the way, so it is the most reliable address we have.
    if let Some(ip) = report.ipv6 { endpoints.push(SocketAddr::new(IpAddr::V6(ip), port)); }
    // A forwarded port is stable and reachable even through strict routers: best first.
    if let Some(a) = report.forwarded { endpoints.push(a); }
    if report.kind != NatKind::Symmetric || endpoints.is_empty() {
        if let Some(a) = report.public { if !endpoints.contains(&a) { endpoints.push(a); } }
    }
    // Friends in the same home network (or the same VPN) connect directly.
    for ip in local_ips.iter().filter(|ip| is_private_network(**ip) && !ip.is_loopback()).take(3) {
        endpoints.push(SocketAddr::new(IpAddr::V4(*ip), port));
    }
    InviteCode { id, name: name.to_string(), endpoints }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> InviteCode {
        InviteCode {
            id: 0x0123_4567_89AB_CDEF,
            name: "Вадим".into(),
            endpoints: vec!["[2a00:1450:4001::5]:45888".parse().unwrap(), "93.184.216.34:51234".parse().unwrap(), "192.168.0.12:45888".parse().unwrap()],
        }
    }

    #[test]
    fn a_code_survives_the_round_trip_and_sloppy_copying() {
        let code = sample();
        let text = code.encode();
        assert!(text.starts_with("FV-"));
        assert_eq!(InviteCode::decode(&text).unwrap(), code);
        let sloppy = format!("  {}\n", text.to_lowercase().replace('-', " "));
        assert_eq!(InviteCode::decode(&sloppy).unwrap(), code);
        assert_eq!(InviteCode::decode(&format!("Join me: {text} thanks")), Err(CodeError::Damaged),
            "extra words are not silently accepted");
    }

    #[test]
    fn damaged_codes_are_rejected_not_guessed() {
        let text = sample().encode();
        let mut chars: Vec<char> = text.chars().collect();
        let at = chars.len() / 2;
        chars[at] = if chars[at] == 'A' { 'B' } else { 'A' };
        let broken: String = chars.into_iter().collect();
        assert_eq!(InviteCode::decode(&broken), Err(CodeError::Damaged));
        assert_eq!(InviteCode::decode(&text[..text.len() - 6]), Err(CodeError::Damaged));
        assert_eq!(InviteCode::decode(""), Err(CodeError::Damaged));
        assert_eq!(InviteCode::decode("hello world"), Err(CodeError::Damaged));
    }

    #[test]
    fn unusable_addresses_never_come_out_of_a_code() {
        let code = InviteCode { id: 1, name: "x".into(), endpoints: vec!["127.0.0.1:1000".parse().unwrap()] };
        assert_eq!(InviteCode::decode(&code.encode()), Err(CodeError::NoAddress));
        let mixed = InviteCode { id: 1, name: "x".into(), endpoints: vec![
            "0.0.0.0:1000".parse().unwrap(), "224.0.0.1:1000".parse().unwrap(), "8.8.4.4:0".parse().unwrap(),
            "8.8.4.4:5000".parse().unwrap()] };
        assert_eq!(InviteCode::decode(&mixed.encode()).unwrap().endpoints, vec!["8.8.4.4:5000".parse().unwrap()]);
    }

    #[test]
    fn long_names_are_cut_on_a_character_boundary() {
        let code = InviteCode { id: 5, name: "Дуже-дуже-довге-ім'я-користувача".into(), endpoints: sample().endpoints };
        let decoded = InviteCode::decode(&code.encode()).unwrap();
        assert!(decoded.name.len() <= MAX_NAME_BYTES && !decoded.name.is_empty());
        assert!(code.name.starts_with(&decoded.name));
    }

    #[test]
    fn ipv6_addresses_are_kept_and_unusable_ones_dropped() {
        let code = InviteCode { id: 3, name: "v6".into(), endpoints: vec![
            "[fe80::1]:45888".parse().unwrap(), "[::1]:45888".parse().unwrap(), "[ff02::1]:45888".parse().unwrap(),
            "[2a00:1450:4001::5]:45888".parse().unwrap()] };
        assert_eq!(InviteCode::decode(&code.encode()).unwrap().endpoints, vec!["[2a00:1450:4001::5]:45888".parse().unwrap()]);
    }

    #[test]
    fn a_public_ipv6_address_comes_first_in_my_code() {
        let v6: Ipv6Addr = "2a00:1450:4001::7".parse().unwrap();
        let report = NetworkReport { public: Some("93.184.216.34:5000".parse().unwrap()), kind: NatKind::Friendly, ipv6: Some(v6), ..Default::default() };
        let code = make_code(1, "me", &report, &[], 45888);
        assert_eq!(code.endpoints[0], SocketAddr::new(IpAddr::V6(v6), 45888));
        assert_eq!(code.endpoints.len(), 2);
        assert_eq!(InviteCode::decode(&code.encode()).unwrap().endpoints, code.endpoints);
    }

    #[test]
    fn crc_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    fn stun_answer(transaction: &[u8; 12], address: SocketAddrV4Like) -> Vec<u8> {
        let (ip, port) = address;
        let mut value = vec![0, 1];
        value.extend_from_slice(&(port ^ 0x2112).to_be_bytes());
        for (byte, key) in ip.octets().iter().zip(STUN_COOKIE) { value.push(byte ^ key); }
        let mut packet = vec![0x01, 0x01];
        packet.extend_from_slice(&((4 + value.len()) as u16).to_be_bytes());
        packet.extend_from_slice(&STUN_COOKIE);
        packet.extend_from_slice(transaction);
        packet.extend_from_slice(&[0x00, 0x20, 0x00, value.len() as u8]);
        packet.extend_from_slice(&value);
        packet
    }
    type SocketAddrV4Like = (Ipv4Addr, u16);

    #[test]
    fn stun_answers_are_decoded_and_matched_to_their_request() {
        let transaction = [9u8; 12];
        let request = stun_request(&transaction);
        assert_eq!(&request[4..8], &STUN_COOKIE);
        assert_eq!(crate::transport::classify(&stun_answer(&transaction, (Ipv4Addr::new(1, 2, 3, 4), 1))), Some(Channel::Stun));
        let answer = stun_answer(&transaction, (Ipv4Addr::new(93, 184, 216, 34), 51234));
        assert_eq!(parse_stun_answer(&answer, &transaction), Some("93.184.216.34:51234".parse().unwrap()));
        assert_eq!(parse_stun_answer(&answer, &[8u8; 12]), None, "another transaction");
        assert_eq!(parse_stun_answer(&answer[..24], &transaction), None);
        assert_eq!(parse_stun_answer(&[], &transaction), None);
    }

    #[test]
    fn a_changing_public_port_means_symmetric_nat() {
        let a: SocketAddr = "93.184.216.34:5000".parse().unwrap();
        let b: SocketAddr = "93.184.216.34:5001".parse().unwrap();
        assert_eq!(classify_answers(&[a, a, a]), (Some(a), NatKind::Friendly));
        assert_eq!(classify_answers(&[a, b]), (Some(a), NatKind::Symmetric));
        assert_eq!(classify_answers(&[a]), (Some(a), NatKind::Unknown));
        assert_eq!(classify_answers(&[]), (None, NatKind::Offline));
    }

    #[test]
    fn upnp_description_and_urls_are_parsed() {
        assert_eq!(split_url("http://192.168.0.1:49152/rootDesc.xml"), Some(("192.168.0.1".into(), 49152, "/rootDesc.xml".into())));
        assert_eq!(split_url("http://router/"), Some(("router".into(), 80, "/".into())));
        assert_eq!(split_url("https://x/"), None);
        let response = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=120\r\nLocation: http://192.168.0.1:5000/desc.xml\r\n\r\n";
        assert_eq!(header_value(response, "location").as_deref(), Some("http://192.168.0.1:5000/desc.xml"));
        let xml = "<service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
                   <controlURL>/ctl/IPConn</controlURL></service>";
        let (service, path) = control_path(xml).unwrap();
        assert_eq!((service.as_str(), path.as_str()), ("urn:schemas-upnp-org:service:WANIPConnection:1", "/ctl/IPConn"));
        assert!(control_path("<root/>").is_none());
        let body = soap_body(&service, "GetExternalIPAddress", &[]);
        assert!(body.contains("<u:GetExternalIPAddress") && body.contains(&service));
    }

    #[test]
    fn my_code_lists_the_best_addresses_first() {
        let public: SocketAddr = "93.184.216.34:51234".parse().unwrap();
        let forwarded: SocketAddr = "93.184.216.34:45888".parse().unwrap();
        let locals = [Ipv4Addr::new(192, 168, 0, 5), Ipv4Addr::new(26, 1, 2, 3), Ipv4Addr::new(8, 8, 8, 8)];
        let friendly = NetworkReport { public: Some(public), kind: NatKind::Friendly, forwarded: Some(forwarded), ipv6: None, upnp_note: String::new() };
        let code = make_code(7, "me", &friendly, &locals, 45888);
        assert_eq!(code.endpoints[0], forwarded);
        assert!(code.endpoints.contains(&public) && code.endpoints.contains(&"192.168.0.5:45888".parse().unwrap()));
        assert!(!code.endpoints.iter().any(|a| a.ip() == IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))), "public LAN-looking addresses are not added blindly");
        let symmetric = NetworkReport { public: Some(public), kind: NatKind::Symmetric, ..Default::default() };
        assert_eq!(make_code(7, "me", &symmetric, &[], 45888).endpoints, vec![public]);
    }
}
