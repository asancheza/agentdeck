mod app;
mod hub;
mod terminal;

use std::io::Write;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about = "GPU terminal workspace for collaborating CLI agents")]
struct Cli {
    /// Workspace for new terminals and shared files.
    #[arg(long, default_value = ".")]
    workspace: PathBuf,
    /// Start one terminal per command. Repeat for multiple agents.
    #[arg(long = "agent")]
    agents: Vec<String>,
    /// Close cleanly after N seconds (useful for startup checks).
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=86400))]
    quit_after: Option<u64>,
    /// Override AGENT_DECK_SOCKET when using a CLI subcommand.
    #[arg(long, env = "AGENT_DECK_SOCKET")]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// List agents, their states, and shared workspace paths.
    List,
    /// Deliver a message to an agent ID, or "all". Does not type into its PTY.
    Send {
        to: String,
        message: String,
        #[arg(long, env = "AGENT_DECK_AGENT", default_value = "user")]
        from: String,
    },
    /// Read and acknowledge your inbox. Use --peek to leave messages unread.
    Inbox {
        #[arg(long, env = "AGENT_DECK_AGENT")]
        agent: String,
        #[arg(long)]
        peek: bool,
    },
    /// Explicitly report a task state; no state is inferred from terminal output.
    State {
        #[arg(value_enum)]
        state: hub::TaskState,
        #[arg(long, env = "AGENT_DECK_AGENT")]
        agent: String,
    },
    /// Copy a file into shared storage and optionally notify another agent.
    Share {
        file: PathBuf,
        #[arg(long)]
        to: Option<String>,
        #[arg(long, env = "AGENT_DECK_AGENT", default_value = "user")]
        from: String,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let Some(action) = cli.command else {
        return app::run(cli.workspace, cli.agents, cli.quit_after);
    };
    let socket = cli
        .socket
        .context("Run this command inside an agentdeck panel, or pass --socket PATH")?;
    let request = match action {
        Action::List => hub::Request::List,
        Action::Send { to, message, from } => hub::Request::Send {
            from,
            to,
            body: message,
            artifact: None,
        },
        Action::Inbox { agent, peek } => hub::Request::Inbox { agent, peek },
        Action::State { state, agent } => hub::Request::State { agent, state },
        Action::Share { file, to, from } => {
            let info = hub::call(&socket, &hub::Request::List)?;
            let shared = info
                .shared_dir
                .context("Server did not return shared_dir")?;
            let mut source = std::fs::File::open(&file)
                .with_context(|| format!("Cannot open {}", file.display()))?;
            if !source.metadata()?.is_file() {
                bail!("Only regular files can be shared");
            }
            let name = file.file_name().context("File needs a name")?;
            let mut target = tempfile::Builder::new()
                .prefix("artifact-")
                .suffix(&format!("-{}", name.to_string_lossy()))
                .tempfile_in(shared)?;
            std::io::copy(&mut source, &mut target)?;
            target.flush()?;
            let (_, path) = target.keep()?;
            if let Some(to) = to {
                let response = hub::call(
                    &socket,
                    &hub::Request::Send {
                        from,
                        to,
                        body: format!("Shared artifact: {}", path.display()),
                        artifact: Some(path.display().to_string()),
                    },
                )
                .with_context(|| {
                    format!("File saved at {}, but notification failed", path.display())
                })?;
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                println!("{}", path.display());
            }
            return Ok(());
        }
    };
    let response = hub::call(&socket, &request)?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    Ok(())
}
