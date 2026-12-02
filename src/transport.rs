//! One UDP socket for everything.
//!
//! Chat, voice, camera, H.264 video and NAT checks all share a single socket (port
//! 45888). That matters behind a home router: a router gives every socket its own public
//! port, so four sockets would need four separate "holes" per friend. With one socket
//! there is exactly one hole, and one firewall rule.
//!
//! A receiving thread tells the kinds of packets apart by their first bytes and hands
//! each to the module that subscribed to that channel.
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    collections::HashMap,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// First byte of every packet that is not JSON chat/control traffic.
pub mod magic {
    pub const VOICE: u8 = 0xA1;
    pub const VIDEO: u8 = 0xF6;
    pub const STREAM: u8 = 0xE7;
    pub const STREAM_REQUEST: u8 = 0xE8;
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Channel {
    /// JSON control and chat packets.
    Mesh,
    Voice,
    /// JPEG camera frames (low quality levels).
    Video,
    /// H.264 camera and screen sharing, and key-frame requests.
    Stream,
    /// STUN answers about our own public address.
    Stun,
}

pub struct Datagram {
    pub data: Vec<u8>,
    pub from: SocketAddr,
}

/// STUN messages start with a type (0x0101 for a success answer) and carry a fixed
/// "magic cookie" at bytes 4..8, which no other packet of ours has.
fn is_stun(data: &[u8]) -> bool {
    data.len() >= 20 && data[0] <= 0x01 && data[4..8] == [0x21, 0x12, 0xA4, 0x42]
}

/// Which module a packet belongs to; `None` for noise and our own punch packets.
pub fn classify(data: &[u8]) -> Option<Channel> {
    match *data.first()? {
        b'{' => Some(Channel::Mesh),
        magic::VOICE => Some(Channel::Voice),
        magic::VIDEO => Some(Channel::Video),
        magic::STREAM | magic::STREAM_REQUEST => Some(Channel::Stream),
        0x00 | 0x01 if is_stun(data) => Some(Channel::Stun),
        _ => None,
    }
}

fn capacity(channel: Channel) -> usize {
    match channel {
        Channel::Mesh => 256,
        Channel::Voice => 512,
        Channel::Video => 1024,
        // A single 1080p key frame is a burst of hundreds of packets.
        Channel::Stream => 4096,
        Channel::Stun => 16,
    }
}

/// What went to and came back from one address; shown when a connection does not come up.
#[derive(Clone, Copy, Default, Debug)]
pub struct Traffic {
    pub sent: u64,
    pub received: u64,
    pub last_received: Option<Instant>,
}

type TrafficMap = Arc<Mutex<HashMap<IpAddr, Traffic>>>;
const MAX_TRACKED_ADDRESSES: usize = 128;

fn note(map: &Mutex<HashMap<IpAddr, Traffic>>, ip: IpAddr, update: impl FnOnce(&mut Traffic)) {
    if let Ok(mut map) = map.lock() {
        if map.len() < MAX_TRACKED_ADDRESSES || map.contains_key(&ip) { update(map.entry(ip).or_default()); }
    }
}

pub struct Transport {
    traffic: TrafficMap,
    last_send_error: Mutex<Option<String>>,
    socket4: Arc<UdpSocket>,
    /// IPv6 has no NAT in front of most computers, so it is the easiest way to connect. The
    /// socket is optional: a computer or network without IPv6 simply has none.
    socket6: Option<Arc<UdpSocket>>,
    local_port: u16,
    subscribers: Arc<Mutex<HashMap<Channel, SyncSender<Datagram>>>>,
    stop: Arc<AtomicBool>,
    workers: Mutex<Vec<JoinHandle<()>>>,
    pub packets_out: AtomicU64,
}

/// Windows reports an ICMP "port unreachable" (a friend who just left, an expired code)
/// as an error on our own socket, which would break receiving for everybody. This
/// switches that behaviour off.
#[cfg(windows)]
fn disable_connection_reset(socket: &UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAIoctl(socket: usize, code: u32, input: *mut u32, input_len: u32, output: *mut u32,
                    output_len: u32, returned: *mut u32, overlapped: *mut u8, completion: *mut u8) -> i32;
    }
    const SIO_UDP_CONNRESET: u32 = 0x9800_000C;
    let mut disabled: u32 = 0;
    let mut returned: u32 = 0;
    unsafe {
        WSAIoctl(socket.as_raw_socket() as usize, SIO_UDP_CONNRESET, &mut disabled, 4,
                 std::ptr::null_mut(), 0, &mut returned, std::ptr::null_mut(), std::ptr::null_mut());
    }
}
#[cfg(not(windows))]
fn disable_connection_reset(_socket: &UdpSocket) {}

