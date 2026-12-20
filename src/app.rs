use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui::{
    self, Align2, Color32, FontId, Key, Layout, Rect, RichText, Sense, Stroke, StrokeKind,
    UiBuilder, Vec2,
};

use crate::hub::{Agent, Hub, Request, Server, SharedHub, TaskState};
use crate::terminal::{self, Terminal};

const ACCENT: Color32 = Color32::from_rgb(112, 211, 190);
const MUTED: Color32 = Color32::from_rgb(143, 156, 179);

pub fn run(workspace: PathBuf, commands: Vec<String>, quit_after: Option<u64>) -> Result<()> {
    let workspace = workspace
        .canonicalize()
        .context("Workspace does not exist")?;
    anyhow::ensure!(workspace.is_dir(), "Workspace must be a directory");
    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Wgpu,
        viewport: egui::ViewportBuilder::default()
            .with_title("agentdeck")
            .with_inner_size([1420.0, 900.0])
            .with_min_inner_size([900.0, 580.0]),
        ..Default::default()
    };
    eframe::run_native(
        "agentdeck",
        options,
        Box::new(move |cc| Ok(Box::new(Deck::new(cc, workspace, commands, quit_after)?))),
    )
    .map_err(|error| anyhow::anyhow!("Cannot start GPU window: {error}"))
}

struct Deck {
    workspace: PathBuf,
    shared_dir: PathBuf,
    hub: SharedHub,
    server: Server,
    terminals: Vec<Terminal>,
    active: usize,
    next_agent: usize,
    command: String,
    recipient: String,
    draft: String,
    font_size: f32,
    columns: usize,
    maximized: bool,
    show_messages: bool,
    error: Option<String>,
    pending_close: Option<usize>,
    confirm_quit: bool,
    allow_quit: bool,
    quit_deadline: Option<Instant>,
    gpu: String,
}

impl Deck {
    fn new(
        cc: &eframe::CreationContext<'_>,
        workspace: PathBuf,
        commands: Vec<String>,
        quit_after: Option<u64>,
    ) -> Result<Self> {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = Color32::from_rgb(21, 27, 38);
        visuals.window_fill = Color32::from_rgb(25, 32, 45);
        visuals.selection.bg_fill = Color32::from_rgb(45, 80, 90);
        cc.egui_ctx.set_visuals(visuals);
        let shared_dir = workspace.join(".agent-deck").join("shared");
        std::fs::create_dir_all(&shared_dir)?;
        let hub = Arc::new(Mutex::new(Hub::new(shared_dir.clone())));
        let server = Server::start(hub.clone(), cc.egui_ctx.clone())?;
        let gpu = cc
            .wgpu_render_state
            .as_ref()
            .map(|state| {
                let info = state.adapter.get_info();
                format!("{} / {:?}", info.name, info.backend)
            })
            .context("No wgpu renderer was initialized")?;
        eprintln!("agentdeck renderer: {gpu}");
        eprintln!("agentdeck socket: {}", server.path.display());
        let mut deck = Self {
            workspace,
            shared_dir,
            hub,
            server,
            terminals: Vec::new(),
            active: 0,
            next_agent: 1,
            command: String::new(),
            recipient: "all".into(),
            draft: String::new(),
            font_size: 14.0,
            columns: 2,
            maximized: false,
            show_messages: true,
            error: None,
            pending_close: None,
            confirm_quit: false,
            allow_quit: false,
            quit_deadline: quit_after.map(|seconds| Instant::now() + Duration::from_secs(seconds)),
            gpu,
        };
        let commands = if commands.is_empty() {
            vec![String::new(); 2]
        } else {
            commands
        };
        for command in commands {
            if let Err(error) = deck.spawn(command, &cc.egui_ctx) {
                deck.error = Some(format!("Could not start panel: {error:#}"));
                break;
            }
        }
        Ok(deck)
    }

    fn spawn(&mut self, command: String, ctx: &egui::Context) -> Result<()> {
        let id = format!("agent-{}", self.next_agent);
        // A fast child may call the bus before spawn returns.
        let mut hub = self
            .hub
            .lock()
            .map_err(|_| anyhow::anyhow!("Agent hub lock poisoned"))?;
        let terminal = Terminal::spawn(
            id.clone(),
            command.clone(),
            &self.workspace,
            &self.shared_dir,
            &self.server.path,
            ctx.clone(),
        )?;
        hub.register(Agent {
            id,
            command,
            running: true,
            state: TaskState::Idle,
        });
        drop(hub);
        self.next_agent += 1;
        self.terminals.push(terminal);
        self.active = self.terminals.len() - 1;
        Ok(())
    }

