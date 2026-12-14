mod history;
mod managed;
mod project;
mod rex;
mod storage;
mod ui;

use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "ma",
    version,
    about = "Chat with local coding agents and browse remote agents"
)]
struct Cli {
    /// Select a remote Rex host by label
    #[arg(short = 'H', long, global = true)]
    host: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Start a managed Pi session
    New {
        /// Project directory (defaults to the current directory)
        #[arg(long, default_value = ".")]
        cwd: std::path::PathBuf,
    },
    #[command(hide = true)]
    PiWorker { id: String },
    #[command(hide = true)]
    AgentTools {
        socket: std::path::PathBuf,
        #[arg(long)]
        context: bool,
        #[arg(long)]
        tasks: bool,
        #[arg(long)]
        call: bool,
    },
    #[command(hide = true)]
    ModelWorker {
        #[arg(value_enum)]
        agent: Agent,
        id: String,
        provider: String,
        model: String,
    },
    /// List live agents without opening the terminal UI
    Ls,
    /// Interrupt and stop one local Maestro worker after confirmation
    Kill {
        /// Full worker:<uuid> from ma ls
        id: String,
    },
    /// Print history by local worker ID, or by saved conversation UUID with --agent
    Show {
        /// Read a saved conversation in the current project without contacting Rex
        #[arg(short, long, value_enum)]
        agent: Option<Agent>,
        id: String,
    },
    /// List configured Rex hosts
    Hosts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Agent {
    Pi,
    Claude,
    Codex,
    #[value(name = "agy")]
    Antigravity,
}

impl Agent {
    const LOCAL: [Self; 4] = [Self::Pi, Self::Codex, Self::Claude, Self::Antigravity];

    fn history_note(self) -> &'static str {
        if self == Self::Antigravity {
            "Live diffs will be lost."
        } else {
            "Saved history stays."
        }
    }

    fn stopped_note(self) -> &'static str {
        if self == Self::Antigravity {
            "Live diffs closed."
        } else {
            "Saved history kept."
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Pi => "pi",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "agy",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Pi => "Pi",
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
        }
    }
}

#[derive(Clone)]
struct Session {
    location: String,
    managed_pid: Option<u32>,
    model: Option<managed::Model>,
    permissions: Option<managed::Permissions>,
    agent: Agent,
    group: String,
    cwd: String,
    state: String,
    host_id: Option<String>,
    conversation_id: Option<String>,
}

struct Message {
    author: &'static str,
    text: String,
}

impl Session {
    fn locate(&self, sessions: &[Session]) -> Option<usize> {
        sessions.iter().position(|s| self.same_target(s))
    }

    fn same_target(&self, other: &Self) -> bool {
        self.location == other.location
            && self.managed_pid == other.managed_pid
            && self.agent == other.agent
            && self.host_id == other.host_id
            && self.conversation_id == other.conversation_id
            && self.cwd == other.cwd
    }

    fn key(&self) -> Option<String> {
        let host = self.host_id.as_deref().filter(|s| !s.is_empty())?;
        let id = self.conversation_id.as_deref()?;
        let source = if self.managed_pid.is_some() {
            "worker"
        } else {
            "rex"
        };
        Some(format!("{source}:{host}:{}:{id}", self.agent.id()))
    }

    fn history(&self, host: Option<&str>) -> anyhow::Result<history::History> {
        if host.is_some() {
            anyhow::bail!("Remote transcript access is not available yet");
        }
        let Some(id) = &self.conversation_id else {
            anyhow::bail!("No matching trusted {} resume ID", self.agent.label());
        };
        if self.agent == Agent::Antigravity {
            return Ok(history::History::live(
                id,
                &self.cwd,
                managed::transcript(self, 0)?,
            ));
        }
        history::read(self.agent, id, &self.cwd)
    }
}

#[derive(Default)]
struct Snapshot {
    sessions: Vec<Session>,
    skipped: usize,
}

fn discover(host: Option<&str>) -> io::Result<Snapshot> {
    match host {
        None => managed::discover(),
        Some(_) => rex::discover(host),
    }
}

fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn plain_lines(text: &str) -> String {
    text.lines().map(plain).collect::<Vec<_>>().join("\n")
}

