use std::collections::{BTreeMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

const MAX_FRAME: u64 = 64 * 1024;
const MAX_INBOX: usize = 256;
const INBOX_BATCH: usize = 32;
const MAX_HISTORY: usize = 1000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    #[default]
    Idle,
    Working,
    Blocked,
    Done,
}

impl std::fmt::Display for TaskState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", format!("{self:?}").to_lowercase())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub command: String,
    pub state: TaskState,
    pub running: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Message {
    pub id: u64,
    pub timestamp: u64,
    pub from: String,
    pub to: String,
    pub body: String,
    pub artifact: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    List,
    Send {
        from: String,
        to: String,
        body: String,
        artifact: Option<String>,
    },
    Inbox {
        agent: String,
        peek: bool,
    },
    State {
        agent: String,
        state: TaskState,
    },
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_dir: Option<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub agents: Vec<Agent>,
    #[serde(default)]
    pub messages: Vec<Message>,
}

struct Mailbox {
    agent: Agent,
    messages: VecDeque<Message>,
}

pub struct Hub {
    mailboxes: BTreeMap<String, Mailbox>,
    pub history: VecDeque<Message>,
    shared_dir: PathBuf,
    next_message: u64,
}

pub type SharedHub = Arc<Mutex<Hub>>;

impl Hub {
    pub fn new(shared_dir: PathBuf) -> Self {
        Self {
            mailboxes: BTreeMap::new(),
            history: VecDeque::new(),
            shared_dir,
            next_message: 1,
        }
    }

    pub fn register(&mut self, agent: Agent) {
        self.mailboxes.insert(
            agent.id.clone(),
            Mailbox {
                agent,
                messages: VecDeque::new(),
            },
        );
    }

    pub fn agents(&self) -> Vec<Agent> {
        self.mailboxes.values().map(|m| m.agent.clone()).collect()
    }

    pub fn mark_exited(&mut self, id: &str) {
        if let Some(mailbox) = self.mailboxes.get_mut(id) {
            mailbox.agent.running = false;
        }
    }

    pub fn handle(&mut self, request: Request) -> Result<Response> {
        let mut response = Response {
            ok: true,
            ..Default::default()
        };
        match request {
            Request::List => {
                response.agents = self.agents();
                response.shared_dir = Some(self.shared_dir.clone());
            }
            Request::State { agent, state } => {
                let mailbox = self.mailboxes.get_mut(&agent).context("Unknown agent")?;
                let agent = &mut mailbox.agent;
                ensure!(agent.running, "Agent has exited");
                agent.state = state;
            }
            Request::Inbox { agent, peek } => {
                let mailbox = self.mailboxes.get_mut(&agent).context("Unknown agent")?;
                response.messages = if peek {
                    mailbox.messages.iter().take(INBOX_BATCH).cloned().collect()
                } else {
                    let count = mailbox.messages.len().min(INBOX_BATCH);
                    mailbox.messages.drain(..count).collect()
                };
            }
            Request::Send {
                from,
                to,
                body,
                artifact,
            } => {
                ensure!(
                    from == "user" || self.mailboxes.contains_key(&from),
                    "Unknown sender"
                );
                ensure!(!body.trim().is_empty(), "Message must not be empty");
                ensure!(body.len() <= 16 * 1024, "Message exceeds 16 KiB");
                ensure!(
                    artifact.as_ref().is_none_or(|a| a.len() <= 4096),
                    "Artifact path too long"
                );
                let recipients: Vec<_> = self
                    .mailboxes
                    .iter()
                    .filter(|(id, m)| {
                        m.agent.running
                            && if to == "all" {
                                **id != from
                            } else {
                                **id == to
                            }
                    })
                    .map(|(id, _)| id.clone())
                    .collect();
                ensure!(!recipients.is_empty(), "No running recipients match '{to}'");
                ensure!(
                    recipients
                        .iter()
                        .all(|id| self.mailboxes[id].messages.len() < MAX_INBOX),
                    "Recipient inbox full; read it with 'agentdeck inbox' first"
                );
                let message = Message {
                    id: self.next_message,
                    timestamp: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
                    from,
                    to,
                    body,
                    artifact,
                };
                self.next_message += 1;
                for id in recipients {
                    self.mailboxes
                        .get_mut(&id)
                        .context("Recipient disappeared")?
                        .messages
                        .push_back(message.clone());
                }
                if self.history.len() == MAX_HISTORY {
                    self.history.pop_front();
                }
                self.history.push_back(message.clone());
                response.messages.push(message);
            }
        }
        Ok(response)
    }
}