    fn handle(&mut self, request: Request) {
        let result = self
            .hub
            .lock()
            .map_err(|_| anyhow::anyhow!("Agent hub lock poisoned"))
            .and_then(|mut hub| hub.handle(request));
        if let Err(error) = result {
            self.error = Some(format!("{error:#}"));
        }
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("toolbar").resizable(false).show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("AGENT DECK")
                        .strong()
                        .color(ACCENT)
                        .size(18.0),
                );
                ui.separator();
                let command = ui.add(
                    egui::TextEdit::singleline(&mut self.command)
                        .hint_text("Command: claude, codex, copilot... (blank = shell)")
                        .desired_width(380.0),
                );
                let launch = ui.button("+ Launch").clicked()
                    || (command.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
                if launch {
                    if let Err(error) = self.spawn(self.command.clone(), ui.ctx()) {
                        self.error = Some(format!("Launch failed: {error:#}"));
                    } else {
                        self.command.clear();
                    }
                }
                ui.separator();
                ui.add(egui::Slider::new(&mut self.font_size, 10.0..=24.0).text("Font"));
                ui.menu_button("Layout", |ui| {
                    ui.selectable_value(&mut self.columns, 1, "One column");
                    ui.selectable_value(&mut self.columns, 2, "Two columns");
                    ui.selectable_value(&mut self.columns, 3, "Three columns");
                    ui.checkbox(&mut self.maximized, "Focus active panel");
                });
                ui.toggle_value(&mut self.show_messages, "Messages");
            });
            ui.add_space(5.0);
        });
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("footer")
            .resizable(false)
            .show(ui, |ui| {
                if let Some(error) = self.error.clone() {
                    ui.horizontal_wrapped(|ui| {
                        ui.colored_label(Color32::LIGHT_RED, error);
                        if ui.small_button("Dismiss").clicked() {
                            self.error = None;
                        }
                    });
                }
                ui.horizontal(|ui| {
                    ui.colored_label(ACCENT, "wgpu");
                    ui.small(&self.gpu);
                    ui.separator();
                    ui.small(self.workspace.display().to_string());
                    ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.small("Click panel to type  |  Ctrl+C interrupts  |  Cmd+V pastes");
                    });
                });
            });
    }

    fn messages(&mut self, ui: &mut egui::Ui) {
        if !self.show_messages {
            return;
        }
        egui::Panel::right("messages")
            .default_size(300.0)
            .size_range(240.0..=500.0)
            .resizable(true)
            .show(ui, |ui| {
                ui.heading("Coordination");
                ui.label(RichText::new("Explicit messages, never auto-executed").small().color(MUTED));
                ui.separator();
                let agents = match self.hub.lock() {
                    Ok(hub) => hub.agents(),
                    Err(_) => {
                        self.error = Some("Agent hub lock poisoned".into());
                        return;
                    }
                };
                for agent in &agents {
                    ui.horizontal(|ui| {
                        let label = format!(
                            "{}  /  {}", agent.id,
                            if agent.running { agent.state.to_string() } else { "exited".into() }
                        );
                        if ui.selectable_label(
                            self.terminals.get(self.active).is_some_and(|t| t.id == agent.id),
                            label,
                        ).clicked()
                            && let Some(index) = self.terminals.iter().position(|t| t.id == agent.id)
                        {
                            self.active = index;
                        }
                    });
                }
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label("To");
                    egui::ComboBox::from_id_salt("recipient")
                        .selected_text(&self.recipient)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.recipient, "all".into(), "all");
                            for agent in agents.iter().filter(|a| a.running) {
                                ui.selectable_value(&mut self.recipient, agent.id.clone(), &agent.id);
                            }
                        });
                });
                ui.add(
                    egui::TextEdit::multiline(&mut self.draft)
                        .hint_text("Share context or an artifact path...")
                        .desired_rows(3)
                        .desired_width(f32::INFINITY),
                );
                if ui.button("Send message").clicked() {
                    let request = Request::Send {
                        from: "user".into(),
                        to: self.recipient.clone(),
                        body: self.draft.clone(),
                        artifact: None,
                    };
                    let result = self.hub.lock()
                        .map_err(|_| anyhow::anyhow!("Agent hub lock poisoned"))
                        .and_then(|mut hub| hub.handle(request));
                    match result {
                        Ok(_) => self.draft.clear(),
                        Err(error) => self.error = Some(error.to_string()),
                    }
                }
                if let Some(terminal) = self.terminals.get(self.active) {
                    let id = terminal.id.clone();
                    ui.horizontal_wrapped(|ui| {
                        ui.small(format!("Report {id}:"));
                        for state in [TaskState::Working, TaskState::Blocked, TaskState::Done, TaskState::Idle] {
                            if ui.small_button(state.to_string()).clicked() {
                                self.handle(Request::State { agent: id.clone(), state });
                            }
                        }
                    });
                }
                ui.separator();
                let history: Vec<_> = match self.hub.lock() {
                    Ok(hub) => hub.history.iter().cloned().collect(),
                    Err(_) => {
                        self.error = Some("Agent hub lock poisoned".into());
                        return;
                    }
                };
                egui::ScrollArea::vertical().id_salt("message-log")
                    .stick_to_bottom(true).show(ui, |ui| {
                        if history.is_empty() {
                            ui.colored_label(MUTED, "No messages yet. Agents can use:\n\"$AGENT_DECK_BIN\" list\n\"$AGENT_DECK_BIN\" send agent-1 'hello'\n\"$AGENT_DECK_BIN\" inbox");
                        }
                        for message in history {
                            ui.push_id(message.id, |ui| {
                                ui.label(RichText::new(format!(
                                    "#{}  {} -> {}", message.id, message.from, message.to,
                                )).small().color(ACCENT));
                                ui.label(&message.body);
                                if let Some(path) = &message.artifact {
                                    ui.monospace(path);
                                }
                                if ui.small_button("Copy context").clicked() {
                                    ui.ctx().copy_text(message.body.clone());
                                }
                                ui.separator();
                            });
                        }
                    });
            });
    }

    fn panels(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            if self.terminals.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label("Launch a shell or agent using the command bar.");
                });
                return;
            }
            let indices: Vec<_> = if self.maximized {
                vec![self.active]
            } else {
                (0..self.terminals.len()).collect()
            };
            let cols = if self.maximized {
                1
            } else {
                self.columns.min(indices.len())
            };
            let rows = indices.len().div_ceil(cols);
            let available = ui.available_rect_before_wrap();
            let gap = 8.0;
            let width = ((available.width() - gap * (cols - 1) as f32) / cols as f32).max(1.0);
            let height = ((available.height() - gap * (rows - 1) as f32) / rows as f32).max(1.0);
            for (position, index) in indices.into_iter().enumerate() {
                let origin = available.min
                    + Vec2::new(
                        (position % cols) as f32 * (width + gap),
                        (position / cols) as f32 * (height + gap),
                    );
                let rect = Rect::from_min_size(origin, Vec2::new(width, height));
                ui.scope_builder(
                    UiBuilder::new().id_salt(("panel", index)).max_rect(rect),
                    |ui| {
                        ui.set_clip_rect(rect.intersect(available));
                        ui.set_min_size(rect.size());
                        let mut close = false;
                        ui.horizontal(|ui| {
                            let terminal = &self.terminals[index];
                            if ui
                                .selectable_label(self.active == index, &terminal.id)
                                .clicked()
                            {
                                self.active = index;
                            }
                            let title = if !terminal.parser.callbacks().title.is_empty() {
                                terminal.parser.callbacks().title.as_str()
                            } else if terminal.command.is_empty() {
                                "shell"
                            } else {
                                &terminal.command
                            };
                            ui.add(
                                egui::Label::new(RichText::new(title).small().color(MUTED))
                                    .truncate(),
                            );
                            ui.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
                                close = ui.small_button("x").on_hover_text("Close panel").clicked();
                                if ui
                                    .small_button("Copy")
                                    .on_hover_text("Copy visible terminal text")
                                    .clicked()
                                {
                                    ui.ctx().copy_text(terminal.parser.screen().contents());
                                }
                            });
                        });
                        if close {
                            self.pending_close = Some(index);
                        }
                        if let Some(exit) = &self.terminals[index].exit {
                            ui.colored_label(MUTED, exit);
                        }
                        if let Some(error) = &self.terminals[index].error {
                            ui.colored_label(Color32::LIGHT_RED, error);
                        }
                        let response =
                            terminal_view(ui, &mut self.terminals[index], self.font_size);
                        if response.clicked() {
                            self.active = index;
                            response.request_focus();
                        }
                        if response.has_focus()
                            && self.pending_close.is_none()
                            && !self.confirm_quit
                        {
                            self.active = index;
                            ui.memory_mut(|m| {
                                m.set_focus_lock_filter(
                                    response.id,
                                    egui::EventFilter {
                                        tab: true,
                                        horizontal_arrows: true,
                                        vertical_arrows: true,
                                        escape: true,
                                    },
                                )
                            });
                            if self.terminals[index].exit.is_none() {
                                let events = ui.input(|i| i.events.clone());
                                for event in events {
                                    if matches!(event, egui::Event::Copy) {
                                        ui.ctx().copy_text(
                                            self.terminals[index].parser.screen().contents(),
                                        );
                                    } else if let Err(error) =
                                        self.terminals[index].input_event(&event)
                                    {
                                        self.error =
                                            Some(format!("Input not delivered: {error:#}"));
                                    }
                                }
                            }
                        }
                        let active = self.active == index;
                        ui.painter().rect_stroke(
                            rect,
                            4,
                            Stroke::new(
                                1.0,
                                if active {
                                    ACCENT
                                } else {
                                    Color32::from_gray(55)
                                },
                            ),
                            StrokeKind::Inside,
                        );
                    },
                );
            }
        });
    }

    fn close_dialog(&mut self, ctx: &egui::Context) {
        let Some(index) = self.pending_close else {
            return;
        };
        let terminal = &self.terminals[index];
        let mut close = terminal.drained();
        let mut cancel = false;
        if !close {
            egui::Modal::new(egui::Id::unique("close-panel")).show(ctx, |ui| {
                ui.heading(format!("Stop {}?", terminal.id));
                ui.label("Closing sends a termination signal to this panel's process.\nUnsaved work in the process may be lost.");
                ui.horizontal(|ui| {
                    close = ui.button("Stop and close").clicked();
                    cancel = ui.button("Cancel").clicked();
                });
            });
        }
        if close {
            match self.terminals[index].stop() {
                Ok(()) => {
                    let id = self.terminals[index].id.clone();
                    match self.hub.lock() {
                        Ok(mut hub) => hub.mark_exited(&id),
                        Err(_) => self.error = Some("Agent hub lock poisoned".into()),
                    }
                    self.terminals.remove(index);
                    self.active = self.active.min(self.terminals.len().saturating_sub(1));
                    self.pending_close = None;
                }
                Err(error) => {
                    self.error = Some(format!("Cannot stop panel: {error:#}"));
                    self.pending_close = None;
                }
            }
        } else if cancel {
            self.pending_close = None;
        }
    }

    fn quit_dialog(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.viewport().close_requested())
            && !self.allow_quit
            && self.terminals.iter().any(|t| t.exit.is_none())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.confirm_quit = true;
        }
        if self.confirm_quit {
            egui::Modal::new(egui::Id::unique("quit")).show(ctx, |ui| {
                ui.heading("Stop running agents and quit?");
                ui.label("This prototype has no background daemon.\nMessages are kept in memory; shared files stay on disk.");
                ui.horizontal(|ui| {
                    if ui.button("Stop and quit").clicked() {
                        self.allow_quit = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.button("Cancel").clicked() {
                        self.confirm_quit = false;
                    }
                });
            });
        }
    }
}

