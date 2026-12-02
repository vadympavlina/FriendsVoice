use crate::i18n::trf;
use crate::policy::AddressPolicy;
use crate::protocol::{MeshPacket, CONTROL_PORT, MAX_NODES, PROTOCOL_VERSION};
use crate::transport::{Channel, Datagram, Transport};
use get_if_addrs::{get_if_addrs, IfAddr};
use rand::random;
use std::{
    collections::{HashMap, HashSet},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{atomic::{AtomicBool, Ordering}, mpsc::{self, Receiver, RecvTimeoutError, Sender}, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(9);
const HELLO_INTERVAL: Duration = Duration::from_secs(2);
/// For this long after a code is imported, Hello goes out every `PUNCH_INTERVAL`.
const PUNCH_BURST: Duration = Duration::from_secs(25);
const PUNCH_INTERVAL: Duration = Duration::from_millis(400);
const GOSSIP_INTERVAL: Duration = Duration::from_secs(3);
const POLL_TIME: Duration = Duration::from_millis(120);
const MAX_CONTROL_BYTES: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerView {
    pub id: u64,
    pub name: String,
    pub address: SocketAddr,
    pub voice: bool,
    pub protocol: u16,
}

#[derive(Debug)]
pub enum MeshEvent {
    Peers(Vec<PeerView>),
    Chat { name: String, text: String },
    Notice(String),
}

enum Command {
    Chat(String),
    AddPeer(SocketAddr),
    Voice(bool),
    Rename(String),
    Stop,
}

#[derive(Debug)]
struct ActivePeer {
    view: PeerView,
    last_seen: Instant,
}

struct PendingChat {
    to: SocketAddr,
    bytes: Vec<u8>,
    last_sent: Instant,
    retries: u8,
}

pub struct Mesh {
    pub id: u64,
    pub local_ips: Vec<Ipv4Addr>,
    commands: Sender<Command>,
    pub events: Receiver<MeshEvent>,
    /// Friends who are in the voice channel: where voice, camera and screen go.
    pub voice_targets: Arc<Mutex<Vec<SocketAddr>>>,
    /// The one UDP socket shared with voice, camera and screen sharing.
    pub transport: Arc<Transport>,
    /// Who may send us packets (private networks and friends from imported codes).
    pub policy: Arc<AddressPolicy>,
    stopped: Arc<AtomicBool>,
}

impl Drop for Mesh {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        let _ = self.commands.send(Command::Stop);
    }
}

/// Private IPv4 addresses of this computer and where to broadcast on each of those networks,
/// so friends on the same Wi-Fi or cable network are found without exchanging codes.
pub fn lan_interfaces() -> (Vec<Ipv4Addr>, Vec<SocketAddr>) {
    let mut addresses = Vec::new();
    let mut broadcasts = Vec::new();
    if let Ok(interfaces) = get_if_addrs() {
        for interface in interfaces {
            if let IfAddr::V4(v4) = interface.addr {
                if v4.ip.is_loopback() || !crate::policy::is_private_network(v4.ip) { continue; }
                addresses.push(v4.ip);
                let broadcast = v4.broadcast.unwrap_or_else(|| {
                    let ip = u32::from(v4.ip);
                    let mask = u32::from(v4.netmask);
                    Ipv4Addr::from(ip | !mask)
                });
                broadcasts.push(SocketAddr::V4(SocketAddrV4::new(broadcast, CONTROL_PORT)));
            }
        }
    }
    addresses.sort_unstable();
    addresses.dedup();
    broadcasts.sort_unstable();
    broadcasts.dedup();
    (addresses, broadcasts)
}

fn serialize(packet: &MeshPacket) -> Option<Vec<u8>> {
    let bytes = serde_json::to_vec(packet).ok()?;
    (bytes.len() <= MAX_CONTROL_BYTES).then_some(bytes)
}

/// A friend can answer from several addresses at once (a public one, one on the same
/// network, an IPv6 one). Voice and video must go to only one of them, so a Hello from a
/// second address of a friend we already hear from is not added as another person.
/// If the first address goes silent it expires and the other one takes over.
fn is_duplicate_address(peers: &HashMap<SocketAddr, ActivePeer>, id: u64, source: SocketAddr, now: Instant) -> bool {
    !peers.contains_key(&source) && peers.iter().any(|(address, peer)| {
        *address != source && peer.view.id == id && now.duration_since(peer.last_seen) < IDLE_TIMEOUT
    })
}

fn send(transport: &Transport, policy: &AddressPolicy, packet: &MeshPacket, address: SocketAddr) {
    if !policy.allowed(address) { return; }
    if let Some(bytes) = serialize(packet) {
        let _ = transport.send_to(&bytes, address);
    }
}

fn refresh(
    peers: &HashMap<SocketAddr, ActivePeer>,
    events: &Sender<MeshEvent>,
    voice_targets: &Arc<Mutex<Vec<SocketAddr>>>,
) {
    let mut list = peers.values().map(|p| p.view.clone()).collect::<Vec<_>>();
    list.sort_by_key(|p| p.name.to_lowercase());
    // Only peers who have explicitly joined voice are valid UDP audio endpoints.
    // Sending packets to users not listening on AUDIO_PORT can trigger Windows
    // WSAECONNRESET (ICMP Port Unreachable) and cut off receive audio.
    let mut addresses = list.iter().filter(|p| p.voice && p.protocol == PROTOCOL_VERSION)
        .map(|p| p.address).collect::<Vec<_>>();
    addresses.sort_unstable();
    addresses.dedup();
    if let Ok(mut shared) = voice_targets.lock() { *shared = addresses; }
    let _ = events.send(MeshEvent::Peers(list));
}

/// Text from the network is untrusted: control characters (escape codes, carriage
/// returns, tabs) are removed so they cannot disturb the layout.
pub fn clean_chat_text(text: &str) -> String {
    text.chars()
        .map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control() || *c == '\n')
        .collect::<String>()
        .trim()
        .to_string()
}

