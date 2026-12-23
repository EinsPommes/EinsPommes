use crate::Options;
use crate::engine::{self, Command, Event, Nearby};
use crate::setup::{self, Check};
use airdrop::{Decision, Identity, IncomingAsk, Payload, Peer, ReceiverEvent, SendProgress};
use anyhow::{Result, anyhow};
use eframe::egui::{
    self, Align, Button, Color32, CornerRadius, Frame, Label, Layout, Margin, ProgressBar,
    RichText, ScrollArea, Stroke, TextEdit, Ui, vec2,
};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

const ACCENT: Color32 = Color32::from_rgb(0x1f, 0x6f, 0xeb);

pub fn run(options: Options) -> Result<()> {
    let viewport = egui::ViewportBuilder::default()
        .with_title("OmniDrop")
        .with_app_id("omnidrop")
        .with_inner_size([460.0, 700.0])
        .with_min_inner_size([360.0, 420.0]);
    let native = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native("omnidrop", native, Box::new(|cc| Ok(Box::new(App::new(cc, options)?))))
        .map_err(|e| anyhow!("cannot open the window: {e}"))
}

#[derive(PartialEq)]
enum State {
    /// Waiting for an answer on the other device.
    Waiting,
    /// `total` is unknown for some senders.
    Running {
        done: u64,
        total: Option<u64>,
    },
    Done,
    Failed(String),
    Cancelled,
}

struct Transfer {
    id: u64,
    incoming: bool,
    device: String,
    what: String,
    state: State,
    /// What was received.
    paths: Vec<PathBuf>,
    links: Vec<String>,
}

impl Transfer {
    fn active(&self) -> bool {
        matches!(self.state, State::Waiting | State::Running { .. })
    }
}

/// Results of work done on other threads for the window.
enum Background {
    Picked(Vec<PathBuf>),
    Checked(Vec<Check>),
}

struct App {
    options: Options,
    name: String,
    commands: UnboundedSender<Command>,
    events: Receiver<Event>,
    background: (Sender<Background>, Receiver<Background>),
    _runtime: tokio::runtime::Runtime,

