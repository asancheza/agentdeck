use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError};
use std::thread;

use anyhow::{Context, Result, ensure};
use eframe::egui::{self, Color32, Event, Key, Modifiers};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

const READ_SIZE: usize = 8192;
const FRAME_BUDGET: usize = 32;
pub const BACKGROUND: Color32 = Color32::from_rgb(15, 19, 28);
pub const FOREGROUND: Color32 = Color32::from_rgb(213, 221, 235);

enum Output {
    Bytes(Vec<u8>),
    Error(String),
    Eof,
}

#[derive(Default)]
pub struct Callbacks {
    replies: Vec<u8>,
    pub title: String,
}

impl vt100::Callbacks for Callbacks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = String::from_utf8_lossy(title).chars().take(120).collect();
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        first: Option<u8>,
        _: Option<u8>,
        params: &[&[u16]],
        command: char,
    ) {
        let param = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (first, command, param) {
            (None | Some(b'?'), 'n', 6) => {
                let (row, col) = screen.cursor_position();
                let prefix = if first == Some(b'?') { "?" } else { "" };
                self.replies
                    .extend_from_slice(format!("\x1b[{prefix}{};{}R", row + 1, col + 1).as_bytes());
            }
            (None, 'n', 5) => self.replies.extend_from_slice(b"\x1b[0n"),
            (None, 'c', 0) => self.replies.extend_from_slice(b"\x1b[?1;2c"),
            (Some(b'>'), 'c', 0) => self.replies.extend_from_slice(b"\x1b[>0;1;0c"),
            (None, 't', 18) => {
                let (rows, cols) = screen.size();
                self.replies
                    .extend_from_slice(format!("\x1b[8;{rows};{cols}t").as_bytes());
            }
            _ => {}
        }
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            [b"10", b"?"] => self
                .replies
                .extend_from_slice(b"\x1b]10;rgb:d5d5/dddd/ebeb\x1b\\"),
            [b"11", b"?"] => self
                .replies
                .extend_from_slice(b"\x1b]11;rgb:0f0f/1313/1c1c\x1b\\"),
            _ => {}
        }
    }
}

pub struct Terminal {
    pub id: String,
    pub command: String,
    pub parser: vt100::Parser<Callbacks>,
    pub exit: Option<String>,
    pub error: Option<String>,
    pub scroll_remainder: f32,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    input: Option<SyncSender<Vec<u8>>>,
    output: Receiver<Output>,
    size: (u16, u16),
    output_open: bool,
}