pub struct Server {
    pub path: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    _directory: tempfile::TempDir,
}

impl Server {
    pub fn start(hub: SharedHub, ctx: eframe::egui::Context) -> Result<Self> {
        // A private, short /tmp path avoids Unix socket path limits on macOS.
        let directory = tempfile::Builder::new()
            .prefix("agentdeck-")
            .tempdir_in("/tmp")?;
        let path = directory.path().join("bus.sock");
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let thread = thread::Builder::new()
            .name("agent-bus".into())
            .spawn(move || {
                while !stopping.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            if let Err(error) = serve_connection(&mut stream, &hub) {
                                eprintln!("Agent bus: {error:#}");
                            }
                            ctx.request_repaint();
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(10));
                        }
                        Err(error) => {
                            eprintln!("Agent bus accept failed: {error}");
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            path,
            stop,
            thread: Some(thread),
            _directory: directory,
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            eprintln!("Agent bus thread panicked during shutdown");
        }
    }
}

fn read_frame(stream: &mut UnixStream) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    BufReader::new(stream.take(MAX_FRAME + 1)).read_until(b'\n', &mut bytes)?;
    ensure!(bytes.len() as u64 <= MAX_FRAME, "IPC frame exceeds 64 KiB");
    ensure!(bytes.last() == Some(&b'\n'), "Incomplete IPC frame");
    Ok(bytes)
}

fn serve_connection(stream: &mut UnixStream, hub: &SharedHub) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_millis(300)))?;
    stream.set_write_timeout(Some(Duration::from_millis(300)))?;
    let result = (|| {
        let bytes = read_frame(stream)?;
        let request = serde_json::from_slice(&bytes)?;
        hub.lock()
            .map_err(|_| anyhow::anyhow!("Agent hub lock poisoned"))?
            .handle(request)
    })();
    let response = match result {
        Ok(response) => response,
        Err(error) => Response {
            error: Some(format!("{error:#}")),
            ..Default::default()
        },
    };
    let mut bytes = serde_json::to_vec(&response)?;
    bytes.push(b'\n');
    stream.write_all(&bytes)?;
    Ok(())
}