    link: Option<Result<(), String>>,
    visible: bool,
    receiving: Result<bool, String>,
    nearby: Nearby,
    checks: Option<Vec<Check>>,
    asks: Vec<IncomingAsk>,
    files: Vec<PathBuf>,
    url: String,
    /// Newest first.
    transfers: Vec<Transfer>,
    next_id: u64,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, options: Options) -> Result<Self> {
        style(&cc.egui_ctx);
        let (commands, command_rx) = unbounded_channel();
        let (event_tx, events) = channel();
        let name = options.name();
        let runtime = tokio::runtime::Runtime::new()?;
        let ctx = cc.egui_ctx.clone();
        runtime.spawn(engine::run(
            options.clone(),
            Identity::new(name.clone()),
            command_rx,
            move |event| {
                let _ = event_tx.send(event);
                ctx.request_repaint();
            },
        ));
        let app = Self {
            options,
            name,
            commands,
            events,
            background: channel(),
            _runtime: runtime,
            link: None,
            visible: true,
            receiving: Ok(false),
            nearby: Nearby::default(),
            checks: None,
            asks: Vec::new(),
            files: Vec::new(),
            url: String::new(),
            transfers: Vec::new(),
            next_id: 1,
        };
        app.run_checks(&cc.egui_ctx);
        Ok(app)
    }

    fn in_background(
        &self,
        ctx: &egui::Context,
        work: impl FnOnce() -> Background + Send + 'static,
    ) {
        let (tx, ctx) = (self.background.0.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(work());
            ctx.request_repaint();
        });
    }

    fn run_checks(&self, ctx: &egui::Context) {
        let interface = self.options.interface.clone();
        self.in_background(ctx, move || Background::Checked(setup::checks(&interface)));
    }

    fn command(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    // ---- state changes ----

    fn handle(&mut self, event: Event, ctx: &egui::Context) {
        match event {
            Event::Link(link) => {
                self.link = Some(link);
                self.run_checks(ctx);
            }
            Event::Receiving(state) => {
                // Questions and transfers ended together with the previous receiver.
                self.asks.clear();
                for t in self.transfers.iter_mut().filter(|t| t.incoming && t.active()) {
                    t.state = State::Failed("receiving was interrupted".into());
                }
                self.receiving = state;
            }
            Event::Nearby(nearby) => self.nearby = nearby,
            Event::Incoming(ReceiverEvent::Ask(ask)) => {
                self.asks.push(ask);
                let attention = egui::UserAttentionType::Informational;
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(attention));
            }
            Event::Incoming(ReceiverEvent::Progress { id, received }) => {
                if let Some(t) = self.transfer(true, id)
                    && let State::Running { done, .. } = &mut t.state
                {
                    *done = received;
                }
            }
            Event::Incoming(ReceiverEvent::Finished { id, paths }) => {
                if let Some(t) = self.transfer(true, id) {
                    t.paths = paths;
                    t.state = State::Done;
                }
            }
            Event::Incoming(ReceiverEvent::Failed { id, error }) => {
                if let Some(t) = self.transfer(true, id) {
                    t.state = State::Failed(error);
                }
            }
            Event::Progress { id, progress } => {
                if let Some(t) = self.transfer(false, id)
                    && t.active()
                {
                    t.state = match progress {
                        SendProgress::Waiting => State::Waiting,
                        SendProgress::Sending { sent, total } => {
                            State::Running { done: sent, total: Some(total) }
                        }
                    };
                }
            }
            Event::Sent { id, result } => {
                if let Some(t) = self.transfer(false, id)
                    && t.active()
                {
                    t.state = result.map_or_else(State::Failed, |()| State::Done);
                }
            }
        }
    }

    fn transfer(&mut self, incoming: bool, id: u64) -> Option<&mut Transfer> {
        self.transfers.iter_mut().find(|t| t.incoming == incoming && t.id == id)
    }

    fn answer(&mut self, index: usize, decision: Decision) {
        let ask = self.asks.remove(index);
        if decision == Decision::Accept {
            let sizes: Option<u64> = ask.files.iter().map(|f| f.size).sum();
            let transfer = Transfer {
                id: ask.id,
                incoming: true,
                device: ask.sender.clone(),
                what: describe(&ask),
                state: State::Running { done: 0, total: sizes.filter(|s| *s > 0) },
                paths: Vec::new(),
                links: ask.links.clone(),
            };
            // If the sender has just given up, there is nothing to show.
            if ask.reply.send(decision).is_ok() {
                self.transfers.insert(0, transfer);
            }
        } else {
            let _ = ask.reply.send(decision);
        }
    }

    fn payload(&self) -> Option<(Payload, String)> {
        let url = self.url.trim();
        if !self.files.is_empty() {
            let name =
                |p: &PathBuf| p.file_name().unwrap_or(p.as_os_str()).to_string_lossy().into_owned();
            let what = summary(self.files.iter().map(name).collect());
            Some((Payload::Files(self.files.clone()), what))
        } else {
            is_web_link(url).then(|| (Payload::Link(url.to_owned()), url.to_owned()))
        }
    }

    fn send_to(&mut self, peer: Peer) {
        let Some((payload, what)) = self.payload() else { return };
        let id = self.next_id;
        self.next_id += 1;
        self.transfers.insert(
            0,
            Transfer {
                id,
                incoming: false,
                device: peer.name.clone(),
                what,
                state: State::Waiting,
                paths: Vec::new(),
                links: Vec::new(),
            },
        );
        self.command(Command::Send { id, peer, payload });
    }

    fn add_files(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            if !self.files.contains(&path) {
                self.files.push(path);
            }
        }
    }

    // ---- drawing ----

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.add(Label::new(RichText::new(&self.name).size(20.0).strong()).truncate());
                let status = match (&self.receiving, &self.link) {
                    (Err(e), _) => format!("Cannot receive: {e}"),
                    (Ok(true), _) => "Visible to everyone nearby".into(),
                    (Ok(false), Some(Err(_))) if self.visible => "Not connected".into(),
                    (Ok(false), _) if self.visible => "Starting…".into(),
                    (Ok(false), _) => "Hidden".into(),
                };
                ui.label(RichText::new(status).weak());
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.checkbox(&mut self.visible, "Receive").changed() {
                    self.command(Command::SetVisible(self.visible));
                }
            });
        });
    }

    fn questions(&mut self, ui: &mut Ui) {
        self.asks.retain(|a| !a.reply.is_closed());
        let mut answer = None;
        for (i, ask) in self.asks.iter().enumerate() {
            let frame = card(ui).stroke(Stroke::new(1.5, ACCENT));
            frame.show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(format!("{} wants to share", ask.sender)).strong());
                ui.add(Label::new(describe(ask)).wrap());
                if let Some(size) = ask.files.iter().map(|f| f.size).sum::<Option<u64>>()
                    && size > 0
                {
                    ui.label(RichText::new(format_size(size)).weak());
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.add(primary("Accept")).clicked() {
                        answer = Some((i, Decision::Accept));
                    }
                    if ui.button("Decline").clicked() {
                        answer = Some((i, Decision::Decline));
                    }
                });
            });
        }
        if let Some((i, decision)) = answer {
            self.answer(i, decision);
        }
    }

    fn picker(&mut self, ui: &mut Ui) {
        heading(ui, "Send");
        let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
        let mut frame = card(ui);
        if hovering {
            frame = frame.stroke(Stroke::new(1.5, ACCENT));
        }
        frame.show(ui, |ui| {
            ui.set_width(ui.available_width());
            let mut remove = None;
            for (i, path) in self.files.iter().enumerate() {
                let name = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("Remove").clicked() {
                            remove = Some(i);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(Label::new(&*name).truncate())
                                .on_hover_text(path.display().to_string());
                        });
                    });
                });
            }
            if let Some(i) = remove {
                self.files.remove(i);
            }
            if self.files.is_empty() {
                ui.label(RichText::new("Drop files here, or choose what to send.").weak());
                ui.add_space(4.0);
            }
            ui.horizontal(|ui| {
                if ui.button("Add files…").clicked() {
                    self.in_background(ui.ctx(), || {
                        Background::Picked(rfd::FileDialog::new().pick_files().unwrap_or_default())
                    });
                }
                if ui.button("Add folder…").clicked() {
                    self.in_background(ui.ctx(), || {
                        Background::Picked(
                            rfd::FileDialog::new().pick_folders().unwrap_or_default(),
                        )
                    });
                }
                if !self.files.is_empty() && ui.button("Clear").clicked() {
                    self.files.clear();
                }
            });
            if self.files.is_empty() {
                ui.add_space(4.0);
                let hint = "or paste a link: https://…";
                ui.add(
                    TextEdit::singleline(&mut self.url)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY),
                );
            }
        });
    }

    fn devices(&mut self, ui: &mut Ui) {
        heading(ui, "Nearby devices");
        let ready = self.payload().is_some();
        let mut target = None;
        for peer in &self.nearby.peers {
            card(ui).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let send = ui.add_enabled(ready, primary("Send"));
                        if send.on_disabled_hover_text("Choose something to send first").clicked() {
                            target = Some(peer.clone());
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(Label::new(RichText::new(&peer.name).strong()).truncate());
                        });
                    });
                });
            });
        }
        if let Some(peer) = target {
            self.send_to(peer);
        }
        if self.nearby.peers.is_empty() {
            match &self.link {
                Some(Err(_)) if self.options.peer.is_empty() => self.setup_help(ui),
                _ => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Looking for devices…").weak());
                    });
                    let hint = "On the iPhone or Mac, set AirDrop to \"Everyone for 10 Minutes\".";
                    ui.label(RichText::new(hint).weak());
                }
            }
        }
        match self.nearby.hidden {
            0 => {}
            1 => drop(ui.label(RichText::new("1 device nearby accepts only its contacts.").weak())),
            n => drop(ui.label(
                RichText::new(format!("{n} devices nearby accept only their contacts.")).weak(),
            )),
        }
    }

    fn setup_help(&self, ui: &mut Ui) {
        card(ui).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("AirDrop is not available yet").strong());
            for check in self.checks.iter().flatten() {
                ui.add_space(4.0);
                let (mark, text) = match &check.result {
                    Ok(text) => ("OK", text),
                    Err(text) => ("needs attention", text),
                };
                ui.label(format!("{}: {mark}", check.label));
                ui.add(Label::new(RichText::new(text).weak()).wrap());
            }
        });
    }

    fn history(&mut self, ui: &mut Ui) {
        if self.transfers.is_empty() {
            return;
        }
        heading(ui, "Transfers");
        let mut cancel = None;
        for t in &self.transfers {
            card(ui).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(Label::new(RichText::new(&t.what).strong()).truncate());
                let direction = if t.incoming { "from" } else { "to" };
                let status = match &t.state {
                    State::Waiting => "Waiting for an answer".to_owned(),
                    State::Running { done, total: Some(total) } => {
                        format!("{} of {}", format_size(*done), format_size(*total))
                    }
                    State::Running { done, total: None } => {
                        format!("{} received", format_size(*done))
                    }
                    State::Done if t.incoming => "Received".to_owned(),
                    State::Done => "Sent".to_owned(),
                    State::Failed(e) => format!("Failed: {e}"),
                    State::Cancelled => "Cancelled".to_owned(),
                };
                let text = RichText::new(format!("{status}, {direction} {}", t.device));
                let failed = matches!(t.state, State::Failed(_));
                let text =
                    if failed { text.color(ui.visuals().error_fg_color) } else { text.weak() };
                ui.add(Label::new(text).wrap());
                if let State::Running { done, total: Some(total) } = t.state {
                    let part = if total == 0 { 1.0 } else { done as f32 / total as f32 };
                    ui.add(ProgressBar::new(part).desired_height(6.0).fill(ACCENT));
                }
                if t.active() && !t.incoming && ui.button("Cancel").clicked() {
                    cancel = Some(t.id);
                }
                if t.state == State::Done && t.incoming {
                    // Received files are never opened directly, only their folder.
                    if !t.paths.is_empty() && ui.button("Show folder").clicked() {
                        open_externally(self.options.dir().as_os_str());
                    }
                    for link in t.links.iter().filter(|l| is_web_link(l)) {
                        if ui.button("Open link").on_hover_text(link).clicked() {
                            open_externally(link.as_ref());
                        }
                    }
                }
            });
        }
        if let Some(id) = cancel {
            self.command(Command::Cancel(id));
            if let Some(t) = self.transfer(false, id) {
                t.state = State::Cancelled;
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        while let Ok(event) = self.events.try_recv() {
            self.handle(event, ctx);
        }
        while let Ok(done) = self.background.1.try_recv() {
            match done {
                Background::Picked(paths) => self.add_files(paths),
                Background::Checked(checks) => self.checks = Some(checks),
            }
        }
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        self.add_files(dropped.into_iter().filter_map(|f| f.path));
    }

    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let frame = Frame::central_panel(ui.style()).inner_margin(Margin::same(16));
        egui::CentralPanel::default().frame(frame).show(ui, |ui| {
            self.header(ui);
            ui.add_space(8.0);
            ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                self.questions(ui);
                self.picker(ui);
                self.devices(ui);
                self.history(ui);
            });
        });
        if !self.asks.is_empty() {
            // Notices when a sender gives up, for which there is no event.
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
        }
    }
}