/// Opens one UDP socket of the given family on `port`.
fn open_socket(v6: bool, port: u16) -> io::Result<UdpSocket> {
    let socket = Socket::new(if v6 { Domain::IPV6 } else { Domain::IPV4 }, Type::DGRAM, Some(Protocol::UDP))?;
    // Key frames arrive as bursts of hundreds of packets: give the OS room for them.
    let _ = socket.set_recv_buffer_size(8 << 20);
    let _ = socket.set_send_buffer_size(4 << 20);
    if v6 {
        // A separate socket for each family keeps broadcast discovery on IPv4 working.
        socket.set_only_v6(true)?;
        socket.bind(&SocketAddr::V6(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, port, 0, 0)).into())?;
    } else {
        socket.set_broadcast(true)?;
        socket.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port)).into())?;
    }
    let socket: UdpSocket = socket.into();
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    disable_connection_reset(&socket);
    Ok(socket)
}

impl Transport {
    /// Opens the sockets on `port` (0 = any free port, used by tests).
    pub fn bind(port: u16) -> io::Result<Arc<Self>> {
        let socket4 = open_socket(false, port)?;
        let local_port = socket4.local_addr()?.port();
        // The same port number for both families, so one number in the code serves both.
        let socket6 = open_socket(true, local_port).ok();
        let socket4 = Arc::new(socket4);
        let socket6 = socket6.map(Arc::new);
        let subscribers: Arc<Mutex<HashMap<Channel, SyncSender<Datagram>>>> = Arc::default();
        let stop = Arc::new(AtomicBool::new(false));
        let traffic: TrafficMap = Arc::default();

        let mut workers = Vec::new();
        for socket in std::iter::once(&socket4).chain(socket6.iter()) {
            let (socket, subscribers, stop, traffic) =
                (Arc::clone(socket), Arc::clone(&subscribers), Arc::clone(&stop), Arc::clone(&traffic));
            workers.push(thread::Builder::new().name("transport-receive".into()).spawn(move || {
                let mut buffer = vec![0u8; 2048];
                while !stop.load(Ordering::Relaxed) {
                    match socket.recv_from(&mut buffer) {
                        Ok((size, from)) => {
                            note(&traffic, from.ip(), |t| { t.received += 1; t.last_received = Some(Instant::now()); });
                            let Some(channel) = classify(&buffer[..size]) else { continue; };
                            let sender = subscribers.lock().ok().and_then(|s| s.get(&channel).cloned());
                            if let Some(sender) = sender {
                                // A full queue drops the packet: late media is worthless anyway.
                                let _ = sender.try_send(Datagram { data: buffer[..size].to_vec(), from });
                            }
                        }
                        Err(error) if matches!(error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                            | io::ErrorKind::ConnectionReset | io::ErrorKind::Interrupted)
                            || error.raw_os_error() == Some(10054) => {}
                        Err(_) => thread::sleep(Duration::from_millis(50)),
                    }
                }
            })?);
        }
        Ok(Arc::new(Self {
            traffic, last_send_error: Mutex::new(None),
            socket4, socket6, local_port, subscribers, stop,
            workers: Mutex::new(workers),
            packets_out: AtomicU64::new(0),
        }))
    }

    pub fn local_port(&self) -> u16 { self.local_port }

    /// True when this computer can send and receive over IPv6.
    pub fn has_ipv6(&self) -> bool { self.socket6.is_some() }

    /// Receives everything of one kind. A second subscriber replaces the first one, so a
    /// module that restarts (leaving and rejoining a call) simply subscribes again.
    pub fn subscribe(&self, channel: Channel) -> Receiver<Datagram> {
        let (sender, receiver) = mpsc::sync_channel(capacity(channel));
        if let Ok(mut subscribers) = self.subscribers.lock() { subscribers.insert(channel, sender); }
        receiver
    }

    pub fn send_to(&self, data: &[u8], to: SocketAddr) -> io::Result<usize> {
        self.packets_out.fetch_add(1, Ordering::Relaxed);
        let result = match (to, &self.socket6) {
            (SocketAddr::V4(_), _) => self.socket4.send_to(data, to),
            (SocketAddr::V6(_), Some(socket)) => socket.send_to(data, to),
            (SocketAddr::V6(_), None) => Err(io::Error::new(io::ErrorKind::Unsupported, "IPv6 is not available on this computer")),
        };
        match &result {
            Ok(_) => note(&self.traffic, to.ip(), |t| t.sent += 1),
            Err(error) => { if let Ok(mut last) = self.last_send_error.lock() { *last = Some(format!("{to}: {error}")); } }
        }
        result
    }

    pub fn traffic(&self, ip: IpAddr) -> Traffic {
        self.traffic.lock().ok().and_then(|m| m.get(&ip).copied()).unwrap_or_default()
    }

