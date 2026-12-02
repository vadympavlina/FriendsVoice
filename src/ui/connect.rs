//! "Connect a friend": invitation codes and the state of the direct connection.
use super::*;
use crate::nat::{self, CodeError, InviteCode, NetworkReport};
use std::sync::atomic::{AtomicBool, Ordering};

/// How long we wait for a friend before saying plainly that it did not work.
const GIVE_UP_AFTER: Duration = Duration::from_secs(25);
const MAX_SAVED_CODES: usize = 16;

pub(crate) struct Attempt {
    id: u64,
    name: String,
    since: Instant,
    /// Addresses from the friend's code, to look up what was sent and received.
    ips: Vec<std::net::IpAddr>,
}

#[derive(Default)]
pub(crate) struct DirectState {
    pub(super) open: bool,
    report: Arc<Mutex<Option<NetworkReport>>>,
    checking: Arc<AtomicBool>,
    input: String,
    error: Option<String>,
    attempts: Vec<Attempt>,
    copied_at: Option<Instant>,
    checked_at: Option<Instant>,
    last_keepalive: Option<Instant>,
}

fn code_error(error: CodeError) -> String {
    match error {
        CodeError::Damaged => tr("This is not a valid code. Copy the whole code, it starts with FV-").into(),
        CodeError::UnknownVersion => tr("This code was made by a different version of Friends Voice. Ask your friend to update.").into(),
        CodeError::NoAddress => tr("This code has no usable address. Ask your friend to create a new one.").into(),
    }
}

impl FriendsApp {
    /// Re-imports the codes saved earlier, so friends are found again after a restart.
    pub(crate) fn apply_saved_codes(&self) {
        let Some(mesh) = &self.mesh else { return; };
        for text in &self.settings.friend_codes {
            if let Ok(code) = InviteCode::decode(text) { mesh.connect_code(&code); }
        }
    }

    pub(crate) fn start_inspection(&mut self) {
        let Some(mesh) = &self.mesh else { return; };
        if self.direct.checking.swap(true, Ordering::Relaxed) { return; }
        self.direct.checked_at = Some(Instant::now());
        let transport = Arc::clone(&mesh.transport);
        let (report, checking) = (Arc::clone(&self.direct.report), Arc::clone(&self.direct.checking));
        if let Ok(mut shared) = report.lock() { *shared = None; }
        std::thread::spawn(move || {
            let result = nat::inspect(&transport);
            if let Ok(mut shared) = report.lock() { *shared = Some(result); }
            checking.store(false, Ordering::Relaxed);
        });
    }

    fn my_code(&self, report: &NetworkReport) -> Option<String> {
        let mesh = self.mesh.as_ref()?;
        let local: Vec<std::net::Ipv4Addr> = get_if_addrs::get_if_addrs().ok()?.into_iter()
            .filter_map(|i| match i.addr { get_if_addrs::IfAddr::V4(v4) => Some(v4.ip), _ => None }).collect();
        Some(nat::make_code(mesh.id, &self.settings.nickname, report, &local, mesh.transport.local_port()).encode())
    }

    fn import_code(&mut self) {
        let Some(mesh) = &self.mesh else { return; };
        let code = match InviteCode::decode(&self.direct.input) {
            Ok(code) => code,
            Err(error) => { self.direct.error = Some(code_error(error)); return; }
        };
        if code.id == mesh.id {
            self.direct.error = Some(tr("This is your own code. Send it to your friend and paste theirs here.").into());
            return;
        }
        mesh.connect_code(&code);
        let text = self.direct.input.trim().to_string();
        // One saved code per friend: a new code replaces the old one.
        self.settings.friend_codes.retain(|saved| InviteCode::decode(saved).map(|c| c.id) != Ok(code.id));
        self.settings.friend_codes.push(text);
        if self.settings.friend_codes.len() > MAX_SAVED_CODES { self.settings.friend_codes.remove(0); }
        save_settings(&self.settings);
        self.direct.attempts.retain(|a| a.id != code.id);
        let name = if code.name.is_empty() { tr("Friend").to_string() } else { code.name.clone() };
        let mut ips: Vec<std::net::IpAddr> = code.endpoints.iter().map(|e| e.ip()).collect();
        ips.dedup();
        self.direct.attempts.push(Attempt { id: code.id, name, since: Instant::now(), ips });
        self.direct.input.clear();
        self.direct.error = None;
    }