fn is_conversation_id(id: &str) -> bool {
    id.split('-').map(str::len).eq([8, 4, 4, 4, 12])
        && id.bytes().all(|c| c == b'-' || c.is_ascii_hexdigit())
}

fn show(mut history: history::History) -> io::Result<()> {
    let mut out = io::stdout().lock();
    for pos in 0..history.len {
        let message = history.message(pos).map_err(io::Error::other)?;
        writeln!(out, "{}: {}\n", message.author, message.text)?;
    }
    Ok(())
}

fn run(cli: Cli) -> io::Result<()> {
    if let Some(Command::Show {
        agent: Some(agent),
        id,
    }) = &cli.command
    {
        if cli.host.is_some() {
            return Err(io::Error::other("Saved conversations are local only"));
        }
        if !is_conversation_id(id) {
            return Err(io::Error::other("Use a full conversation UUID"));
        }
        let cwd = std::env::current_dir()?;
        let cwd = cwd
            .to_str()
            .ok_or_else(|| io::Error::other("Non-UTF-8 project directory"))?;
        return show(history::read(*agent, id, cwd).map_err(io::Error::other)?);
    }
    if matches!(cli.command, Some(Command::Hosts)) {
        return rex::hosts();
    }
    match &cli.command {
        Some(Command::Kill { id }) => {
            if cli.host.is_some() {
                return Err(io::Error::other(
                    "Only local Maestro workers can be stopped",
                ));
            }
            let target = managed::stop_target(id).map_err(io::Error::other)?;
            eprintln!(
                "Stop {} · {} · {}?",
                target.agent.label(),
                target.cwd,
                target.location
            );
            eprint!(
                "Interrupt work and force-stop if needed. {} Type yes to stop [Keep running]: ",
                target.agent.history_note()
            );
            io::stderr().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            if answer.trim().eq_ignore_ascii_case("yes") {
                managed::stop(&target).map_err(io::Error::other)?;
                println!("Stopped {id}. {}", target.agent.stopped_note());
            }
            return Ok(());
        }
        Some(Command::New { cwd }) => {
            let cwd = project::resolve(cwd).map_err(io::Error::other)?;
            let session = managed::launch(cli.host.as_deref(), &cwd).map_err(io::Error::other)?;
            println!("{}", session.location);
            return Ok(());
        }
        Some(Command::ModelWorker {
            agent,
            id,
            provider,
            model,
        }) => {
            let model = managed::Model {
                provider: provider.clone(),
                id: model.clone(),
                effort: None,
            };
            return match agent {
                Agent::Codex => managed::serve_codex(id, model),
                Agent::Claude => managed::serve_claude(id, model),
                Agent::Antigravity => managed::serve_antigravity(id, model),
                _ => Err(anyhow::anyhow!("Unsupported worker")),
            }
            .map_err(io::Error::other);
        }
        Some(Command::AgentTools {
            socket,
            context,
            tasks,
            call,
        }) => {
            return managed::serve_tools(socket, *context, *tasks, *call).map_err(io::Error::other);
        }
        Some(Command::PiWorker { id }) => {
            return managed::serve(id).map_err(io::Error::other);
        }
        _ => {}
    }
    if cli.command.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal() {
        return ui::run(Snapshot::default(), cli.host.as_deref());
    }
    let snapshot = discover(cli.host.as_deref())?;
    if snapshot.skipped > 0 {
        eprintln!(
            "Skipped {} unavailable or ambiguous targets",
            snapshot.skipped
        );
    }
    if let Some(Command::Show { id, .. }) = cli.command {
        let session = snapshot
            .sessions
            .iter()
            .find(|s| s.location == id)
            .ok_or_else(|| {
                io::Error::other("Worker not found. Use the full worker ID from ma ls")
            })?;
        return show(
            session
                .history(cli.host.as_deref())
                .map_err(io::Error::other)?,
        );
    }
    println!("AGENT\tSTATE\tSESSION\tDIRECTORY\tLOCATION\tCONVERSATION");
    for s in snapshot.sessions {
        println!(
            "{}\t{}\t{}\t{}\t{}\t{}",
            s.agent.label(),
            s.state,
            s.group,
            s.cwd,
            s.location,
            s.conversation_id.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ma: {}", plain(&e.to_string()));
            ExitCode::FAILURE
        }
    }
}