pub fn call(socket: &Path, request: &Request) -> Result<Response> {
    let mut stream = UnixStream::connect(socket)
        .with_context(|| format!("Cannot connect to {}", socket.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    let bytes = serde_json::to_vec(request)?;
    ensure!(
        bytes.len() < MAX_FRAME as usize,
        "IPC request exceeds 64 KiB"
    );
    stream.write_all(&bytes)?;
    stream.write_all(b"\n")?;
    // Batches also fit when every message character needs JSON escaping.
    let mut reply = Vec::new();
    BufReader::new(stream.take(8 * 1024 * 1024 + 1)).read_until(b'\n', &mut reply)?;
    ensure!(reply.len() <= 8 * 1024 * 1024, "IPC reply too large");
    ensure!(reply.last() == Some(&b'\n'), "Incomplete IPC reply");
    let response: Response = serde_json::from_slice(&reply)?;
    if !response.ok {
        bail!(
            "{}",
            response.error.as_deref().unwrap_or("Unknown bus error")
        );
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub() -> Hub {
        let mut hub = Hub::new(PathBuf::from("/tmp/shared"));
        for id in ["agent-1", "agent-2", "agent-3"] {
            hub.register(Agent {
                id: id.into(),
                command: "sh".into(),
                state: TaskState::Idle,
                running: true,
            });
        }
        hub
    }

    fn send(from: &str, to: &str) -> Request {
        Request::Send {
            from: from.into(),
            to: to.into(),
            body: "Review contracts/auth.json".into(),
            artifact: Some("contracts/auth.json".into()),
        }
    }

    #[test]
    fn directed_delivery_peek_and_acknowledgement() {
        let mut hub = hub();
        hub.handle(send("agent-1", "agent-2")).unwrap();
        for peek in [true, false] {
            let reply = hub
                .handle(Request::Inbox {
                    agent: "agent-2".into(),
                    peek,
                })
                .unwrap();
            assert_eq!(reply.messages.len(), 1);
            assert_eq!(
                reply.messages[0].artifact.as_deref(),
                Some("contracts/auth.json")
            );
        }
        assert!(
            hub.handle(Request::Inbox {
                agent: "agent-2".into(),
                peek: false
            })
            .unwrap()
            .messages
            .is_empty()
        );
        assert!(
            hub.handle(Request::Inbox {
                agent: "agent-3".into(),
                peek: false
            })
            .unwrap()
            .messages
            .is_empty()
        );
    }

    #[test]
    fn broadcast_is_atomic_when_a_recipient_is_full() {
        let mut hub = hub();
        for _ in 0..MAX_INBOX {
            hub.handle(send("agent-1", "agent-2")).unwrap();
        }
        assert!(hub.handle(send("agent-1", "all")).is_err());
        assert!(hub.mailboxes["agent-3"].messages.is_empty());
        for _ in 0..MAX_INBOX.div_ceil(INBOX_BATCH) {
            hub.handle(Request::Inbox {
                agent: "agent-2".into(),
                peek: false,
            })
            .unwrap();
        }
        hub.mark_exited("agent-3");
        hub.handle(send("agent-1", "all")).unwrap();
        assert_eq!(hub.mailboxes["agent-2"].messages.len(), 1);
        assert!(hub.mailboxes["agent-1"].messages.is_empty());
        assert!(hub.mailboxes["agent-3"].messages.is_empty());
        assert!(hub.handle(send("agent-1", "missing")).is_err());
    }

    #[test]
    fn socket_roundtrip_and_malformed_request_recovery() {
        let hub = Arc::new(Mutex::new(hub()));
        let server = Server::start(hub, Default::default()).unwrap();
        assert_eq!(call(&server.path, &Request::List).unwrap().agents.len(), 3);
        let mut stream = UnixStream::connect(&server.path).unwrap();
        stream.write_all(b"{broken}\n").unwrap();
        let response: Response = serde_json::from_slice(&read_frame(&mut stream).unwrap()).unwrap();
        assert!(!response.ok);
        assert!(response.error.is_some());
        call(&server.path, &send("agent-1", "agent-2")).unwrap();
        assert!(call(&server.path, &send("agent-1", "missing")).is_err());
        let path = server.path.clone();
        drop(server);
        assert!(!path.exists());
    }

    #[test]
    fn inbox_batches_fit_transport_even_with_escaped_content() {
        let mut hub = hub();
        for _ in 0..INBOX_BATCH + 1 {
            hub.handle(Request::Send {
                from: "user".into(),
                to: "agent-1".into(),
                body: "\x01".repeat(16 * 1024),
                artifact: Some("\x02".repeat(4096)),
            })
            .unwrap();
        }
        let server = Server::start(Arc::new(Mutex::new(hub)), Default::default()).unwrap();
        let read = || {
            call(
                &server.path,
                &Request::Inbox {
                    agent: "agent-1".into(),
                    peek: false,
                },
            )
            .unwrap()
        };
        assert_eq!(read().messages.len(), INBOX_BATCH);
        assert_eq!(read().messages.len(), 1);
        assert!(read().messages.is_empty());
    }
}