    fn forget_attempt(&mut self, id: u64) {
        self.direct.attempts.retain(|a| a.id != id);
        self.settings.friend_codes.retain(|saved| InviteCode::decode(saved).map(|c| c.id) != Ok(id));
        save_settings(&self.settings);
    }

    /// What the network check found: (still checking, kind of router).
    pub(super) fn direct_status(&self) -> (bool, NatKind) {
        let kind = self.direct.report.lock().ok().and_then(|r| r.as_ref().map(|r| r.kind)).unwrap_or_default();
        (self.direct.checking.load(Ordering::Relaxed), kind)
    }

    /// Called every frame: a light STUN packet every 20 s keeps our public port stable.
    pub(crate) fn keep_direct_alive(&mut self) {
        let Some(mesh) = &self.mesh else { return; };
        if self.direct.last_keepalive.is_some_and(|t| t.elapsed() < Duration::from_secs(20)) { return; }
        self.direct.last_keepalive = Some(Instant::now());
        nat::keep_mapping_alive(&mesh.transport);
    }

    pub(super) fn open_connect_window(&mut self) {
        self.direct.open = true;
        // A code made long ago may carry a port the router has since replaced.
        let fresh = self.direct.checked_at.is_some_and(|t| t.elapsed() < Duration::from_secs(120));
        if !fresh { self.start_inspection(); }
    }