impl eframe::App for Deck {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if let Some(deadline) = self.quit_deadline {
            if Instant::now() >= deadline {
                self.allow_quit = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            }
        }
        for terminal in &mut self.terminals {
            if terminal.pump(ctx) {
                match self.hub.lock() {
                    Ok(mut hub) => hub.mark_exited(&terminal.id),
                    Err(_) => self.error = Some("Agent hub lock poisoned".into()),
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.toolbar(ui);
        self.footer(ui);
        self.messages(ui);
        self.panels(ui);
        self.close_dialog(ui.ctx());
        self.quit_dialog(ui.ctx());
    }
}

fn terminal_view(ui: &mut egui::Ui, terminal: &mut Terminal, font_size: f32) -> egui::Response {
    let font = FontId::monospace(font_size);
    let cell_width = ui.fonts_mut(|fonts| fonts.glyph_width(&font, 'M'));
    let cell_height = (font_size * 1.35).ceil();
    let (outer, response) = ui.allocate_exact_size(
        ui.available_size().max(Vec2::splat(1.0)),
        Sense::click_and_drag(),
    );
    let rect = outer.shrink(7.0);
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    ui.painter().rect_filled(outer, 3, terminal::BACKGROUND);
    let rows = (rect.height() / cell_height).floor().max(1.0) as u16;
    let cols = (rect.width() / cell_width).floor().max(1.0) as u16;
    if let Err(error) = terminal.resize(rows, cols) {
        terminal.error = Some(format!("Resize failed: {error:#}"));
    }
    if response.hovered() && terminal.exit.is_none() {
        forward_mouse(ui, terminal, rect, Vec2::new(cell_width, cell_height));
    }
    if response.hovered() {
        let delta = ui.input(|i| i.smooth_scroll_delta.y);
        if delta != 0.0 {
            terminal.scroll_remainder += delta / cell_height;
            let lines = terminal.scroll_remainder.trunc() as i32;
            terminal.scroll_remainder -= lines as f32;
            let screen = terminal.parser.screen();
            let modifiers = ui.input(|i| i.modifiers);
            if lines != 0
                && screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None
                && !modifiers.shift
                && terminal.exit.is_none()
            {
                let position = ui.input(|i| i.pointer.hover_pos()).unwrap_or(rect.min);
                let col = ((position.x - rect.left()) / cell_width).max(0.0) as u16;
                let row = ((position.y - rect.top()) / cell_height).max(0.0) as u16;
                let bytes = terminal::mouse_bytes(
                    screen.mouse_protocol_encoding(),
                    if lines > 0 { 64 } else { 65 },
                    col,
                    row,
                    false,
                    modifiers,
                );
                let bytes = bytes.repeat(lines.unsigned_abs().min(32) as usize);
                if let Err(error) = terminal.write(bytes) {
                    terminal.error = Some(format!("Mouse input failed: {error:#}"));
                }
            } else if lines != 0 && !screen.alternate_screen() {
                let offset = screen.scrollback();
                terminal.parser.screen_mut().set_scrollback(if lines > 0 {
                    offset.saturating_add(lines as usize)
                } else {
                    offset.saturating_sub(lines.unsigned_abs() as usize)
                });
            } else if lines != 0 && !modifiers.shift && terminal.exit.is_none() {
                let key = if lines > 0 {
                    Key::ArrowUp
                } else {
                    Key::ArrowDown
                };
                let event = egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                };
                for _ in 0..lines.unsigned_abs().min(32) {
                    if let Err(error) = terminal.input_event(&event) {
                        terminal.error = Some(format!("Scroll input failed: {error:#}"));
                        break;
                    }
                }
            }
        }
    }
    let screen = terminal.parser.screen();
    let (rows, cols) = screen.size();
    for row in 0..rows.get() {
        for col in 0..cols.get() {
            let Some(cell) = screen.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            let origin = rect.min + Vec2::new(col as f32 * cell_width, row as f32 * cell_height);
            let width = cell_width * if cell.is_wide() { 2.0 } else { 1.0 };
            let mut fg = terminal::color(cell.fgcolor(), terminal::FOREGROUND);
            let mut bg = terminal::color(cell.bgcolor(), terminal::BACKGROUND);
            if cell.inverse() {
                std::mem::swap(&mut fg, &mut bg);
            }
            if cell.dim() {
                fg = fg.gamma_multiply(0.6);
            }
            if bg != terminal::BACKGROUND {
                painter.rect_filled(
                    Rect::from_min_size(origin, Vec2::new(width, cell_height)),
                    0,
                    bg,
                );
            }
            if cell.has_contents() {
                painter.text(origin, Align2::LEFT_TOP, cell.contents(), font.clone(), fg);
            }
            if cell.underline() {
                painter.line_segment(
                    [
                        origin + Vec2::new(0.0, cell_height - 2.0),
                        origin + Vec2::new(width, cell_height - 2.0),
                    ],
                    Stroke::new(1.0, fg),
                );
            }
        }
    }
    if response.has_focus()
        && !screen.hide_cursor()
        && screen.scrollback() == 0
        && terminal.exit.is_none()
    {
        let (row, col) = screen.cursor_position();
        let origin = rect.min + Vec2::new(col as f32 * cell_width, row as f32 * cell_height);
        painter.rect_stroke(
            Rect::from_min_size(origin, Vec2::new(cell_width, cell_height)),
            0,
            Stroke::new(1.5, ACCENT),
            StrokeKind::Inside,
        );
    }
    response
}

fn forward_mouse(ui: &egui::Ui, terminal: &mut Terminal, rect: Rect, cell: Vec2) {
    use vt100::MouseProtocolMode as Mode;
    let mode = terminal.parser.screen().mouse_protocol_mode();
    if mode == Mode::None {
        return;
    }
    let encoding = terminal.parser.screen().mouse_protocol_encoding();
    let events = ui.input(|i| i.events.clone());
    for event in events {
        let (position, button, released, modifiers) = match event {
            egui::Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers,
            } => {
                if !pressed && mode == Mode::Press {
                    continue;
                }
                let button = match button {
                    egui::PointerButton::Primary => 0,
                    egui::PointerButton::Middle => 1,
                    egui::PointerButton::Secondary => 2,
                    _ => continue,
                };
                (pos, button, !pressed, modifiers)
            }
            egui::Event::PointerMoved(pos) => {
                let (button, modifiers) = ui.input(|i| {
                    (
                        if i.pointer.primary_down() {
                            0
                        } else if i.pointer.middle_down() {
                            1
                        } else if i.pointer.secondary_down() {
                            2
                        } else {
                            3
                        },
                        i.modifiers,
                    )
                });
                if mode != Mode::AnyMotion && !(mode == Mode::ButtonMotion && button != 3) {
                    continue;
                }
                (pos, button + 32, false, modifiers)
            }
            _ => continue,
        };
        if modifiers.shift || !rect.contains(position) {
            continue;
        }
        let col = ((position.x - rect.left()) / cell.x) as u16;
        let row = ((position.y - rect.top()) / cell.y) as u16;
        if let Err(error) = terminal.write(terminal::mouse_bytes(
            encoding, button, col, row, released, modifiers,
        )) {
            terminal.error = Some(format!("Mouse input failed: {error:#}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicking_a_panel_routes_keyboard_only_to_its_pty() {
        let directory = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let hub = Arc::new(Mutex::new(Hub::new(directory.path().into())));
        let server = Server::start(hub.clone(), ctx.clone()).unwrap();
        let mut deck = Deck {
            workspace: directory.path().into(),
            shared_dir: directory.path().into(),
            hub,
            server,
            terminals: Vec::new(),
            active: 0,
            next_agent: 1,
            command: String::new(),
            recipient: "all".into(),
            draft: String::new(),
            font_size: 14.0,
            columns: 2,
            maximized: false,
            show_messages: true,
            error: None,
            pending_close: None,
            confirm_quit: false,
            allow_quit: false,
            quit_deadline: None,
            gpu: "headless test".into(),
        };
        for _ in 0..2 {
            deck.spawn(
                "sh -c 'stty -echo; read line; printf \"UI:%s\" \"$line\"'".into(),
                &ctx,
            )
            .unwrap();
        }
        let draw = |deck: &mut Deck, events: Vec<egui::Event>| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(1420.0, 900.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    deck.toolbar(ui);
                    deck.footer(ui);
                    deck.messages(ui);
                    deck.panels(ui);
                },
            );
            let painted = !output.shapes.is_empty();
            output.textures_delta.clear();
            painted
        };
        assert!(draw(&mut deck, vec![]));
        let pos = egui::pos2(150.0, 180.0);
        for pressed in [true, false] {
            draw(
                &mut deck,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        deck.pending_close = Some(0);
        draw(&mut deck, vec![egui::Event::Text("must-not-leak".into())]);
        deck.pending_close = None;
        draw(
            &mut deck,
            vec![
                egui::Event::Text("keyboard-route".into()),
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while !deck.terminals[0].drained() && Instant::now() < deadline {
            for terminal in &mut deck.terminals {
                terminal.pump(&ctx);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(deck.error.is_none(), "{:?}", deck.error);
        assert!(
            deck.terminals[0]
                .parser
                .screen()
                .contents()
                .contains("UI:keyboard-route")
        );
        assert!(
            !deck.terminals[1]
                .parser
                .screen()
                .contents()
                .contains("keyboard-route")
        );
    }
}
