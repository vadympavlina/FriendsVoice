//! Left rail: channel, people, network block and user bar.
use super::*;

impl FriendsApp {
    pub(super) fn rail(&mut self, ui: &mut Ui) {
        egui::TopBottomPanel::bottom("userbar").exact_height(58.0)
            .frame(egui::Frame::none().fill(USERBAR).inner_margin(Margin::symmetric(10.0, 0.0)))
            .show_inside(ui, |ui| self.user_bar(ui));

        // Brand header.
        let (header, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 52.0), Sense::hover());
        ui.allocate_new_ui(
            egui::UiBuilder::new().max_rect(header.shrink2(Vec2::new(14.0, 0.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                brand_mark(ui, 28.0);
                ui.add_space(2.0);
                ui.label(strong("Friends Voice", 15.5, TEXT));
            });
        ui.painter().hline(header.x_range(), header.bottom(), Stroke::new(1.0_f32, LINE));

        egui::ScrollArea::vertical().id_salt("rail_scroll").auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Frame::none().inner_margin(Margin::symmetric(8.0, 0.0)).show(ui, |ui| {
                    let in_voice = self.voice.is_some();
                    let online = self.mesh.is_some();

                    section_label(ui, tr("Channels"), None);
                    if nav_row(ui, ph::SPEAKER_HIGH, tr("General"), in_voice, online && !in_voice, 0)
                        .on_hover_text(if in_voice { tr("You are in this channel") } else { tr("Join voice") })
                        .clicked() {
                        self.toggle_voice();
                    }
                    // People currently in the voice channel are nested under it.
                    if in_voice {
                        let nickname = self.settings.nickname.clone();
                        let transmitting = self.voice.as_ref()
                            .is_some_and(|v| v.transmitting.load(Ordering::Relaxed));
                        let camera = self.video.as_ref().is_some_and(|v| v.enabled());
                        person_row(ui, 18.0, &nickname, None, transmitting,
                            camera.then_some(ph::VIDEO_CAMERA));
                    }
                    for peer in self.peers.iter().filter(|p| p.voice) {
                        let speaking = self.voice.as_ref().is_some_and(|v| v.is_speaking(peer.id));
                        let outdated = peer.protocol != PROTOCOL_VERSION;
                        person_row(ui, 18.0, &peer.name,
                            outdated.then_some((tr("Update required"), RED)), speaking,
                            if self.video_textures.contains_key(&(peer.id, StreamKind::Screen)) { Some(ph::MONITOR_ARROW_UP) }
                                else if self.video_textures.contains_key(&(peer.id, StreamKind::Camera)) { Some(ph::VIDEO_CAMERA) } else { None });
                    }
                    if nav_row(ui, ph::HASH, tr("Chat"), !self.focus_mode, true, self.chat_unread).clicked() {
                        self.focus_mode = false;
                        self.chat_unread = 0;
                    }

                    let idle: Vec<_> = self.peers.iter().filter(|p| !p.voice).collect();
                    let idle_count = idle.len() + usize::from(!in_voice);
                    section_label(ui, tr("On the network"), Some(format!("{}", idle_count)));
                    if !in_voice {
                        let nickname = self.settings.nickname.clone();
                        person_row(ui, 0.0, &trf("{name} (you)", &[("name", &nickname)]), None, false, None);
                    }
                    for peer in idle {
                        let outdated = peer.protocol != PROTOCOL_VERSION;
                        person_row(ui, 0.0, &peer.name,
                            outdated.then_some((tr("Update required"), RED)), false, None);
                    }
                    if self.peers.is_empty() {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.add_space(8.0);
                            ui.add(egui::Label::new(text(
                                tr("Nobody yet. Press “Connect a friend” and exchange codes."), 12.5, TEXT3)).wrap());
                        });
                    }

                    section_label(ui, tr("Network"), None);
                    self.network_block(ui);
                });
            });
    }

    pub(super) fn network_block(&mut self, ui: &mut Ui) {
        let connected = self.mesh.is_some();
        let (checking, kind) = self.direct_status();
        // One plain sentence about the connection, then what to do about it.
        let (color, status) = if !connected { (RED, tr("No connection")) }
            else if checking { (TEXT3, tr("Checking your connection…")) }
            else { match kind {
                NatKind::Friendly => (GREEN, tr("Ready for direct connections")),
                NatKind::Unknown => (TEXT2, tr("Connection partly checked")),
                NatKind::Symmetric => (WARN, tr("Direct connection may fail")),
                NatKind::Offline => (RED, tr("No internet")),
            } };
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3.5, color);
            ui.label(text(status, 13.0, TEXT));
        });
        if !connected {
            if let Some(error) = &self.network_error {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(text(error.clone(), 12.0, RED)).wrap());
                });
            }
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                if primary_button(ui, tr("Try again"), true) { self.retry_network(); }
            });
        }
        ui.add_space(4.0);
        if nav_row(ui, ph::USER_PLUS, tr("Connect a friend"), self.direct.open, connected, 0).clicked() {
            self.open_connect_window();
        }
    }

    pub(super) fn user_bar(&mut self, ui: &mut Ui) {
        // A thin line along the top edge shows that your microphone is picking you up.
        if let Some(voice) = &self.voice {
            let level = f32::from_bits(voice.microphone_level.load(Ordering::Relaxed)).clamp(0.0, 1.0);
            let shown = (level * 7.0).min(1.0);
            if self.mic_enabled.load(Ordering::Relaxed) && shown > 0.03 {
                let bar = ui.max_rect();
                let full = Rect::from_min_max(Pos2::new(bar.left() - 10.0, bar.top() - 2.0), Pos2::new(bar.right() + 10.0, bar.top()));
                ui.painter().rect_filled(Rect::from_min_size(full.min, Vec2::new(full.width() * shown, 2.0)), Rounding::ZERO, GREEN);
            }
        }
        let voice = self.voice.is_some();
        let mic = self.mic_enabled.load(Ordering::Relaxed);
        let deaf = self.deafened.load(Ordering::Relaxed);
        ui.horizontal_centered(|ui| {
            avatar(ui, &self.settings.nickname, 32.0, false);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                ui.add_space(12.0);
                let name = truncated(ui, &self.settings.nickname, semibold(13.5), TEXT, 84.0);
                ui.label(egui::WidgetText::Galley(name));
                ui.label(text(if voice { tr("In voice") } else { tr("On the network") }, 11.5, TEXT3));
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                if icon_button(ui, ph::GEAR, tr("Settings"), self.settings_open, 32.0) {
                    self.settings_open = !self.settings_open;
                }
                let tint = |on: bool| if on { RED } else { TEXT2 };
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(32.0),
                    if voice { Sense::click() } else { Sense::hover() });
                let resp = resp.on_hover_text(if !voice { tr("Join a voice channel to control sound") } else if deaf { tr("Turn sound on") } else { tr("Turn sound off") });
                if voice && resp.hovered() {
                    ui.painter().rect_filled(rect, Rounding::same(8.0), HOVER);
                }
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, ph::HEADPHONES,
                    FontId::proportional(18.0), if voice { tint(deaf) } else { TEXT3 });
                if voice && resp.clicked() { self.deafened.store(!deaf, Ordering::Relaxed); }
                let (rect, resp) = ui.allocate_exact_size(Vec2::splat(32.0),
                    if voice { Sense::click() } else { Sense::hover() });
                let resp = resp.on_hover_text(if !voice { tr("Join a voice channel to use the microphone") }
                    else if mic { tr("Turn microphone off · Ctrl+M") } else { tr("Turn microphone on · Ctrl+M") });
                if voice && resp.hovered() {
                    ui.painter().rect_filled(rect, Rounding::same(8.0), HOVER);
                }
                ui.painter().text(rect.center(), Align2::CENTER_CENTER,
                    if mic || !voice { ph::MICROPHONE } else { ph::MICROPHONE_SLASH },
                    FontId::proportional(18.0), if voice { tint(!mic) } else { TEXT3 });
                if voice && resp.clicked() { self.mic_enabled.store(!mic, Ordering::Relaxed); }
            });
        });
    }


}