impl Terminal {
    pub fn spawn(
        id: String,
        command: String,
        workspace: &Path,
        shared: &Path,
        socket: &Path,
        ctx: egui::Context,
    ) -> Result<Self> {
        let pair = native_pty_system().openpty(PtySize::default())?;
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut builder = CommandBuilder::new(shell);
        if command.trim().is_empty() {
            builder.arg("-l");
        } else {
            builder.arg("-lc");
            builder.arg(&command);
        }
        builder.cwd(workspace);
        builder.env("TERM", "xterm-256color");
        builder.env("COLORTERM", "truecolor");
        builder.env("TERM_PROGRAM", "agentdeck");
        builder.env("AGENT_DECK_AGENT", &id);
        builder.env("AGENT_DECK_SOCKET", socket);
        builder.env("AGENT_DECK_SHARED", shared);
        builder.env("AGENT_DECK_WORKSPACE", workspace);
        builder.env("AGENT_DECK_BIN", std::env::current_exe()?);
        let mut reader = pair.master.try_clone_reader()?;
        let mut writer = pair.master.take_writer()?;
        let mut child = pair
            .slave
            .spawn_command(builder)
            .context("Cannot launch terminal command")?;
        drop(pair.slave);
        let (output_tx, output) = mpsc::sync_channel(128);
        let (input, input_rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let write_ctx = ctx.clone();
        let write_output = output_tx.clone();
        if let Err(error) = thread::Builder::new()
            .name(format!("{id}-input"))
            .spawn(move || {
                for bytes in input_rx {
                    if let Err(error) = writer.write_all(&bytes).and_then(|_| writer.flush()) {
                        if write_output
                            .send(Output::Error(format!("PTY write failed: {error}")))
                            .is_ok()
                        {
                            write_ctx.request_repaint();
                        }
                        break;
                    }
                }
            })
        {
            child.kill()?;
            child.wait()?;
            return Err(error.into());
        }
        if let Err(error) = thread::Builder::new()
            .name(format!("{id}-output"))
            .spawn(move || {
                let mut buffer = [0; READ_SIZE];
                loop {
                    let event = match reader.read(&mut buffer) {
                        Ok(0) => Output::Eof,
                        Ok(count) => Output::Bytes(buffer[..count].to_vec()),
                        Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                        // Linux PTYs report EIO when their slave side closes.
                        Err(error)
                            if cfg!(target_os = "linux") && error.raw_os_error() == Some(5) =>
                        {
                            Output::Eof
                        }
                        Err(error) => Output::Error(format!("PTY read failed: {error}")),
                    };
                    let done = !matches!(event, Output::Bytes(_));
                    if output_tx.send(event).is_err() {
                        break;
                    }
                    ctx.request_repaint();
                    if done {
                        break;
                    }
                }
            })
        {
            child.kill()?;
            child.wait()?;
            return Err(error.into());
        }
        Ok(Self {
            id,
            command,
            parser: vt100::Parser::new_with_callbacks(
                NonZeroU16::new(24).unwrap(),
                NonZeroU16::new(80).unwrap(),
                3000,
                Callbacks::default(),
            ),
            exit: None,
            error: None,
            scroll_remainder: 0.0,
            master: pair.master,
            child,
            input: Some(input),
            output,
            size: (24, 80),
            output_open: true,
        })
    }

    pub fn pump(&mut self, ctx: &egui::Context) -> bool {
        for index in 0..FRAME_BUDGET {
            match self.output.try_recv() {
                Ok(Output::Bytes(bytes)) => {
                    self.parser.process(&bytes);
                    let replies = std::mem::take(&mut self.parser.callbacks_mut().replies);
                    if !replies.is_empty()
                        && let Err(error) = self.write(replies)
                    {
                        self.error = Some(format!("Terminal query response failed: {error:#}"));
                    }
                }
                Ok(Output::Error(error)) => self.error = Some(error),
                Ok(Output::Eof) => self.output_open = false,
                Err(TryRecvError::Disconnected) => {
                    self.output_open = false;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
            if index + 1 == FRAME_BUDGET {
                ctx.request_repaint();
            }
        }
        if self.exit.is_none() {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.exit = Some(status.to_string());
                    self.input = None;
                    return true;
                }
                Ok(None) => {}
                Err(error) => self.error = Some(format!("Cannot inspect process: {error}")),
            }
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        false
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        let rows = rows.clamp(1, 500);
        let cols = cols.clamp(1, 1000);
        if self.size == (rows, cols) {
            return Ok(());
        }
        self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })?;
        self.parser.set_size(
            NonZeroU16::new(rows).unwrap(),
            NonZeroU16::new(cols).unwrap(),
        );
        self.size = (rows, cols);
        Ok(())
    }

    pub fn write(&mut self, bytes: Vec<u8>) -> Result<()> {
        ensure!(
            bytes.len() <= 64 * 1024,
            "Input exceeds 64 KiB; paste a smaller block"
        );
        self.input
            .as_ref()
            .context("Terminal has exited")?
            .try_send(bytes)
            .context("Terminal input busy or disconnected; input was not sent")?;
        self.parser.screen_mut().set_scrollback(0);
        Ok(())
    }

    pub fn input_event(&mut self, event: &Event) -> Result<()> {
        if let Some(bytes) = encode_event(event, self.parser.screen()) {
            self.write(bytes)?;
        }
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        if self.exit.is_none() {
            // Kill and reap the exact child owned by this panel.
            if self.child.try_wait()?.is_none() {
                self.child.kill()?;
            }
            self.exit = Some(self.child.wait()?.to_string());
            self.input = None;
        }
        Ok(())
    }

    pub fn drained(&self) -> bool {
        self.exit.is_some() && !self.output_open
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("Cannot stop {}: {error:#}", self.id);
        }
    }
}

pub fn encode_event(event: &Event, screen: &vt100::Screen) -> Option<Vec<u8>> {
    match event {
        Event::Text(text) | Event::Ime(egui::ImeEvent::Commit(text)) => {
            Some(text.as_bytes().to_vec())
        }
        Event::Paste(text) => {
            let text = text.replace('\x1b', "");
            Some(if screen.bracketed_paste() {
                format!("\x1b[200~{text}\x1b[201~").into_bytes()
            } else {
                text.replace("\r\n", "\n").replace('\n', "\r").into_bytes()
            })
        }
        Event::Key {
            key,
            pressed: true,
            modifiers,
            ..
        } => encode_key(*key, *modifiers, screen.application_cursor()),
        _ => None,
    }
}