/// Names must be short, non-empty and free of control characters.
pub fn is_valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 24 && !name.chars().any(char::is_control)
}

/// A friendly reason why a UDP port could not be opened. The usual cause is a second
/// copy of the app that is already running.
fn port_error(port: u16, error: &std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::AddrInUse {
        trf("Port {port} is already in use. Is another copy of Friends Voice running?", &[("port", &port)])
    } else {
        trf("Could not open UDP port {port}: {error}", &[("port", &port), ("error", error)])
    }
}

impl Mesh {
    pub fn start(name: String) -> Result<Self, String> {
        Self::start_on(name, vec![], CONTROL_PORT, true)
    }

    /// Custom ports make it possible to test multiple independent nodes on one PC.
    pub fn start_on(name: String, saved: Vec<SocketAddr>, port: u16, broadcast: bool) -> Result<Self, String> {
        Self::start_with_policy(name, saved, port, broadcast, AddressPolicy::default())
    }

    fn start_with_policy(name: String, saved: Vec<SocketAddr>, port: u16, broadcast: bool, policy: AddressPolicy) -> Result<Self, String> {
        let transport = Transport::bind(port).map_err(|e| port_error(port, &e))?;
        let mesh_rx = transport.subscribe(Channel::Mesh);
        let policy = Arc::new(policy);
        let (ips, mut broadcast_targets) = lan_interfaces();
        if !broadcast { broadcast_targets.clear(); }
        let id = random::<u64>().max(1);
        let (tx, rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let targets = Arc::new(Mutex::new(Vec::new()));
        let targets_thread = Arc::clone(&targets);
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stopped);
        let (transport_thread, policy_thread) = (Arc::clone(&transport), Arc::clone(&policy));
        thread::spawn(move || {
            let (transport, policy) = (transport_thread, policy_thread);
            let mut peers: HashMap<SocketAddr, ActivePeer> = HashMap::new();
            let mut seeds: HashSet<SocketAddr> = saved.into_iter()
                .filter(|a| policy.allowed(*a)).collect();
            let mut nickname = name;
            let mut in_voice = false;
            let mut last_hello = Instant::now() - HELLO_INTERVAL;
            let mut last_gossip = Instant::now();
            // Right after a code is imported, packets go out several times a second: the two
            // routers open only if both sides send at about the same moment.
            let mut punch_until = Instant::now();
            let mut next_seq = 1u64;
            let mut pending: HashMap<(SocketAddr, u64), PendingChat> = HashMap::new();
            let mut chat_seen: HashSet<(u64,u64)> = HashSet::new();
            while !worker_stop.load(Ordering::Relaxed) {
                // Process all UI commands without blocking the UDP receiver.
                let mut flush_hello = false;
                while let Ok(command) = rx.try_recv() {
                    match command {
                        Command::Stop => { worker_stop.store(true, Ordering::Relaxed); break; }
                        Command::Rename(new_name) => { nickname = new_name; flush_hello = true; }
                        Command::Voice(joined) => { in_voice = joined; flush_hello = true; }
                        Command::AddPeer(address) => {
                            if policy.allowed(address) {
                                punch_until = Instant::now() + PUNCH_BURST;
                                seeds.insert(address);
                                send(&transport, &policy, &MeshPacket::Hello { id, name: nickname.clone(), voice: in_voice, protocol: PROTOCOL_VERSION }, address);
                                let _ = event_tx.send(MeshEvent::Notice(trf("Invitation sent to {address}", &[("address", &address.ip())])));
                            }
                        }
                        Command::Chat(text) => {
                            let text = clean_chat_text(&text);
                            if text.is_empty() || text.chars().count() > 1000 { continue; }
                            let packet = MeshPacket::Chat { id, seq: next_seq, name: nickname.clone(), text: text.clone() };
                            if let Some(bytes) = serialize(&packet) {
                                for address in peers.keys().copied() {
                                    let _ = transport.send_to(&bytes, address);
                                    pending.insert((address, next_seq), PendingChat {
                                        to: address, bytes: bytes.clone(), last_sent: Instant::now(), retries: 0,
                                    });
                                }
                            }
                            let _ = event_tx.send(MeshEvent::Chat { name: nickname.clone(), text });
                            next_seq = next_seq.wrapping_add(1);
                        }
                    }
                }
                if flush_hello {
                    last_hello = Instant::now() - HELLO_INTERVAL;
                }
                let hello_interval = if Instant::now() < punch_until { PUNCH_INTERVAL } else { HELLO_INTERVAL };
                if last_hello.elapsed() >= hello_interval {
                    let hello = MeshPacket::Hello { id, name: nickname.clone(), voice: in_voice, protocol: PROTOCOL_VERSION };
                    let destinations = broadcast_targets.iter().copied()
                        .chain(seeds.iter().copied())
                        .chain(peers.keys().copied()).collect::<HashSet<_>>();
                    for address in destinations {
                        send(&transport, &policy, &hello, address);
                    }
                    last_hello = Instant::now();
                }
                // Friends introduce each other again and again: a friend who joined later, or
                // whose first introduction was lost, is still found. Both sides then send
                // packets to each other at the same time, which opens both routers.
                if last_gossip.elapsed() >= GOSSIP_INTERVAL && peers.len() > 1 {
                    for target in peers.keys().copied() {
                        let addresses: Vec<SocketAddr> = peers.keys().copied().filter(|a| *a != target).take(4).collect();
                        send(&transport, &policy, &MeshPacket::Peers { id, addresses }, target);
                    }
                    last_gossip = Instant::now();
                }
                // A missing UDP broadcast is not fatal: saved contacts and gossip also discover nodes.
                match mesh_rx.recv_timeout(POLL_TIME) {
                    Ok(Datagram { data, from: source }) if data.len() <= MAX_CONTROL_BYTES && policy.allowed(source) => {
                        let Ok(packet) = serde_json::from_slice::<MeshPacket>(&data) else { continue; };
                        match packet {
                            MeshPacket::Hello { id: remote_id, name, voice, protocol } => {
                                if remote_id == id || !is_valid_name(&name) {
                                    continue;
                                }
                                // From the internet only friends from an imported code get in; a
                                // friend whose router changed the port must still prove its id.
                                if !policy.exact(source) && !policy.id_expected(remote_id) {
                                    continue;
                                }
                                if !policy.exact(source) { policy.trust_endpoint(source); }
                                let now = Instant::now();
                                if is_duplicate_address(&peers, remote_id, source, now) { continue; }
                                let new = !peers.contains_key(&source);
                                if new && peers.len() >= MAX_NODES - 1 { continue; }
                                let changed = peers.get(&source)
                                    .map(|peer| peer.view.id != remote_id || peer.view.name != name || peer.view.voice != voice || peer.view.protocol != protocol)
                                    .unwrap_or(true);
                                peers.insert(source, ActivePeer {
                                    view: PeerView { id: remote_id, name: name.clone(), address: source, voice, protocol },
                                    last_seen: now,
                                });
                                seeds.insert(source);
                                if new {
                                    send(&transport, &policy, &MeshPacket::Hello {
                                        id, name: nickname.clone(), voice: in_voice,
                                        protocol: PROTOCOL_VERSION,
                                    }, source);
                                    let _ = event_tx.send(MeshEvent::Notice(if protocol != PROTOCOL_VERSION {
                                        trf("{name} uses an incompatible version of Friends Voice. Everyone should use the same version.", &[("name", &name)])
                                    } else { trf("{name} is online", &[("name", &name)]) }));
                                }
                                // Send known addresses so peers can form a full mesh independently.
                                if new {
                                    last_gossip = Instant::now() - GOSSIP_INTERVAL; // introduce the newcomer to everyone now
                                    let addresses = peers.keys().copied().filter(|a| *a != source).take(4).collect();
                                    send(&transport, &policy, &MeshPacket::Peers { id, addresses }, source);
                                }
                                if changed { refresh(&peers, &event_tx, &targets_thread); }
                            }
                            MeshPacket::Peers { id: remote_id, addresses } => {
                                if !peers.get(&source).is_some_and(|p| p.view.id == remote_id) { continue; }
                                for address in addresses.into_iter().take(MAX_NODES) {
                                    if address == source || !policy.accept_introduced(address) { continue; }
                                    if seeds.insert(address) {
                                        send(&transport, &policy, &MeshPacket::Hello {
                                            id, name: nickname.clone(), voice: in_voice,
                                            protocol: PROTOCOL_VERSION,
                                        }, address);
                                    }
                                }
                            }
                            MeshPacket::Goodbye { id: remote_id } => {
                                if peers.get(&source).is_some_and(|p| p.view.id == remote_id) {
                                    if let Some(old) = peers.remove(&source) {
                                        let _ = event_tx.send(MeshEvent::Notice(trf("{name} left", &[("name", &old.view.name)])));
                                    }
                                    refresh(&peers, &event_tx, &targets_thread);
                                }
                            }
                            MeshPacket::Chat { id: remote_id, seq, name: _, text } => {
                                if text.chars().count() > 1000 { continue; }
                                let text = clean_chat_text(&text);
                                if text.is_empty() { continue; }
                                let Some(peer) = peers.get_mut(&source) else { continue; };
                                if peer.view.id != remote_id { continue; }
                                peer.last_seen = Instant::now();
                                send(&transport, &policy, &MeshPacket::Ack { id, seq }, source);
                                if chat_seen.insert((remote_id, seq)) {
                                    if chat_seen.len() > 4096 { chat_seen.clear(); }
                                    let _ = event_tx.send(MeshEvent::Chat {
                                        name: peer.view.name.clone(), text,
                                    });
                                }
                            }
                            MeshPacket::Ack { id: remote_id, seq } => {
                                if peers.get(&source).is_some_and(|p| p.view.id == remote_id) {
                                    pending.remove(&(source, seq));
                                }
                            }
                        }
                    }
                    Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                let now = Instant::now();
                let old_len = peers.len();
                peers.retain(|_,peer| now.duration_since(peer.last_seen) < IDLE_TIMEOUT);
                if peers.len() != old_len {
                    refresh(&peers, &event_tx, &targets_thread);
                }
                pending.retain(|(address, _), delivery| {
                    if !peers.contains_key(address) || delivery.retries >= 10 { return false; }
                    if delivery.last_sent.elapsed() >= Duration::from_millis(350) {
                        let _ = transport.send_to(&delivery.bytes, delivery.to);
                        delivery.retries += 1;
                        delivery.last_sent = Instant::now();
                    }
                    true
                });
            }
            for address in peers.keys().copied() {
                send(&transport, &policy, &MeshPacket::Goodbye { id }, address);
            }
        });
        Ok(Self {
            id, local_ips: ips, commands: tx, events: event_rx, voice_targets: targets,
            transport, policy, stopped,
        })
    }

    pub fn send_chat(&self, text: String) { let _ = self.commands.send(Command::Chat(text)); }
    /// Trusts a friend's invitation code and starts sending packets to its addresses; the
    /// friend does the same on their side, which is what opens both routers.
    pub fn connect_code(&self, code: &crate::nat::InviteCode) {
        self.policy.trust_code(code.id, &code.endpoints);
        for endpoint in &code.endpoints { self.add_peer(*endpoint); }
    }
    pub fn add_peer(&self, addr: SocketAddr) { let _ = self.commands.send(Command::AddPeer(addr)); }
    pub fn voice(&self, joined: bool) { let _ = self.commands.send(Command::Voice(joined)); }
    pub fn rename(&self, nickname: String) { let _ = self.commands.send(Command::Rename(nickname)); }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_text_is_cleaned_of_control_characters() {
        assert_eq!(clean_chat_text("  hi\u{1b}[31m there\r\n"), "hi[31m there");
        assert_eq!(clean_chat_text("a\tb"), "a b");
        assert_eq!(clean_chat_text("line1\nline2"), "line1\nline2");
        assert_eq!(clean_chat_text("\u{7}\u{8}"), "");
        assert!(is_valid_name("Олена"));
        assert!(!is_valid_name(""));
        assert!(!is_valid_name("   "));
        assert!(!is_valid_name("bad\nname"));
        assert!(!is_valid_name(&"x".repeat(25)));
        assert!(is_valid_name(&"x".repeat(24)));
    }

    #[test]
    fn audio_targets_include_only_peers_in_voice() {
        let now = Instant::now();
        let mut nodes = HashMap::new();
        let active: SocketAddr = "26.10.20.30:45888".parse().unwrap();
        let inactive: SocketAddr = "26.10.20.31:45888".parse().unwrap();
        for (id, address, speaking) in [(10, active, true), (11, inactive, false)] {
            nodes.insert(address, ActivePeer {
                view: PeerView {
                    id, name: id.to_string(), address, voice: speaking, protocol: PROTOCOL_VERSION
                },
                last_seen: now,
            });
        }
        let (tx, _) = mpsc::channel();
        let targets = Arc::new(Mutex::new(Vec::new()));
        refresh(&nodes, &tx, &targets);
        assert_eq!(*targets.lock().unwrap(), vec![active]);
        nodes.get_mut(&inactive).unwrap().view.voice = true;
        refresh(&nodes, &tx, &targets);
        assert_eq!(targets.lock().unwrap().len(), 2);
        nodes.get_mut(&active).unwrap().view.voice = false;
        refresh(&nodes, &tx, &targets);
        assert_eq!(*targets.lock().unwrap(), vec![inactive]);
    }

    #[test]
    fn mesh_survives_other_peer_exit() {
        // Three separate independent nodes, all on loopback, all on unique UDP ports.
        let a_addr: SocketAddr = "127.0.0.1:46501".parse().unwrap();
        let b_addr: SocketAddr = "127.0.0.1:46502".parse().unwrap();
        let c_addr: SocketAddr = "127.0.0.1:46503".parse().unwrap();
        let a = Mesh::start_on("Alice".into(), vec![b_addr,c_addr], 46501, false).unwrap();
        let b = Mesh::start_on("Bob".into(), vec![a_addr,c_addr], 46502, false).unwrap();
        let c = Mesh::start_on("Charlie".into(), vec![a_addr,b_addr], 46503, false).unwrap();
        let find_peers = |mesh: &Mesh, expected: usize| {
            let until = Instant::now() + Duration::from_secs(6);
            while Instant::now() < until {
                if let Ok(MeshEvent::Peers(peers)) = mesh.events.recv_timeout(Duration::from_millis(150)) {
                    if peers.len() == expected { return true; }
                }
            }
            false
        };
        assert!(find_peers(&a, 2));
        assert!(find_peers(&c, 2));
        drop(b);
        // Charlie and Alice remain directly linked; they can still exchange messages.
        thread::sleep(Duration::from_millis(300));
        a.send_chat("Still here!".into());
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_chat = false;
        while Instant::now() < deadline {
            if let Ok(MeshEvent::Chat { name, text }) = c.events.recv_timeout(Duration::from_millis(150)) {
                if name == "Alice" && text == "Still here!" {
                    got_chat = true; break;
                }
            }
        }
        assert!(got_chat, "remaining nodes should communicate without Bob");
    }

    #[test]
    fn friends_find_each_other_through_invitation_codes_alone() {
        // No seeds, no broadcast: the only thing linking the two is an exchanged code.
        let a = Mesh::start_on("Alice".into(), vec![], 46511, false).unwrap();
        let b = Mesh::start_on("Bob".into(), vec![], 46512, false).unwrap();
        let code = |mesh: &Mesh, name: &str, port: u16| crate::nat::InviteCode {
            id: mesh.id, name: name.into(), endpoints: vec![format!("127.0.0.1:{port}").parse().unwrap()],
        };
        let (from_a, from_b) = (code(&a, "Alice", 46511), code(&b, "Bob", 46512));
        a.connect_code(&from_b);
        b.connect_code(&from_a);
        let until = Instant::now() + Duration::from_secs(6);
        let mut seen = false;
        while Instant::now() < until && !seen {
            if let Ok(MeshEvent::Peers(peers)) = a.events.recv_timeout(Duration::from_millis(150)) {
                seen = peers.iter().any(|p| p.id == b.id && p.name == "Bob");
            }
        }
        assert!(seen, "Alice should see Bob after the codes were imported");
    }

    #[test]
    fn three_friends_who_only_know_one_hub_find_each_other() {
        // Behave like the internet: nothing is trusted unless a code or a friend said so.
        // Alice is the hub: Bob and Carol each pasted only Alice's code, and she pasted theirs.
        let mk = |name: &str, port| Mesh::start_with_policy(name.into(), vec![], port, false, AddressPolicy::internet_only()).unwrap();
        let (a, b, c) = (mk("Alice", 46521), mk("Bob", 46522), mk("Carol", 46523));
        let code = |mesh: &Mesh, name: &str, port: u16| crate::nat::InviteCode {
            id: mesh.id, name: name.into(), endpoints: vec![format!("127.0.0.1:{port}").parse().unwrap()],
        };
        let (ca, cb, cc) = (code(&a, "Alice", 46521), code(&b, "Bob", 46522), code(&c, "Carol", 46523));
        a.connect_code(&cb); a.connect_code(&cc);
        b.connect_code(&ca);
        c.connect_code(&ca);
        let knows = |mesh: &Mesh, other: u64| {
            let until = Instant::now() + Duration::from_secs(12);
            while Instant::now() < until {
                if let Ok(MeshEvent::Peers(peers)) = mesh.events.recv_timeout(Duration::from_millis(150)) {
                    if peers.iter().any(|p| p.id == other) { return true; }
                }
            }
            false
        };
        assert!(knows(&b, c.id), "Bob must learn about Carol from Alice");
        assert!(knows(&c, b.id), "Carol must learn about Bob from Alice");
    }

    #[test]
    fn a_second_address_of_the_same_friend_is_not_a_second_person() {
        let now = Instant::now();
        let first: SocketAddr = "203.0.113.7:45888".parse().unwrap();
        let second: SocketAddr = "[2a00:1450:4001::5]:45888".parse().unwrap();
        let mut peers = HashMap::new();
        let view = |id: u64, address| PeerView { id, name: "Bob".into(), address, voice: true, protocol: PROTOCOL_VERSION };
        peers.insert(first, ActivePeer { view: view(5, first), last_seen: now });
        assert!(is_duplicate_address(&peers, 5, second, now), "same id, new address: duplicate");
        assert!(!is_duplicate_address(&peers, 6, second, now), "another friend is not a duplicate");
        assert!(!is_duplicate_address(&peers, 5, first, now), "the known address itself is fine");
        // When the first address has been silent for too long the other one takes over.
        assert!(!is_duplicate_address(&peers, 5, second, now + IDLE_TIMEOUT + Duration::from_secs(1)));
    }
}