    pub(super) fn connect_window(&mut self, ctx: &egui::Context) {
        let screen_rect = ctx.screen_rect();
        egui::Area::new("connect_dim".into()).order(egui::Order::Middle).fixed_pos(screen_rect.min)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(screen_rect.size(), Sense::click());
                ui.painter().rect_filled(rect, Rounding::ZERO, Color32::from_black_alpha(150));
                if response.clicked() { self.direct.open = false; }
            });
        let report = self.direct.report.lock().ok().and_then(|r| r.clone());
        let checking = self.direct.checking.load(Ordering::Relaxed);
        let my_code = report.as_ref().and_then(|r| self.my_code(r));
        let (mut close, mut recheck, mut import, mut forget) = (false, false, false, None);
        egui::Window::new("connect_window").title_bar(false).collapsible(false).resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO).min_width(560.0).max_width(560.0)
            .frame(egui::Frame::none().fill(CHAT).stroke(Stroke::new(1.0_f32, LINE)).rounding(Rounding::same(14.0))
                .inner_margin(Margin::same(22.0))
                .shadow(egui::Shadow { offset: Vec2::new(0.0, 12.0), blur: 32.0, spread: 0.0, color: Color32::from_black_alpha(140) }))
            .show(ctx, |ui| {
                ui.label(strong(tr("Connect a friend"), 19.0, TEXT));
                ui.add_space(2.0);
                Self::hint(ui, tr("No server and no account: you and your friend exchange short codes in any messenger. Both of you must paste the other's code."));

                ui.add_space(6.0);
                Self::hint(ui, tr("If Windows asks about the firewall, allow Friends Voice on both private and public networks."));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if checking {
                        ui.add(egui::Spinner::new().size(14.0));
                        ui.label(text(tr("Checking your connection…"), 13.0, TEXT2));
                    } else if let Some(report) = &report {
                        let (color, message) = match report.kind {
                            NatKind::Friendly => (GREEN, tr("Your router allows direct connections.")),
                            NatKind::Unknown => (TEXT2, tr("Only one check server answered. A direct connection may still work.")),
                            NatKind::Symmetric => (WARN, tr("Your router uses a different port for every connection (symmetric NAT). A direct connection will probably fail. Try another network, for example a different Wi-Fi.")),
                            NatKind::Offline => (RED, tr("Could not reach the internet to check. Check your connection and try again.")),
                        };
                        ui.add(egui::Label::new(text(message, 13.0, color)).wrap());
                    }
                });
                if let Some(report) = &report {
                    if report.ipv6.is_some() {
                        Self::hint(ui, tr("Your computer has an IPv6 address. If your friend has one too, this is the most reliable way to connect."));
                    }
                    if report.forwarded.is_some() {
                        Self::hint(ui, tr("The port was opened on your router automatically (UPnP)."));
                    }
                }

                ui.add_space(14.0);
                ui.label(strong(tr("Your code"), 14.0, TEXT));
                ui.add_space(4.0);
                match &my_code {
                    Some(code) => {
                        let mut shown = code.clone();
                        ui.add(egui::TextEdit::multiline(&mut shown).desired_rows(3).desired_width(f32::INFINITY)
                            .font(FontId::monospace(12.5)).margin(Margin::symmetric(10.0, 8.0)));
                        ui.add_space(4.0);
                        let copied = self.direct.copied_at.is_some_and(|t| t.elapsed().as_secs() < 2);
                        if primary_button(ui, if copied { tr("Copied") } else { tr("Copy code") }, true) {
                            ui.output_mut(|o| o.copied_text = code.clone());
                            self.direct.copied_at = Some(Instant::now());
                        }
                    }
                    None if checking => { Self::hint(ui, tr("The code will appear in a few seconds.")); }
                    None => { Self::hint(ui, tr("A code cannot be made without an internet connection.")); }
                }

                ui.add_space(14.0);
                ui.label(strong(tr("Friend's code"), 14.0, TEXT));
                ui.add_space(4.0);
                let entry = ui.add(egui::TextEdit::multiline(&mut self.direct.input).desired_rows(2)
                    .hint_text("FV-…").desired_width(f32::INFINITY)
                    .font(FontId::monospace(12.5)).margin(Margin::symmetric(10.0, 8.0)));
                if entry.changed() { self.direct.error = None; }
                if let Some(error) = &self.direct.error {
                    ui.add(egui::Label::new(text(error.clone(), 12.5, RED)).wrap());
                }
                ui.add_space(4.0);
                if primary_button(ui, tr("Connect"), self.mesh.is_some() && !self.direct.input.trim().is_empty()) {
                    import = true;
                }

                if !self.direct.attempts.is_empty() {
                    ui.add_space(14.0);
                    ui.label(strong(tr("Connections"), 14.0, TEXT));
                    ui.add_space(4.0);
                    for attempt in &self.direct.attempts {
                        let online = self.peers.iter().any(|p| p.id == attempt.id);
                        let waited = attempt.since.elapsed();
                        ui.horizontal(|ui| {
                            ui.label(strong(&attempt.name, 13.5, TEXT));
                            if online {
                                ui.label(text(tr("connected"), 13.0, GREEN));
                            } else if waited < GIVE_UP_AFTER {
                                ui.add(egui::Spinner::new().size(12.0));
                                ui.label(text(trf("connecting… {seconds} s", &[("seconds", &waited.as_secs())]), 13.0, TEXT2));
                            } else {
                                ui.label(text(tr("no answer"), 13.0, RED));
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if icon_button(ui, ph::X, tr("Forget this friend"), false, 24.0) { forget = Some(attempt.id); }
                            });
                        });
                        if !online && waited >= GIVE_UP_AFTER {
                            let symmetric = report.as_ref().is_some_and(|r| r.kind == NatKind::Symmetric);
                            // What actually happened on the wire, so the cause is visible.
                            if let Some(mesh) = &self.mesh {
                                for ip in &attempt.ips {
                                    let t = mesh.transport.traffic(*ip);
                                    ui.label(mono(trf("{ip}: sent {sent}, received {received}",
                                        &[("ip", ip), ("sent", &t.sent), ("received", &t.received)]), 12.0, TEXT2));
                                }
                                if let Some(error) = mesh.transport.last_send_error() {
                                    ui.add(egui::Label::new(text(trf("Sending failed: {error}", &[("error", &error)]), 12.5, RED)).wrap());
                                }
                            }
                            let why = if symmetric {
                                tr("Your router uses a different port for every connection, so a direct connection is not possible from this network. Try another network, for example a different Wi-Fi or a wired connection.")
                            } else {
                                tr("Check that your friend pasted YOUR code too and that Friends Voice is running on their computer. Some routers and mobile internet do not allow direct connections; try another network.")
                            };
                            ui.add(egui::Label::new(text(why, 12.5, TEXT3)).wrap());
                            ui.add_space(4.0);
                        }
                    }
                }

                ui.add_space(16.0);
                ui.horizontal(|ui| {
                    if quiet_button(ui, tr("Check again")) { recheck = true; }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if quiet_button(ui, tr("Close")) { close = true; }
                    });
                });
            });
        if self.direct.attempts.iter().any(|a| a.since.elapsed() < GIVE_UP_AFTER) || checking {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        if import { self.import_code(); }
        if let Some(id) = forget { self.forget_attempt(id); }
        if recheck { self.start_inspection(); }
        if close || ctx.input(|i| i.key_pressed(egui::Key::Escape)) { self.direct.open = false; }
    }
}