fn style(ctx: &egui::Context) {
    ctx.all_styles_mut(|style| {
        style.visuals.weak_text_alpha = 0.8;
        style.spacing.item_spacing = vec2(8.0, 6.0);
        style.spacing.button_padding = vec2(10.0, 5.0);
        style.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.5));
        style.text_styles.insert(egui::TextStyle::Button, egui::FontId::proportional(14.5));
        for w in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
        ] {
            w.corner_radius = CornerRadius::same(6);
        }
    });
}

fn card(ui: &Ui) -> Frame {
    let visuals = ui.visuals();
    Frame::new()
        .fill(visuals.faint_bg_color)
        .stroke(visuals.widgets.noninteractive.bg_stroke)
        .corner_radius(10)
        .inner_margin(Margin::same(12))
}

fn heading(ui: &mut Ui, text: &str) {
    ui.add_space(10.0);
    ui.label(RichText::new(text).size(16.0).strong());
}

fn primary(text: &str) -> Button<'_> {
    Button::new(RichText::new(text).color(Color32::WHITE)).fill(ACCENT)
}

fn is_web_link(text: &str) -> bool {
    text.starts_with("https://") || text.starts_with("http://")
}

fn describe(ask: &IncomingAsk) -> String {
    summary(ask.files.iter().map(|f| f.name.clone()).chain(ask.links.iter().cloned()).collect())
}

fn summary(names: Vec<String>) -> String {
    match names.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} and {} more", rest.len()),
    }
}

fn open_externally(target: &std::ffi::OsStr) {
    if let Err(e) = open::that_detached(target) {
        tracing::warn!("cannot open {}: {e}", target.display());
    }
}

fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1000 {
        return format!("{bytes} bytes");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 999.95 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::format_size;

    #[test]
    fn formats_sizes() {
        assert_eq!(format_size(0), "0 bytes");
        assert_eq!(format_size(1_500), "1.5 KB");
        assert_eq!(format_size(999_999), "1.0 MB");
        assert_eq!(format_size(3_000_000_000), "3.0 GB");
    }
}