fn encode_key(key: Key, mods: Modifiers, application_cursor: bool) -> Option<Vec<u8>> {
    if mods.mac_cmd {
        return None;
    }
    if mods.ctrl {
        let name = key.name();
        if name.len() == 1 && name.as_bytes()[0].is_ascii_alphabetic() {
            let byte = name.as_bytes()[0].to_ascii_uppercase() - b'@';
            return Some(if mods.alt { vec![27, byte] } else { vec![byte] });
        }
        let control = match key {
            Key::Space | Key::Num2 => Some(0),
            Key::OpenBracket => Some(27),
            Key::Backslash => Some(28),
            Key::CloseBracket => Some(29),
            Key::Num6 => Some(30),
            Key::Minus | Key::Slash => Some(31),
            Key::Backspace => Some(8),
            _ => None,
        };
        if let Some(byte) = control {
            return Some(vec![byte]);
        }
    }
    let modifier = 1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.ctrl);
    let cursor = match key {
        Key::ArrowUp => Some('A'),
        Key::ArrowDown => Some('B'),
        Key::ArrowRight => Some('C'),
        Key::ArrowLeft => Some('D'),
        Key::Home => Some('H'),
        Key::End => Some('F'),
        _ => None,
    };
    if let Some(code) = cursor {
        return Some(if modifier > 1 {
            format!("\x1b[1;{modifier}{code}").into_bytes()
        } else if application_cursor {
            format!("\x1bO{code}").into_bytes()
        } else {
            format!("\x1b[{code}").into_bytes()
        });
    }
    let tilde = match key {
        Key::Insert => Some(2),
        Key::Delete => Some(3),
        Key::PageUp => Some(5),
        Key::PageDown => Some(6),
        Key::F5 => Some(15),
        Key::F6 => Some(17),
        Key::F7 => Some(18),
        Key::F8 => Some(19),
        Key::F9 => Some(20),
        Key::F10 => Some(21),
        Key::F11 => Some(23),
        Key::F12 => Some(24),
        _ => None,
    };
    if let Some(code) = tilde {
        return Some(if modifier > 1 {
            format!("\x1b[{code};{modifier}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        });
    }
    let mut bytes = match key {
        Key::Enter => vec![b'\r'],
        Key::Tab if mods.shift => b"\x1b[Z".to_vec(),
        Key::Tab => vec![b'\t'],
        Key::Backspace => vec![127],
        Key::Escape => vec![27],
        Key::F1 => b"\x1bOP".to_vec(),
        Key::F2 => b"\x1bOQ".to_vec(),
        Key::F3 => b"\x1bOR".to_vec(),
        Key::F4 => b"\x1bOS".to_vec(),
        _ => return None,
    };
    if mods.alt {
        bytes.insert(0, 27);
    }
    Some(bytes)
}

pub fn color(color: vt100::Color, default: Color32) -> Color32 {
    match color {
        vt100::Color::Default => default,
        vt100::Color::Rgb(r, g, b) => Color32::from_rgb(r, g, b),
        vt100::Color::Idx(index) => {
            const ANSI: [[u8; 3]; 16] = [
                [29, 34, 46],
                [240, 110, 117],
                [137, 209, 133],
                [238, 204, 119],
                [122, 162, 247],
                [187, 154, 247],
                [112, 211, 221],
                [213, 221, 235],
                [97, 106, 126],
                [255, 139, 146],
                [173, 235, 169],
                [255, 224, 153],
                [157, 189, 255],
                [212, 184, 255],
                [154, 235, 243],
                [247, 249, 255],
            ];
            let [r, g, b] = if index < 16 {
                ANSI[index as usize]
            } else if index < 232 {
                let index = index - 16;
                let component = |c: u8| if c == 0 { 0 } else { 55 + c * 40 };
                [
                    component(index / 36),
                    component(index / 6 % 6),
                    component(index % 6),
                ]
            } else {
                [8 + (index - 232) * 10; 3]
            };
            Color32::from_rgb(r, g, b)
        }
    }
}

pub fn mouse_bytes(
    encoding: vt100::MouseProtocolEncoding,
    button: u8,
    col: u16,
    row: u16,
    released: bool,
    mods: Modifiers,
) -> Vec<u8> {
    let button =
        button + 4 * u8::from(mods.shift) + 8 * u8::from(mods.alt) + 16 * u8::from(mods.ctrl);
    match encoding {
        vt100::MouseProtocolEncoding::Sgr => format!(
            "\x1b[<{button};{};{}{}",
            col.saturating_add(1),
            row.saturating_add(1),
            if released { 'm' } else { 'M' }
        )
        .into_bytes(),
        vt100::MouseProtocolEncoding::Default | vt100::MouseProtocolEncoding::Utf8 => {
            let button = if released { (button & !3) | 3 } else { button };
            let mut bytes = b"\x1b[M".to_vec();
            bytes.push(button + 32);
            if encoding == vt100::MouseProtocolEncoding::Utf8 {
                for coordinate in [col, row] {
                    let c = char::from_u32(u32::from(coordinate.min(2014)) + 33).unwrap();
                    bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
                }
            } else {
                bytes.extend_from_slice(&[(col.min(222) + 33) as u8, (row.min(222) + 33) as u8]);
            }
            bytes
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_modes_control_keys_and_safe_paste() {
        let mut parser = vt100::Parser::default();
        assert_eq!(encode_key(Key::C, Modifiers::CTRL, false).unwrap(), [3]);
        assert_eq!(
            encode_key(Key::ArrowUp, Modifiers::NONE, true).unwrap(),
            b"\x1bOA"
        );
        assert_eq!(
            encode_key(Key::ArrowLeft, Modifiers::CTRL, false).unwrap(),
            b"\x1b[1;5D"
        );
        parser.process(b"\x1b[?2004h");
        assert_eq!(
            encode_event(&Event::Paste("hi\x1b[201~\nthere".into()), parser.screen()).unwrap(),
            b"\x1b[200~hi[201~\nthere\x1b[201~"
        );
    }

    #[test]
    fn mouse_coordinates_modifiers_and_release() {
        assert_eq!(
            mouse_bytes(
                vt100::MouseProtocolEncoding::Sgr,
                0,
                9,
                3,
                true,
                Modifiers::CTRL
            ),
            b"\x1b[<16;10;4m",
        );
        assert_eq!(
            mouse_bytes(
                vt100::MouseProtocolEncoding::Default,
                0,
                0,
                0,
                false,
                Modifiers::NONE
            ),
            b"\x1b[M !!",
        );
    }

    #[test]
    fn parser_handles_split_queries_colors_and_wide_cells() {
        let mut parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(10).unwrap(),
            NonZeroU16::new(40).unwrap(),
            10,
            Callbacks::default(),
        );
        parser.process(b"\x1b[38;2;12;34;56mhello\x1b[");
        parser.process(b"6n");
        assert_eq!(parser.callbacks().replies, b"\x1b[1;6R");
        assert_eq!(
            parser.screen().cell(0, 0).unwrap().fgcolor(),
            vt100::Color::Rgb(12, 34, 56)
        );
        parser.process("界".as_bytes());
        assert!(parser.screen().cell(0, 5).unwrap().is_wide());
        assert!(parser.screen().cell(0, 6).unwrap().is_wide_continuation());
        parser.process(b"\x1b[?1049hOTHER\x1b[?1049l");
        assert!(parser.screen().contents().contains("hello"));
    }

    #[test]
    fn real_pty_environment_resize_input_and_exit() {
        let temp = tempfile::tempdir().unwrap();
        let ctx = egui::Context::default();
        let mut terminal = Terminal::spawn(
            "agent-test".into(),
            "sh -c 'read line; printf \"RESULT:%s:%s:\" \"$AGENT_DECK_AGENT\" \"$line\"; stty size'".into(),
            temp.path(), temp.path(), &temp.path().join("bus.sock"), ctx.clone(),
        ).unwrap();
        terminal.resize(31, 97).unwrap();
        terminal.write(b"hello\r".to_vec()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !terminal.drained() && std::time::Instant::now() < deadline {
            terminal.pump(&ctx);
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(terminal.drained(), "PTY did not exit: {:?}", terminal.error);
        assert!(terminal.error.is_none(), "{:?}", terminal.error);
        let contents = terminal.parser.screen().contents();
        assert!(
            contents.contains("RESULT:agent-test:hello:31 97"),
            "{contents}"
        );
    }
}