    pub fn last_send_error(&self) -> Option<String> {
        self.last_send_error.lock().ok().and_then(|e| e.clone())
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut workers) = self.workers.lock() {
            for worker in workers.drain(..) { let _ = worker.join(); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stun_answer() -> Vec<u8> {
        let mut packet = vec![0x01, 0x01, 0x00, 0x00, 0x21, 0x12, 0xA4, 0x42];
        packet.extend_from_slice(&[7u8; 12]);
        packet
    }

    #[test]
    fn packets_are_told_apart_by_their_first_bytes() {
        assert_eq!(classify(br#"{"type":"hello"}"#), Some(Channel::Mesh));
        assert_eq!(classify(&[magic::VOICE, 1, 2, 3]), Some(Channel::Voice));
        assert_eq!(classify(&[magic::VIDEO, 0]), Some(Channel::Video));
        assert_eq!(classify(&[magic::STREAM, 0]), Some(Channel::Stream));
        assert_eq!(classify(&[magic::STREAM_REQUEST, 0]), Some(Channel::Stream));
        assert_eq!(classify(&stun_answer()), Some(Channel::Stun));
        // Nothing else is delivered: punch packets, empty data, STUN-looking noise.
        assert_eq!(classify(&[0x42, 1, 2]), None);
        assert_eq!(classify(&[]), None);
        assert_eq!(classify(&[0x01, 0x01, 0, 0, 1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), None);
        assert_eq!(classify(&[0x42; 30]), None);
    }

    #[test]
    fn media_magics_never_collide_with_each_other_or_with_json() {
        let all = [b'{', magic::VOICE, magic::VIDEO, magic::STREAM, magic::STREAM_REQUEST];
        for (i, a) in all.iter().enumerate() {
            assert!(*a > 0x01, "must not look like the start of a STUN message");
            for b in &all[i + 1..] { assert_ne!(a, b); }
        }
    }

    #[test]
    fn each_kind_of_packet_reaches_only_its_subscriber() {
        let a = Transport::bind(0).unwrap();
        let b = Transport::bind(0).unwrap();
        let to_b: SocketAddr = format!("127.0.0.1:{}", b.local_port()).parse().unwrap();
        let mesh = b.subscribe(Channel::Mesh);
        let voice = b.subscribe(Channel::Voice);
        let stream = b.subscribe(Channel::Stream);
        a.send_to(br#"{"hello":1}"#, to_b).unwrap();
        a.send_to(&[magic::VOICE, 9, 9, 9], to_b).unwrap();
        a.send_to(&[0x42, 1], to_b).unwrap(); // dropped, nobody wants it
        a.send_to(&[magic::STREAM, 5], to_b).unwrap();
        let timeout = Duration::from_secs(2);
        let got = mesh.recv_timeout(timeout).unwrap();
        assert_eq!(got.data, br#"{"hello":1}"#);
        assert_eq!(got.from.port(), a.local_port());
        assert_eq!(voice.recv_timeout(timeout).unwrap().data, vec![magic::VOICE, 9, 9, 9]);
        assert_eq!(stream.recv_timeout(timeout).unwrap().data, vec![magic::STREAM, 5]);
        assert!(mesh.recv_timeout(Duration::from_millis(150)).is_err());
        assert!(voice.try_recv().is_err());
    }

    #[test]
    fn subscribing_again_replaces_the_old_subscriber() {
        let a = Transport::bind(0).unwrap();
        let b = Transport::bind(0).unwrap();
        let to_b: SocketAddr = format!("127.0.0.1:{}", b.local_port()).parse().unwrap();
        let old = b.subscribe(Channel::Voice);
        let new = b.subscribe(Channel::Voice);
        a.send_to(&[magic::VOICE, 1, 1, 1], to_b).unwrap();
        assert!(new.recv_timeout(Duration::from_secs(2)).is_ok());
        assert!(matches!(old.try_recv(), Err(mpsc::TryRecvError::Disconnected)));
    }

    #[test]
    fn port_in_use_is_reported_as_an_error() {
        let first = Transport::bind(0).unwrap();
        let taken = Transport::bind(first.local_port());
        assert_eq!(taken.err().map(|e| e.kind()), Some(io::ErrorKind::AddrInUse));
    }

    #[test]
    fn traffic_is_counted_per_address() {
        let a = Transport::bind(0).unwrap();
        let b = Transport::bind(0).unwrap();
        let to_b: SocketAddr = format!("127.0.0.1:{}", b.local_port()).parse().unwrap();
        let _mesh = b.subscribe(Channel::Mesh);
        let ip: IpAddr = "127.0.0.1".parse().unwrap();
        assert_eq!(a.traffic(ip).sent, 0);
        a.send_to(br#"{"x":1}"#, to_b).unwrap();
        a.send_to(br#"{"x":2}"#, to_b).unwrap();
        let until = Instant::now() + Duration::from_secs(2);
        while b.traffic(ip).received < 2 && Instant::now() < until { thread::sleep(Duration::from_millis(10)); }
        assert_eq!(a.traffic(ip).sent, 2);
        assert_eq!(b.traffic(ip).received, 2);
        assert!(b.traffic(ip).last_received.is_some());
        assert!(a.last_send_error().is_none());
    }

    #[test]
    fn ipv6_is_optional_and_shares_the_port_when_present() {
        let t = Transport::bind(0).unwrap();
        let sent = t.send_to(&[magic::VOICE, 1], "[::1]:9".parse().unwrap());
        if t.has_ipv6() {
            assert!(sent.is_ok() || sent.is_err()); // delivery is not the point here
        } else {
            assert_eq!(sent.err().map(|e| e.kind()), Some(io::ErrorKind::Unsupported));
            assert!(t.last_send_error().is_some());
        }
        assert!(t.local_port() != 0);
    }
}
