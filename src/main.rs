// Allow dead code during early development -- modules are defined but not yet
// wired into the binary entry point.
#![allow(dead_code)]

mod client;
mod config;
mod escape;
mod integrate;
mod log_file;
mod mail_render;
mod paths;
mod protocol;
mod relay;
mod screen;
mod server;
mod shell_word;

use std::collections::HashMap;
use std::os::unix::process::CommandExt;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use crossterm::event::{KeyEventKind, MouseButton, MouseEventKind};
use futures::StreamExt;

use crate::client::editor::copy_to_clipboard;
use crate::client::input::{
    AgentSwitchOverlay, FolderSelectOverlay, InputAction, InputHandler, LayoutTarget, Mode,
    RenameTarget, SessionSwitchOverlay, SidebarIntent, TabPickerOverlay, TabPickerTree,
};
use crate::client::mirror::{
    apply_mirror_state, mirror_scope_valid, mirrors_view, view_mirror_targets, MirrorScope,
    MirrorSeqs,
};
use crate::client::popup::{HeldLayer, PopupBox, PopupState};
use crate::client::registry::{ConnId, ConnectionManager, Incoming, RemoteState};
use crate::client::renderer::Renderer;
use crate::client::session_manager::{NodeType, SessionManagerAction};
use crate::client::terminal::{restore_terminal, setup_terminal, Look, RemuxClient};
use crate::client::tree_model::JumpTarget;
use crate::client::whichkey::WhichKeyPopup;
use crate::config::{Config, RemoteConfig};
use crate::protocol::{
    CliPlacement, ClientMessage, ConnDescriptor, RemuxCommand, ServerMessage, ViewId,
};
use crate::server::daemon::{self, socket_path, RemuxServer};

/// Data captured while computing search matches, used to transition from
/// Search into Visual mode positioned at the current match.
struct SearchToVisual {
    matches: Vec<(usize, usize)>,
    current_match: usize,
    total_lines: usize,
    match_line: usize,
    match_col: usize,
}

#[derive(Parser)]
#[command(name = "remux", version, about = "A terminal multiplexer")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum IntegrateHarness {
    /// Claude Code: the Stop and UserPromptSubmit hooks in
    /// $CLAUDE_CONFIG_DIR/settings.json (~/.claude by default), and the
    /// remux-messaging skill
    ClaudeMessaging,
    /// Claude Code: the SessionStart hook that reports the session for
    /// restore after `remux restart`, in the same settings.json
    ClaudeResume,
    /// Codex: the SessionStart hook in $CODEX_HOME/hooks.json (~/.codex by
    /// default), and `[features] hooks = true` in its config.toml
    CodexResume,
    /// pi: the remux-agent-session.ts extension in $PI_CODING_AGENT_DIR
    /// (~/.pi/agent by default)
    PiResume,
    /// omp: the remux-agent-session.ts extension in ~/$PI_CONFIG_DIR/agent
    /// (~/.omp/agent by default)
    OmpResume,
    /// OpenCode 1.x and 2.x: a server plugin and a TUI plugin under
    /// $OPENCODE_CONFIG_DIR/plugins/, the TUI one also listed in its
    /// tui.json(c) for 1.x (~/.config/opencode by default)
    OpencodeResume,
}

#[derive(Subcommand)]
enum Commands {
    /// Create a new session
    New {
        /// Session name
        #[arg(short, long)]
        session: String,

        /// Session-tree folder to file the session under (created if missing)
        #[arg(short, long)]
        folder: Option<String>,
    },

    /// Attach to an existing session
    Attach {
        /// Session name to attach to
        name: String,
    },

    /// List all sessions
    Ls,

    /// Kill a session
    Kill {
        /// Session name to kill
        name: String,
    },

    /// Stop the running server, saving session state first
    Stop,

    /// Restart the server (stop, then start), preserving saved sessions
    Restart,

    /// Attach to a session on a remote machine over SSH
    AttachRemote {
        /// SSH destination (e.g. user@host); relies on ~/.ssh/config
        dest: String,
        /// Session name on the remote to attach to
        name: String,
        /// Path to the remux binary on the remote
        #[arg(long, default_value = "remux")]
        remux_path: String,
    },

    /// Split the focused pane of the session this pane is in
    //
    // No short flags for the direction, and `-h` is left to clap as the help
    // flag. `-h`/`-v` are ambiguous in EVERY multiplexer -- "horizontal" names
    // the divider in remux and the arrangement in tmux, so the same letter means
    // opposite geometry in the two tools. Inheriting that spelling would have
    // cost this subcommand its help flag in order to buy an ambiguity, which is
    // a bad trade in both directions. `--right`/`--below` name where the pane
    // LANDS and cannot be misread; splitting is not frequent enough in a script
    // for four saved characters to be worth any of it.
    #[command(
        after_help = "Run from inside a remux pane. The session is the one this pane is in now,\n\
                      found from $REMUX_PANE, falling back to $REMUX_SESSION; its focused pane\n\
                      is split. With no COMMAND the new pane runs the login shell.\n\n\
                      Examples:\n  \
                        remux split\n  \
                        remux split --right -- nvim /tmp/notes.md"
    )]
    Split {
        /// Put the new pane to the RIGHT of the focused one
        #[arg(long)]
        right: bool,

        /// Put the new pane BELOW the focused one (the default)
        #[arg(long, conflicts_with = "right")]
        below: bool,

        /// Working directory for the new pane (default: the target pane's)
        #[arg(short = 'c', long, value_name = "DIR")]
        cwd: Option<String>,

        /// Command to run, after `--`; empty runs the login shell
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        argv: Vec<String>,
    },

    /// Create a new tab in the session this pane is in
    #[command(
        after_help = "Run from inside a remux pane. The session is the one this pane is in now,\n\
                            found from $REMUX_PANE, falling back to $REMUX_SESSION.\n\
                            With no COMMAND the new pane runs the login shell."
    )]
    NewTab {
        /// Working directory for the new tab's pane (default: the focused pane's)
        #[arg(short = 'c', long, value_name = "DIR")]
        cwd: Option<String>,

        /// Command to run, after `--`; empty runs the login shell
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        argv: Vec<String>,
    },

    /// Leave messages for other panes and read your own
    #[command(subcommand)]
    Msg(crate::client::msg_cli::MsgCmd),

    /// Name panes and list the ones that can be sent to
    #[command(subcommand)]
    Agent(crate::client::agent_cli::AgentCmd),

    /// Install, check or remove what a coding agent needs in its own files to
    /// use remux. Run it on the machine the agent runs on.
    #[command(group(clap::ArgGroup::new("action").args(["status", "dry_run", "uninstall"])))]
    Integrate {
        /// The coding agent
        #[arg(value_enum)]
        harness: IntegrateHarness,

        /// Report whether the integration is installed, stale or absent
        #[arg(long)]
        status: bool,

        /// Print what an install would change, and change nothing
        #[arg(long)]
        dry_run: bool,

        /// Remove remux's hooks, and nothing of the user's
        #[arg(long)]
        uninstall: bool,

        /// Write hooks that run this binary even though it is a cargo build
        /// output (under a `target/` directory)
        #[arg(long)]
        allow_dev_path: bool,
    },

    /// Internal: run the server (not for direct use)
    #[command(hide = true)]
    Server,

    /// Internal: relay stdio to the local server socket (used over SSH)
    #[command(hide = true)]
    Relay,
}

/// Ask the running server to create a pane, on behalf of `remux split` /
/// `remux new-tab`.
///
/// The whole point of the subcommand is that it is run from INSIDE a pane, by a
/// script or a file manager's opener hook, so the session comes from the
/// `$REMUX_SESSION` and `$REMUX_PANE` that `Pty::spawn` exported into that
/// pane -- the `TMUX`/`TMUX_PANE` arrangement.
///
/// **An unset `$REMUX_SESSION` is refused, never guessed.** There is usually a
/// plausible guess available ("the only session", "the most recent one"), and
/// taking it is how a script splits a window the user was not looking at. The
/// message says which variable is missing so the fix is obvious.
///
/// `$REMUX_PANE` goes along as an IDENTITY, never as a target. Both variables
/// were fixed when the pane was spawned, and only the pane id survives the pane
/// being moved to another session or its session being renamed, so the server
/// takes the session from the pane while it is live and from the name
/// otherwise. Where the new pane goes is still the session's FOCUSED pane,
/// because focus is where the user is now. A malformed `$REMUX_PANE` is sent as
/// no pane at all, which takes the name.
///
/// `$REMUX_PANE` alone does not count as being inside a pane: without
/// `$REMUX_SESSION` the command is refused like any other.
///
/// Exits the process non-zero on every failure, since the caller is a script.
async fn run_cli_spawn(
    placement: CliPlacement,
    cwd: Option<String>,
    argv: Vec<String>,
) -> Result<()> {
    let Some(session) = std::env::var_os("REMUX_SESSION") else {
        eprintln!(
            "remux: not inside a remux pane ($REMUX_SESSION is unset).\n\
             Run this from a shell running in a remux pane."
        );
        std::process::exit(1);
    };
    let session = session.to_string_lossy().into_owned();
    let pane = std::env::var_os("REMUX_PANE")
        .and_then(|p| p.to_str().and_then(|p| p.parse::<protocol::PaneId>().ok()));
    // The PROGRAM and a count, never the arguments. `client.log` is the same
    // kind of file as `server.log` -- plaintext, kept on disk, always at `Debug` --
    // and this is the very command line the user typed, so
    // `remux split -- psql postgresql://user:pass@host/db` would put the
    // password on disk. The server side redacts identically; see
    // `handle_client_message`'s summary match.
    log::debug!(
        "cmd: cli-spawn session={session:?} pane={pane:?} placement={placement:?} \
         program={:?} ({} more arg(s)) cwd={cwd:?}",
        argv.first(),
        argv.len().saturating_sub(1)
    );

    // Deliberately no `ensure_server_running()`: a set $REMUX_SESSION means a
    // pane exists, which means a server does. Starting one here would create an
    // EMPTY server that could not possibly hold the named session, and then
    // report that the session does not exist -- a confusing answer to a
    // situation that is really "the server this pane belongs to has gone away".
    if !socket_path().exists() {
        eprintln!("remux: no server running on this machine.");
        std::process::exit(1);
    }
    let mut client = RemuxClient::connect().await?;
    client
        .send(ClientMessage::CliSpawn {
            session: session.clone(),
            placement,
            argv,
            cwd,
            pane,
        })
        .await?;

    match client.recv_skip_views().await? {
        Some(ServerMessage::CliSpawned { pane_id }) => {
            log::debug!("cmd: cli-spawn created pane_id={pane_id}");
        }
        Some(ServerMessage::Error { message, .. }) => {
            eprintln!("remux: {message}");
            std::process::exit(1);
        }
        other => {
            log::warn!("cmd: cli-spawn unexpected reply: {other:?}");
            eprintln!("remux: unexpected response from server.");
            std::process::exit(1);
        }
    }
    Ok(())
}

/// Route panics into the role's log file, in addition to stderr.
///
/// `env_logger` only ever sees what goes through the `log` crate, and every
/// harness runs the server with its stderr on `/dev/null` -- so before this
/// hook existed a panic left NO trace in `server.log`. 53 of the 62 harnesses
/// grep that file for "panic" (66 sites); every one was searching a file the
/// evidence could never reach, and passed on an empty search.
///
/// The message deliberately opens with the literal `panicked at`, because the
/// harnesses split between grepping a case-sensitive `"panicked"` and a
/// lowercased `"panic"`; that prefix satisfies both.
///
/// The previous hook is chained rather than replaced, so an interactive run
/// still prints the standard panic message (and any backtrace) to stderr.
fn install_panic_logger() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // `payload_as_str` is not stable yet, so downcast the two types the
        // standard `panic!` paths actually produce.
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(|s| s.as_str()))
            .unwrap_or("<non-string panic payload>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("<unnamed>").to_string();
        log::error!("panicked at {location} (thread '{thread}'): {payload}");
        previous(info);
    }));
}

#[tokio::main]
async fn main() -> Result<()> {
    // clap quotes what was typed in a usage error, and passes format and C1
    // characters through raw. Help and version are printed as clap renders
    // them.
    let cli = Cli::try_parse().unwrap_or_else(|e| {
        if e.use_stderr() {
            eprint!(
                "{}",
                crate::client::cli_common::escape_lines(&e.render().to_string())
            );
            std::process::exit(e.exit_code());
        }
        e.exit()
    });

    // Determine log file based on command: server.log vs relay.log vs client.log.
    let log_filename = match cli.command {
        Some(Commands::Server) => "server.log",
        Some(Commands::Relay) => "relay.log",
        _ => "client.log",
    };
    let log_path = paths::state_home().join("remux").join(log_filename);
    let role = match cli.command {
        Some(Commands::Server) => "server",
        Some(Commands::Relay) => "relay",
        _ => "client",
    };
    match log_file::RotatingLog::open(&log_path, log_file::rotate_bytes(), log_file::KEEP) {
        Ok(log_file) => {
            env_logger::Builder::new()
                .filter_level(log::LevelFilter::Debug)
                .format_timestamp_millis()
                .target(env_logger::Target::Pipe(Box::new(log_file)))
                .init();
            log_file::warn_if_log_is_shared(&log_path);
        }
        // The server and the relay run for days, and the server's log is the
        // only record of attribution, refused peers and link events, so
        // neither runs without its log.
        Err(e) if role != "client" => {
            eprintln!(
                "remux {role}: cannot open its log {}: {e}",
                log_path.display()
            );
            std::process::exit(1);
        }
        // A sandbox can leave the state directory read-only. A client then
        // runs with no logger, which makes every `log` macro a no-op: stderr
        // is not a substitute, because the CLI's stderr is part of its output
        // to the hooks and scripts that run it.
        Err(_) => {}
    }

    install_panic_logger();

    log::info!("remux starting as {role}, log={}", log_path.display());

    // Refuse to launch an interactive client inside an existing remux pane
    // (mirrors tmux's $TMUX guard). Only the interactive attach/create flows
    // are guarded; management subcommands (ls, kill, stop, restart, and the
    // internal server/relay) are unaffected. Override with REMUX_ALLOW_NESTED.
    if matches!(
        cli.command,
        None | Some(Commands::New { .. })
            | Some(Commands::Attach { .. })
            | Some(Commands::AttachRemote { .. })
    ) && std::env::var_os("REMUX").is_some()
        && std::env::var_os("REMUX_ALLOW_NESTED").is_none()
    {
        eprintln!(
            "remux: refusing to launch inside an existing remux session.\n\
             Detach first, use a different terminal, or set REMUX_ALLOW_NESTED=1 to override."
        );
        std::process::exit(1);
    }

    match cli.command {
        Some(Commands::Server) => {
            log::debug!("launching server daemon");
            let config = Config::load()?;
            RemuxServer::run(config).await?;
        }
        None => {
            log::debug!("no subcommand: default attach/create flow");
            // Try to connect to existing server, start if needed
            ensure_server_running().await?;
            let mut client = RemuxClient::connect().await?;
            let config = Config::load()?;
            client.announce(&Look::from_config(&config), "").await?;

            // Create a default session or attach to existing one
            // First, ask the server for existing sessions
            client.send(ClientMessage::ListSessions).await?;
            let response = client
                .recv_skip_views()
                .await?
                .context("server disconnected unexpectedly")?;

            let attached_session = match response {
                ServerMessage::SessionList { sessions } => {
                    if sessions.is_empty() {
                        // No sessions exist, create a default one
                        client
                            .send(ClientMessage::CreateSession {
                                name: "main".to_string(),
                                folder: None,
                            })
                            .await?;
                        // Wait for session creation event
                        let _ = client.recv_skip_views().await?;
                        client
                            .send(ClientMessage::Attach {
                                session_name: "main".to_string(),
                            })
                            .await?;
                        "main".to_string()
                    } else {
                        // Attach to the first session
                        let session_name = sessions[0].name.clone();
                        client
                            .send(ClientMessage::Attach {
                                session_name: session_name.clone(),
                            })
                            .await?;
                        session_name
                    }
                }
                _ => {
                    anyhow::bail!("unexpected response from server");
                }
            };

            let mut mgr = ConnectionManager::new(client, &config.remotes);
            client_event_loop(&mut mgr, &config, Some(attached_session)).await?;
        }
        Some(Commands::New { session, folder }) => {
            log::debug!("cmd: new session={session:?} folder={folder:?}");
            ensure_server_running().await?;
            let mut client = RemuxClient::connect().await?;
            let config = Config::load()?;
            client.announce(&Look::from_config(&config), "").await?;

            client
                .send(ClientMessage::CreateSession {
                    name: session.clone(),
                    folder,
                })
                .await?;
            // Wait for creation event
            let _ = client.recv_skip_views().await?;
            client
                .send(ClientMessage::Attach {
                    session_name: session.clone(),
                })
                .await?;

            let mut mgr = ConnectionManager::new(client, &config.remotes);
            client_event_loop(&mut mgr, &config, Some(session)).await?;
        }
        Some(Commands::Attach { name }) => {
            log::debug!("cmd: attach session={name:?}");
            ensure_server_running().await?;
            let mut client = RemuxClient::connect().await?;
            let config = Config::load()?;
            client.announce(&Look::from_config(&config), "").await?;

            client
                .send(ClientMessage::Attach {
                    session_name: name.clone(),
                })
                .await?;

            let mut mgr = ConnectionManager::new(client, &config.remotes);
            client_event_loop(&mut mgr, &config, Some(name)).await?;
        }
        Some(Commands::Ls) => {
            log::debug!("cmd: list sessions");
            if !socket_path().exists() {
                println!("No server running. No sessions.");
                return Ok(());
            }
            let mut client = RemuxClient::connect().await?;
            client.send(ClientMessage::ListSessions).await?;
            let response = client
                .recv_skip_views()
                .await?
                .context("server disconnected unexpectedly")?;

            match response {
                ServerMessage::SessionList { sessions } => {
                    if sessions.is_empty() {
                        println!("No sessions.");
                    } else {
                        println!(
                            "{:<20} {:<15} {:<6} {:<8}",
                            "NAME", "FOLDER", "TABS", "CLIENTS"
                        );
                        for s in &sessions {
                            println!(
                                "{:<20} {:<15} {:<6} {:<8}",
                                s.name,
                                s.folder.as_deref().unwrap_or("-"),
                                s.tab_count,
                                s.client_count,
                            );
                        }
                    }
                }
                ServerMessage::Error { message, .. } => {
                    eprintln!("Error: {}", message);
                }
                _ => {
                    eprintln!("Unexpected response from server.");
                }
            }
        }
        Some(Commands::AttachRemote {
            dest,
            name,
            remux_path,
        }) => {
            log::debug!(
                "cmd: attach-remote dest={dest:?} session={name:?} remux_path={remux_path:?}"
            );
            // The server we want is the remote one; the relay starts it there,
            // so we deliberately do NOT call ensure_server_running() locally.
            let remote = RemoteConfig {
                ssh: dest.clone(),
                remux_path,
                ..Default::default()
            };
            let mut client = RemuxClient::connect_ssh(&dest, &remote, None).await?;
            let config = Config::load()?;
            client.announce(&Look::from_config(&config), &dest).await?;

            client
                .send(ClientMessage::Attach { session_name: name })
                .await?;

            // Wrap in a manager with a synthetic remote foreground so the loop's
            // multi-connection routing applies uniformly; no `[remotes]` involved.
            let mut mgr = ConnectionManager::new_foreground_remote(&dest, client);
            client_event_loop(&mut mgr, &config, None).await?;
        }
        Some(Commands::Relay) => {
            log::info!("cmd: relay starting");
            // Make sure this machine's own server is up, then become a dumb
            // transparent byte pump between our stdio and the local socket.
            // We do NOT use RemuxClient and perform NO handshake here: the real
            // handshake flows through end-to-end between the far client and this
            // machine's server.
            ensure_server_running().await?;
            let sock = tokio::net::UnixStream::connect(socket_path())
                .await
                .context("relay: connecting to local server socket")?;
            let (srd, swr) = sock.into_split();
            let end = relay::pump(tokio::io::stdin(), tokio::io::stdout(), srd, swr).await;
            log::info!("{}", end.summary());
            log::info!("cmd: relay exiting");
            // Exit now rather than return: the runtime would wait on the
            // blocking stdin read, so a relay whose server went away would
            // linger until ssh next wrote to it, and the server that dialled
            // it would not learn the link was gone.
            log::logger().flush();
            std::process::exit(0);
        }
        Some(Commands::Kill { name }) => {
            log::debug!("cmd: kill session={name:?}");
            std::process::exit(crate::client::cli_common::run_kill(&name).await.into());
        }
        Some(Commands::Split {
            right,
            below: _,
            cwd,
            argv,
        }) => {
            // BELOW is the default, stated in `--help` and pinned by a harness
            // rather than left to whatever the code happens to do: an unpinned
            // default is exactly the thing that flips during a refactor and gets
            // noticed months later by a script opening panes in the wrong place.
            // `--below` is therefore accepted and then ignored -- it exists so a
            // caller who wants to be explicit can be, and `conflicts_with` makes
            // naming both an error rather than a silent winner.
            //
            // Below rather than right because a terminal is wider than it is
            // tall, so stacking leaves both panes more usable line length. It is
            // also what a bare `tmux split-window` does.
            let placement = if right {
                CliPlacement::SplitRight
            } else {
                CliPlacement::SplitBelow
            };
            run_cli_spawn(placement, cwd, argv).await?;
        }
        Some(Commands::Msg(cmd)) => {
            std::process::exit(crate::client::msg_cli::run_msg(cmd).await.into());
        }
        Some(Commands::Agent(cmd)) => {
            std::process::exit(crate::client::agent_cli::run_agent(cmd).await.into());
        }
        Some(Commands::Integrate {
            harness,
            status,
            dry_run,
            uninstall,
            allow_dev_path,
        }) => {
            run_integrate(harness, status, dry_run, uninstall, allow_dev_path)?;
        }
        Some(Commands::NewTab { cwd, argv }) => {
            run_cli_spawn(CliPlacement::NewTab, cwd, argv).await?;
        }
        Some(Commands::Stop) => {
            log::debug!("cmd: stop server");
            stop_server().await?;
        }
        Some(Commands::Restart) => {
            log::debug!("cmd: restart server");
            // A server that has not exited still owns the socket, and its
            // shutdown is still to come: starting another now would hand the
            // "restart" to the old server, or lose the new one when the old
            // one finally exits.
            if let Stop::TimedOut { pid } = stop_server().await? {
                anyhow::bail!(
                    "the server (pid {pid}) did not exit, so no new server was started; \
                     run `remux restart` again once it has"
                );
            }
            ensure_server_running().await?;
            println!("Server restarted.");
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Server lifecycle
// ---------------------------------------------------------------------------

/// `remux server`, as a client starts it, with no stdio. It never inherits
/// `REMUX_TEST_PEER_ANCESTOR`: a pane process that sets it and then starts a
/// server (a relay does, when none is running) would otherwise hand that
/// server the peer-link test seam. Only a harness's own `remux server` sets it.
fn server_command(exe: std::path::PathBuf) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("server")
        .env_remove("REMUX_TEST_PEER_ANCESTOR")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd
}

/// Ensure a server is running, starting one in the background if needed.
async fn ensure_server_running() -> Result<()> {
    daemon::prepare_runtime_dir()?;
    let sock = socket_path();
    log::debug!(
        "ensure_server_running: checking socket at {}",
        sock.display()
    );
    if sock.exists() {
        // A bare connect, no handshake: whether a server is LISTENING is the
        // only question here. Only "nothing is listening" makes the socket
        // stale. A server that answers is left alone even when it speaks
        // another protocol -- the handshake that follows reports that -- because
        // unlinking its socket orphans a live server and every session in it.
        match tokio::net::UnixStream::connect(&sock).await {
            Ok(_) => {
                log::debug!("ensure_server_running: server already running");
                return Ok(());
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                ) =>
            {
                log::debug!("ensure_server_running: stale socket detected ({e}), removing");
                let _ = std::fs::remove_file(&sock);
            }
            Err(e) => {
                return Err(e).with_context(|| format!("connecting to {}", sock.display()));
            }
        }
    }

    let exe = std::env::current_exe().context("finding current executable")?;
    log::debug!(
        "ensure_server_running: spawning server from {}",
        exe.display()
    );
    let mut cmd = server_command(exe);

    // Detach the server from the terminal that is spawning it. Null stdio LOOKS
    // like daemonizing and is not: without this the child inherits our process
    // GROUP, our SESSION and our controlling terminal, and sits in the
    // foreground group -- so closing the terminal SIGHUPs the whole group and
    // takes the server down with the client. The next client then finds no
    // server and starts a fresh one, which the user sees as "my sessions were
    // not resumed". `setsid` makes the child a session leader with no
    // controlling terminal, so a terminal closing has nothing to signal it
    // through. It is the standard daemon step and what tmux does.
    //
    // The server stays terminal-free afterwards, and that is worth stating
    // because `setsid` alone does not guarantee it: a session leader is
    // precisely the kind of process that CAN acquire a controlling terminal,
    // by opening a tty without `O_NOCTTY`. The only ttys this process opens
    // are pane PTYs. Traced rather than assumed (glibc 2.43): the master is
    // `openat("/dev/ptmx", O_RDWR)` -- no `O_NOCTTY`, but a pty MASTER is not
    // a controlling-terminal candidate -- and the slave never reaches this
    // process as an `open` at all, since `openpty(3)` obtains it with
    // `ioctl(master, TIOCGPTPEER, O_RDWR|O_NOCTTY)`. The `setsid`/`TIOCSCTTY`
    // pair in `Pty::spawn` runs in the forked CHILD, not here.
    //
    // The mechanism is glibc's to change, so the PROPERTY is what is pinned:
    // `tests/pty/server_daemonized.py` asserts the server's `tty_nr` is still
    // 0 once a pane exists. Note that check is only meaningful on a session
    // LEADER -- a non-leader cannot acquire a ctty whatever it opens, so the
    // same assertion against a hand-started server passes without testing
    // anything.
    //
    // SAFETY: the closure runs in the child between fork and exec, where only
    // async-signal-safe functions may be called -- the allocator lock can be
    // held by a thread that does not exist on this side of the fork. This is
    // the same constraint `Pty::spawn`'s fork path documents. `setsid` is a
    // bare syscall wrapper, and `Error::from_raw_os_error` does not allocate;
    // nothing here logs, locks or allocates.
    //
    // A `setsid` failure ABORTS the spawn rather than proceeding undetached.
    // `EPERM` -- already a process-group leader -- is unreachable for a
    // `Command` child, which is never one; and proceeding undetached would
    // silently recreate the exact bug this prevents, whereas an error surfaces
    // through `spawn()` into the context below and is loud.
    unsafe {
        cmd.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(|e| std::io::Error::from_raw_os_error(e as i32))
        });
    }

    let mut child = cmd.spawn().context("spawning server process")?;

    // Wait for the socket to appear
    for i in 0..50 {
        if sock.exists() {
            log::debug!("ensure_server_running: socket ready after {} iterations", i);
            // Give the server a moment to start accepting connections
            tokio::time::sleep(Duration::from_millis(50)).await;
            return Ok(());
        }
        // A server that cannot start exits at once. Saying so now, rather
        // than at the end of the wait, is what lets a relay's cause reach a
        // dialler whose own deadline is shorter than this wait. One that lost
        // the bind to a server started at the same moment also exits, and
        // that server's socket is the one to use.
        if let (Ok(Some(status)), false) = (child.try_wait(), sock.exists()) {
            log::debug!("ensure_server_running: the server exited ({status})");
            anyhow::bail!(
                "the server exited before its socket appeared at {} ({status}); see {} if it \
                 exists: a server that cannot open its log exits without writing one",
                sock.display(),
                paths::state_home()
                    .join("remux")
                    .join("server.log")
                    .display()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    log::debug!("ensure_server_running: timed out waiting for socket");
    anyhow::bail!(
        "timed out waiting for the server's socket at {}",
        sock.display()
    )
}

/// `remux integrate`. Run by a human, so a failure exits non-zero.
fn run_integrate(
    harness: IntegrateHarness,
    status: bool,
    dry_run: bool,
    uninstall: bool,
    allow_dev_path: bool,
) -> Result<()> {
    use integrate::Integration;
    let integration: Box<dyn Integration> = match harness {
        IntegrateHarness::ClaudeMessaging => Box::new(
            integrate::claude_messaging::ClaudeMessaging::from_env(allow_dev_path)?,
        ),
        IntegrateHarness::ClaudeResume => Box::new(
            integrate::claude_resume::ClaudeResume::from_env(allow_dev_path)?,
        ),
        IntegrateHarness::CodexResume => Box::new(integrate::codex_resume::CodexResume::from_env(
            allow_dev_path,
        )?),
        IntegrateHarness::PiResume => Box::new(integrate::pi_omp_resume::PiOmpResume::from_env(
            integrate::pi_omp_resume::Agent::Pi,
            allow_dev_path,
        )?),
        IntegrateHarness::OmpResume => Box::new(integrate::pi_omp_resume::PiOmpResume::from_env(
            integrate::pi_omp_resume::Agent::Omp,
            allow_dev_path,
        )?),
        IntegrateHarness::OpencodeResume => Box::new(
            integrate::opencode_resume::OpencodeResume::from_env(allow_dev_path)?,
        ),
    };
    let name = integration.name();
    if status {
        match integration.status()? {
            integrate::IntegrationStatus::Installed { runs } => {
                println!("{name}: Installed ({runs})")
            }
            integrate::IntegrationStatus::Stale { why } => println!("{name}: Stale ({why})"),
            integrate::IntegrationStatus::Absent => println!("{name}: Absent"),
        }
        if let Some(text) = integration.instructions() {
            println!("\n{text}");
        }
    } else if dry_run {
        let (changes, notes) = integration.plan()?;
        for note in &notes {
            eprintln!("remux: {note}");
        }
        if changes.is_empty() {
            println!("{name}: nothing to change");
        }
        for change in changes {
            println!("{}", change.path.display());
            println!("--- before");
            println!("{}", change.before.as_deref().unwrap_or("(none)"));
            println!("+++ after");
            println!("{}", change.after.as_deref().unwrap_or("(none)"));
        }
    } else if uninstall {
        let notes = integration.uninstall()?;
        for note in &notes {
            eprintln!("remux: {note}");
        }
        println!("{name}: removed{}", except_noted(&notes));
    } else {
        let notes = integration.install()?;
        for note in &notes {
            eprintln!("remux: {note}");
        }
        println!("{name}: installed{}", except_noted(&notes));
        if let Some(text) = integration.instructions() {
            println!("\n{text}");
        }
    }
    Ok(())
}

fn except_noted(notes: &[String]) -> &'static str {
    if notes.is_empty() {
        ""
    } else {
        ", except where noted"
    }
}

/// What `stop_server` came to.
enum Stop {
    Stopped,
    /// No server was running, or none this command could signal.
    NotRunning,
    /// The server was signalled and is still there.
    TimedOut {
        pid: i32,
    },
}

/// Gracefully stop the running server via SIGTERM, which triggers the
/// server's graceful path: it saves session state before removing the socket
/// and pid files.
async fn stop_server() -> Result<Stop> {
    // The pid file names the process to signal; one in a directory another
    // user controls could name any process of ours.
    daemon::prepare_runtime_dir()?;
    let sock = socket_path();
    let pid_file = daemon::pid_path();

    if !sock.exists() && !pid_file.exists() {
        println!("No server running.");
        return Ok(Stop::NotRunning);
    }

    // Read and parse the PID. Without a valid pid file we can't signal a live
    // server, and we must not force-remove a live socket out from under it.
    let pid = match std::fs::read_to_string(&pid_file) {
        Ok(contents) => match contents.trim().parse::<i32>() {
            Ok(pid) => pid,
            Err(_) => {
                println!(
                    "Server socket exists but pid file is unreadable; cannot signal the server."
                );
                return Ok(Stop::NotRunning);
            }
        },
        Err(_) => {
            println!("Server socket exists but pid file is missing; cannot signal the server.");
            return Ok(Stop::NotRunning);
        }
    };

    // Send SIGTERM to trigger the graceful save-and-exit path.
    match nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGTERM,
    ) {
        Ok(()) => {}
        Err(nix::errno::Errno::ESRCH) => {
            // No such process: the pid file is stale, but the socket may not
            // be. Unlinking a socket a server still listens on orphans that
            // server and every session in it, so only "nothing is listening"
            // makes the socket stale too.
            match tokio::net::UnixStream::connect(&sock).await {
                Ok(_) => anyhow::bail!(
                    "a server is listening on {} but its pid file is stale (no process {pid}); \
                     it cannot be signalled from here: stop it by its own pid",
                    sock.display()
                ),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    ) =>
                {
                    let _ = std::fs::remove_file(&sock);
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("connecting to {}", sock.display()));
                }
            }
            let _ = std::fs::remove_file(&pid_file);
            println!("No server running (removed stale files).");
            return Ok(Stop::NotRunning);
        }
        Err(e) => {
            return Err(e).context("sending SIGTERM to server");
        }
    }

    // Poll for the socket to disappear (the server removes it on shutdown).
    for _ in 0..50 {
        if !sock.exists() {
            println!("Server stopped.");
            return Ok(Stop::Stopped);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    println!("Warning: server did not exit within 5s.");
    Ok(Stop::TimedOut { pid })
}

// ---------------------------------------------------------------------------
// Client event loop
// ---------------------------------------------------------------------------

/// Connect any remotes configured with `auto_connect = true` at startup.
///
/// Runs before raw mode so SSH prompts are visible. A failed auto-connect is
/// non-fatal: it logs a warning and continues so client startup is never
/// aborted by an unreachable remote. Names are visited in sorted order for
/// stable output.
async fn connect_auto_remotes(mgr: &mut ConnectionManager, config: &Config) {
    let mut names: Vec<&String> = config
        .remotes
        .iter()
        .filter(|(_, rc)| rc.auto_connect)
        .map(|(name, _)| name)
        .collect();
    names.sort();

    for name in names {
        log::info!("auto-connecting remote '{name}'");
        match mgr.connect_remote(name).await {
            Ok(()) => log::info!("auto-connect to remote '{name}' succeeded"),
            Err(e) => {
                log::warn!("auto-connect to remote '{name}' failed: {e}");
                eprintln!("remux: auto-connect to remote '{name}' failed: {e}");
            }
        }
    }
}

/// Run the client event loop with terminal setup/restore.
///
/// `initial_local_session` is the local session attached before the loop
/// started (if any); it seeds `last_local_session` so a foreground-remote drop
/// can fall back to it.
async fn client_event_loop(
    mgr: &mut ConnectionManager,
    config: &Config,
    initial_local_session: Option<String>,
) -> Result<()> {
    // Auto-connect any remotes flagged `auto_connect` before entering raw mode,
    // so SSH host-key/password prompts render normally.
    // Before any remote is dialled: each one is told this at its handshake.
    mgr.set_look(Look::from_config(config));
    connect_auto_remotes(mgr, config).await;

    log::debug!("client_event_loop: setting up terminal");
    setup_terminal()?;

    let result = run_client_loop(mgr, config, initial_local_session).await;

    log::debug!(
        "client_event_loop: restoring terminal, result={}",
        result.is_ok()
    );
    restore_terminal()?;
    result
}

/// Hand the foreground over to `target`: connect it if it is a not-yet-connected
/// remote, detach the current foreground so it stops streaming, make `target`
/// the foreground, and resize it to the current CONTENT rect (the terminal
/// minus the visible sidebars), never to the raw terminal size.
///
/// No-op (and crucially no `Detach`) when `target` is already the foreground, so
/// same-server switches behave exactly as before. The detach-before-attach step
/// is mandatory on a cross-server handoff: skipping it leaves the old server
/// streaming `RenderDiff`s into a socket nobody drains (backpressure).
async fn switch_to_server(
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    target: &ConnId,
    content: crate::server::layout::Rect,
) -> Result<()> {
    if mgr.is_foreground(target) {
        return Ok(());
    }
    // The popup layer belongs to the server being left. The first frame of the
    // new foreground brings its own, and repaints what the box covered.
    renderer.clear_popup();
    // Ensure a remote target is connected before handing off (it usually already
    // is, from expanding its node, but be safe).
    if let ConnId::Remote(name) = target {
        if mgr.remote_state(name) != RemoteState::Connected {
            mgr.connect_remote(name).await?;
        }
    }
    let _ = mgr.send_foreground(ClientMessage::Detach).await;
    mgr.set_foreground(target.clone());
    mgr.send(
        target,
        ClientMessage::Resize {
            cols: content.width,
            rows: content.height,
        },
    )
    .await?;
    Ok(())
}

/// Record a foreground switch to `(server, session)` for the "last session"
/// toggle (`Alt-o`). When the new target differs from the current attachment,
/// the current attachment becomes the previous one and the new target becomes
/// current. Switching to the session that is already current is ignored, so the
/// toggle never records a self-switch that would strand `previous_attached`.
fn record_switch(
    current: &mut Option<(ConnId, String)>,
    previous: &mut Option<(ConnId, String)>,
    server: ConnId,
    session: String,
) {
    let new_attached = (server, session);
    if current.as_ref() == Some(&new_attached) {
        // Same session as the current foreground: nothing to toggle.
        return;
    }
    *previous = current.take();
    *current = Some(new_attached);
}

/// The follow a confirmed tab-picker move arms: the target session when it is
/// not the one the pane is in. `current` is the picker's own reading of the
/// server's tree, not the client's `current_attached`, which can still hold a
/// session's name from before a rename and would then mistake a move within
/// the session for a switch.
fn move_follow_for(conn: &ConnId, current: &str, target: &str) -> Option<(ConnId, String)> {
    (current != target).then(|| (conn.clone(), target.to_owned()))
}

/// A tab-picker move into another session, waiting for the server to show
/// the client in the target before it counts as a switch.
///
/// The requester follows its pane into the target session, but only if the
/// server accepts the move, and the picker cannot know that when it sends. So
/// the switch is recorded when a tree from the move's connection names the
/// target as the current session. A tree that names any other session settles
/// nothing: the move may have been refused, or the tree may have been pushed
/// before the move was handled. A move that was refused is therefore never
/// recorded.
///
/// A waiting follow is forgotten when another picker opens (a newer move
/// supersedes it), when its connection goes away, and when its connection is
/// no longer the foreground once the answer arrives, because a background
/// connection's session must never be recorded as the one the client is on.
///
/// A whole tab moved out of the client's session is armed too, because the
/// server follows only a tab it has active and the client cannot know which
/// that is. A move the server does not follow therefore leaves the follow
/// armed until one of the events above. If the client is later moved into the
/// target by other means, for example by the deletion of the source, that is
/// recorded as a switch and Alt+o returns to the source instead of the session
/// before it. The follow cannot be forgotten on a tree that shows the client
/// still in the source: the server moves the tab and then, after awaits that
/// release its state, attaches the requester, so a tree pushed in between shows
/// exactly that for a move it does follow.
#[derive(Debug, Default)]
struct MoveFollow(Option<(ConnId, String)>);

impl MoveFollow {
    fn arm(&mut self, follow: (ConnId, String)) {
        self.0 = Some(follow);
    }

    fn picker_opened(&mut self) {
        self.0 = None;
    }

    fn conn_dropped(&mut self, conn: &ConnId) {
        if self.0.as_ref().is_some_and(|(c, _)| c == conn) {
            self.0 = None;
        }
    }

    /// The switch to record for a tree from `src`, whose current session is
    /// `current`, with `foreground` in front.
    fn settle(
        &mut self,
        src: &ConnId,
        foreground: &ConnId,
        current: Option<&str>,
    ) -> Option<(ConnId, String)> {
        let (conn, target) = self.0.as_ref()?;
        if conn != src || current != Some(target.as_str()) {
            return None;
        }
        let follow = self.0.take()?;
        if src != foreground {
            log::debug!(
                "tab picker: follow into {:?} dropped, {src:?} is not in front",
                follow.1
            );
            return None;
        }
        Some(follow)
    }

    #[cfg(test)]
    fn is_idle(&self) -> bool {
        self.0.is_none()
    }
}

/// A Copy mode row waiting for its focus step to land.
///
/// Visual mode is scoped to the client's `focused_pane_rect`, which comes from
/// the server's frames, so it can be entered only once the frame for the
/// focus step has arrived. The row sends `OnPane { EnterNormal }`, then
/// `ListSessionTree`, then a `Ping`; a connection answers in order, so the
/// `Pong` comes after any frame the focus step sent and after that tree. When
/// the focus did not move, the client's rect is already the pane's. The tree
/// says whether the pane IS focused: a pane that closed, or one under a
/// visible popup, keeps the old focus, and Visual mode on that pane is not what
/// the row asked for. A key or a click before the `Pong` drops the wait, so a
/// late `Pong` never enters Visual mode after the user has moved on.
#[derive(Debug)]
struct CopyModeWait {
    conn: ConnId,
    pane_id: crate::protocol::PaneId,
    nonce: u64,
    focused: bool,
}

/// The rect the server composites into: the terminal minus the visible
/// sidebars.
///
/// EVERY "content" `terminal::size()` call site goes through this. See section
/// 7 of the design doc for the content-vs-chrome classification -- the modal
/// overlays (rename, palette, search prompt, switcher, pickers, session
/// manager, which-key) deliberately keep using the raw terminal size, because
/// they centre on the whole terminal.
///
/// A live View is no exception: `paint_view` composites into a CONTENT-sized
/// buffer and blits it with `render_full`, so the renderer's origin places it
/// between the sidebars exactly as it does a server frame. Every view-geometry
/// computation (compositing, cell subscriptions, hit tests, the visual scope)
/// therefore runs against the SAME rect this returns -- they are one invariant,
/// and splitting them is what makes a view's borders land right while the
/// content inside them is sized wrong.
fn content_rect_now(chrome: &crate::client::chrome::Chrome) -> Result<crate::server::layout::Rect> {
    let (c, r) = crossterm::terminal::size()?;
    Ok(chrome.content_rect(c, r))
}

/// Which region a mouse gesture belongs to.
///
/// A press claims a region and every event up to the matching release stays
/// with it: a drag that began in the content and wandered over a sidebar is
/// clamped into the content rect rather than stealing the panel, and a drag
/// that began in a panel keeps feeding that panel after the pointer leaves it.
/// Without this the two halves of one gesture would land on different
/// consumers -- the server would see a press with no release, or a panel a
/// release it never got a press for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseGrab {
    Content,
    Panel {
        sidebar: usize,
        panel: usize,
    },
    /// The interior of the popup box. A drag that began there keeps feeding the
    /// popup and is clamped into its interior, never into the content rect.
    Popup,
}

/// The focus direction a `PaneFocus*` command asks for, if it is one.
///
/// The chrome intercepts these before they reach the server; every other
/// command is `None` and falls straight through.
fn focus_direction_of(cmd: &RemuxCommand) -> Option<crate::server::layout::FocusDirection> {
    use crate::server::layout::FocusDirection;
    match cmd {
        RemuxCommand::PaneFocusLeft => Some(FocusDirection::Left),
        RemuxCommand::PaneFocusRight => Some(FocusDirection::Right),
        RemuxCommand::PaneFocusUp => Some(FocusDirection::Up),
        RemuxCommand::PaneFocusDown => Some(FocusDirection::Down),
        _ => None,
    }
}

/// The direction and amount a `Resize*` command asks for, if it is one.
///
/// A focused sidebar re-targets these at itself; every other command is `None`
/// and falls straight through to the server.
fn resize_of(cmd: &RemuxCommand) -> Option<(crate::server::layout::FocusDirection, u16)> {
    use crate::server::layout::FocusDirection;
    match cmd {
        RemuxCommand::ResizeLeft(n) => Some((FocusDirection::Left, *n)),
        RemuxCommand::ResizeRight(n) => Some((FocusDirection::Right, *n)),
        RemuxCommand::ResizeUp(n) => Some((FocusDirection::Up, *n)),
        RemuxCommand::ResizeDown(n) => Some((FocusDirection::Down, *n)),
        _ => None,
    }
}

/// Re-target a `Resize*` at the focused sidebar. Returns `true` when the chrome
/// consumed the command and it must NOT be forwarded to the server.
///
/// Perpendicular to the sidebar's edge this moves its `size`, so the CONTENT
/// RECT moves with it: the origin and the `Resize` travel together (see
/// `sync_content_rect`), exactly as they do for a toggle. Parallel to the edge
/// it reweights the focused panel, which leaves the content rect alone and only
/// needs a repaint.
///
/// There is deliberately no live-view branch, and none is needed: this runs
/// AFTER `handle_view_command`, which consumes EVERY `Resize*` while a view is
/// live -- for the view's cells with focus on the content, and as a logged
/// swallow with focus in a panel. So a resize while a view is up never reaches
/// here at all.
async fn handle_chrome_resize(
    cmd: &RemuxCommand,
    chrome: &mut crate::client::chrome::Chrome,
    active_view: Option<usize>,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    compositor_theme: &crate::config::theme::CompositorTheme,
) -> Result<bool> {
    // The invariant this function's safety rests on. It neither re-subscribes
    // view cells nor consults the view's geometry, so a sidebar resize reaching
    // here with a view live would move the content rect out from under that
    // view and leave its cells sized for a rect that no longer exists. Three
    // call sites depend on `handle_view_command` having swallowed the command
    // first and none of them check it, so assert it where the damage would
    // happen rather than where it is prevented.
    debug_assert!(
        !(matches!(
            chrome.focus,
            crate::client::chrome::ChromeFocus::Sidebar { .. }
        ) && active_view.is_some()),
        "a resize reached the chrome with a view live: `handle_view_command` \
         must consume every `Resize*` while a view is up, or the content rect \
         moves under the view without its cells being re-subscribed"
    );
    let Some((dir, amount)) = resize_of(cmd) else {
        return Ok(false);
    };
    let (tc, tr) = renderer.size();
    let before = chrome.content_rect(tc, tr);
    let persisted_before = crate::client::sidebar_state::SidebarState::from_chrome(chrome);
    if !crate::client::chrome::intercept_resize(chrome, dir, amount, tc, tr) {
        return Ok(false);
    }
    if crate::client::sidebar_state::SidebarState::from_chrome(chrome) != persisted_before {
        crate::client::sidebar_state::save(chrome);
    }
    let content = chrome.content_rect(tc, tr);
    if content != before {
        sync_content_rect(renderer, chrome, &content);
        mgr.send_foreground(ClientMessage::Resize {
            cols: content.width,
            rows: content.height,
        })
        .await?;
    }
    chrome.paint(renderer, tc, tr, compositor_theme, focused_pane_rect)?;
    renderer.flush()?;
    Ok(true)
}

/// Go to a session, a tab, or a pane, anywhere: leave any live view, re-point
/// the renderer at the content rect, hand the screen to the target's server,
/// attach and switch.
///
/// The ONE implementation of "go to that node". The session manager's three
/// switch arms and the sidebar's `PluginAction::JumpTo` both route through it,
/// so the two surfaces cannot drift -- which matters most above pane level,
/// where "that node's current focus" is resolved by the server (`Attach` lands
/// on a session's current tab and pane; `SessionSwitchTab` on a tab's focused
/// pane) and a second client-side answer could only disagree with it.
///
/// The session-manager teardown (closing the overlay, clearing it) stays at
/// those call sites: it is about the overlay, not about the jump.
#[allow(clippy::too_many_arguments)]
async fn switch_to_target(
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    chrome: &mut crate::client::chrome::Chrome,
    views: &[crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    mouse_grab: &mut Option<MouseGrab>,
    last_local_session: &mut Option<String>,
    current_attached: &mut Option<(ConnId, String)>,
    previous_attached: &mut Option<(ConnId, String)>,
    target: JumpTarget,
) -> Result<()> {
    let server = target.conn().clone();
    let session = target.session().to_string();
    // A live view masks the switched-to session: tear it down before handing
    // off the screen.
    leave_active_view(mgr, views, active_view, active_view_id, chrome, mouse_grab).await?;
    // Leaving the view hands the screen back to the content rect: re-point the
    // renderer at it before the target server is told what size to composite.
    let content = content_rect_now(chrome)?;
    sync_content_rect(renderer, chrome, &content);
    switch_to_server(mgr, renderer, &server, content).await?;
    // The server's handle_command ignores commands from a client with no
    // attached session, so a remote switch must attach first (a harmless
    // re-attach for local). Attaching alone is what a session-level jump is.
    mgr.send(
        &server,
        ClientMessage::Attach {
            session_name: session.clone(),
        },
    )
    .await?;
    let narrow = match &target {
        JumpTarget::Session { .. } => None,
        JumpTarget::Tab { tab_index, .. } => Some(RemuxCommand::SessionSwitchTab {
            session: session.clone(),
            tab_index: *tab_index,
        }),
        JumpTarget::Pane {
            tab_index,
            pane_id,
            hide_popup,
            ..
        } => Some(RemuxCommand::SessionSwitchPane {
            session: session.clone(),
            tab_index: *tab_index,
            pane_id: *pane_id,
            hide_popup: *hide_popup,
        }),
    };
    if let Some(cmd) = narrow {
        mgr.send(&server, ClientMessage::Command(cmd)).await?;
    }
    mgr.send(
        &server,
        ClientMessage::ModeChanged {
            mode: "NORMAL".to_string(),
        },
    )
    .await?;
    if server == ConnId::Local {
        *last_local_session = Some(session.clone());
    }
    record_switch(current_attached, previous_attached, server, session);
    Ok(())
}

/// What the session tree from `src` makes of a waiting cell lookup.
#[derive(Debug, Clone, PartialEq, Eq)]
enum LookupResolve {
    /// The View or the cell changed since the ask: drop it quietly.
    ViewChanged,
    NotInTab,
    /// The pane is there, as a jump to it that hides the tab's popup.
    Found(JumpTarget),
}

/// Whether `pending` still describes what is on screen: the same View, and
/// either its focused cell (a key acts on the focused cell) or the same cell
/// on the same pane (a menu row names its cell).
fn lookup_applies(
    pending: &PendingCellLookup,
    view: Option<&crate::client::view::ClientView>,
) -> bool {
    let Some(v) = view.filter(|v| v.id == pending.view) else {
        return false;
    };
    if pending.needs_focus {
        v.cells.get(v.focused).map(|c| c.id) == Some(pending.cell)
    } else {
        v.cells
            .iter()
            .any(|c| c.id == pending.cell && c.conn == pending.conn && c.pane_id == pending.pane_id)
    }
}

/// Resolve `pending` against a session tree that came from its connection.
fn resolve_cell_lookup(
    pending: &PendingCellLookup,
    applies: bool,
    folders: &[crate::protocol::FolderTreeEntry],
    unfiled: &[crate::protocol::SessionTreeEntry],
) -> LookupResolve {
    if !applies {
        return LookupResolve::ViewChanged;
    }
    match crate::client::tree_model::locate_pane(folders, unfiled, pending.pane_id) {
        None => LookupResolve::NotInTab,
        Some((session, tab_index)) => LookupResolve::Found(JumpTarget::Pane {
            conn: pending.conn.clone(),
            session,
            tab_index,
            pane_id: pending.pane_id,
            hide_popup: true,
        }),
    }
}

/// Go to `target`, which a menu or a tree named, once it is known to exist.
///
/// Everything a user picks from a list goes through here, because the list can
/// be older than a deletion. On the foreground server and outside a View, the
/// client stays attached through a refused `Attach`, so the jump goes first and
/// keys typed behind it reach the target; the session list that follows puts the
/// names back if the target was gone. Anywhere else the switch detaches the
/// client, so it waits for the list and does not happen if the target is gone.
///
/// A jump is dropped while a check owes an attach, for the reason Alt+o is.
///
/// Returns whether the client switched now. A caller leaves the sidebar only
/// then, so a dropped jump keeps the keyboard where it was; a waiting jump
/// leaves it when the reply switches.
#[allow(clippy::too_many_arguments)]
async fn request_jump(
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    chrome: &mut crate::client::chrome::Chrome,
    views: &[crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    mouse_grab: &mut Option<MouseGrab>,
    last_local_session: &mut Option<String>,
    current_attached: &mut Option<(ConnId, String)>,
    previous_attached: &mut Option<(ConnId, String)>,
    attach_check: &mut Option<AttachCheck>,
    target: JumpTarget,
    then: Option<RemuxCommand>,
) -> Result<bool> {
    if attach_check.as_ref().is_some_and(AttachCheck::owes_attach) {
        log::debug!("jump to {target:?}: dropped, an attach is still being settled");
        return Ok(false);
    }
    let conn = target.conn().clone();
    if mgr.is_foreground(&conn) && active_view.is_none() {
        let before = SessionNames {
            current: current_attached.clone(),
            previous: previous_attached.clone(),
            last_local: last_local_session.clone(),
        };
        let session = target.session().to_string();
        switch_to_target(
            mgr,
            renderer,
            chrome,
            views,
            active_view,
            active_view_id,
            mouse_grab,
            last_local_session,
            current_attached,
            previous_attached,
            target,
        )
        .await?;
        if let Some(cmd) = then {
            mgr.send(&conn, ClientMessage::Command(cmd)).await?;
        }
        mgr.send(&conn, ClientMessage::ListSessions).await?;
        *attach_check = Some(AttachCheck::Jumped {
            conn,
            session,
            before: Box::new(before),
        });
        return Ok(true);
    }
    if let ConnId::Remote(name) = &conn {
        if mgr.remote_state(name) != RemoteState::Connected {
            if let Err(e) = mgr.connect_remote(name).await {
                log::warn!("jump to {target:?}: dropped, '{name}' did not connect: {e:#}");
                return Ok(false);
            }
        }
    }
    mgr.send(&conn, ClientMessage::ListSessions).await?;
    *attach_check = Some(AttachCheck::Jump {
        target,
        then,
        origin_view: *active_view_id,
    });
    Ok(false)
}

/// Act on what a sidebar plugin asked for after an input event.
///
/// Both focus-leaving arms go through `Chrome::leave_sidebar` so the panel the
/// user was on is remembered: `focus_edge` comes back to it rather than
/// resetting to the first panel.
/// Carry out one [`PluginRequest`] on behalf of the panel at `(si, pi)`.
///
/// This is where a panel's "list me this directory" becomes a message to a
/// specific server. The mapping lives here, not in the plugin, for the reason
/// [`PluginRequest`] gives.
#[allow(clippy::too_many_arguments)]
async fn dispatch_plugin_request(
    si: usize,
    pi: usize,
    req: crate::client::sidebar::PluginRequest,
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    chrome: &mut crate::client::chrome::Chrome,
    views: &[crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    mouse_grab: &mut Option<MouseGrab>,
    last_local_session: &mut Option<String>,
    current_attached: &mut Option<(ConnId, String)>,
    previous_attached: &mut Option<(ConnId, String)>,
    live_sessions: &HashMap<ConnId, Vec<String>>,
) {
    use crate::client::sidebar::PluginRequest;
    let key = (si, pi);
    match req {
        // Every request is routed by the PANEL, not by `foreground()`.
        //
        // They used to use `mgr.foreground()`, under a comment arguing the two
        // were equal by construction because `PluginEvent::FocusedCwd` is
        // broadcast for the foreground connection alone. They are equal in the
        // steady state, and the construction has a window: `foreground()` moves
        // on the switch, while the panel only learns of it from the new
        // connection's first tree push. Press Enter in between and `OpenInSplit`
        // carried the OLD machine's path to the NEW machine, where the editor
        // silently created an empty file with a plausible name. `ListDirectory`
        // merely stuck on "loading…", because the reply's conn no longer matched
        // what the panel was correlating on -- which is the same disagreement,
        // showing its harmless face.
        PluginRequest::ListDirectory { conn, path } => {
            if let Err(e) = mgr.send(&conn, ClientMessage::ListDirectory { path }).await {
                log::warn!("sidebar: ListDirectory for panel {key:?} failed: {e:#}");
            }
        }
        PluginRequest::OpenInSplit {
            conn,
            path,
            command,
            vertical,
        } => {
            // A client showing a view is detached, and the server opens the
            // split in the attached session, so it would drop this request.
            // The Attach inside `switch_to_target` must be sent first, on the
            // same connection, because the server handles one client's
            // messages in order.
            if active_view.is_some() {
                let session = mgr
                    .connected_ids()
                    .contains(&conn)
                    .then(|| {
                        session_to_open_file_in(
                            &conn,
                            live_sessions.get(&conn).map_or(&[], Vec::as_slice),
                            current_attached.as_ref(),
                            previous_attached.as_ref(),
                            last_local_session.as_deref(),
                        )
                    })
                    .flatten();
                let Some(session) = session else {
                    log::warn!(
                        "sidebar: OpenInSplit for panel {key:?} dropped: this client has no \
live session to return to on {conn:?}, so the view stays"
                    );
                    return;
                };
                let target = JumpTarget::Session {
                    conn: conn.clone(),
                    session,
                };
                if let Err(e) = switch_to_target(
                    mgr,
                    renderer,
                    chrome,
                    views,
                    active_view,
                    active_view_id,
                    mouse_grab,
                    last_local_session,
                    current_attached,
                    previous_attached,
                    target,
                )
                .await
                {
                    log::warn!("sidebar: leaving the view to open a file failed: {e:#}");
                    return;
                }
            }
            if let Err(e) = mgr
                .send(
                    &conn,
                    ClientMessage::OpenInSplit {
                        path,
                        command,
                        vertical,
                    },
                )
                .await
            {
                log::warn!("sidebar: OpenInSplit for panel {key:?} failed: {e:#}");
            }
        }
        PluginRequest::RefreshQuota { conn } => {
            if let Err(e) = mgr.send(&conn, ClientMessage::RefreshQuota).await {
                log::warn!("sidebar: RefreshQuota for panel {key:?} failed: {e:#}");
            }
        }
    }
}

/// The session to re-attach on `conn` so that a file opened from inside a view
/// has a session to open in: the most recent one this client was attached to
/// on that connection, if it is still `live`.
///
/// `conn` is the machine the file is on, so a session on any other connection
/// is never an answer. `None` means the caller must stay in the view. A dead
/// session is not an answer either, because the server refuses the Attach only
/// after the view has been torn down.
fn session_to_open_file_in(
    conn: &ConnId,
    live: &[String],
    current: Option<&(ConnId, String)>,
    previous: Option<&(ConnId, String)>,
    last_local: Option<&str>,
) -> Option<String> {
    [current, previous]
        .into_iter()
        .flatten()
        .filter(|(c, _)| c == conn)
        .map(|(_, session)| session.as_str())
        .chain(last_local.filter(|_| *conn == ConnId::Local))
        .find(|session| live.iter().any(|l| l == session))
        .map(str::to_owned)
}

/// The pane the user is focused on, read out of a session tree: the current
/// session's active tab's focused pane.
///
/// All three qualifiers matter. `is_focused` is per-tab, so every tab names one
/// and `is_active` is what picks between them; `is_current` is per-recipient, so
/// it names the session THIS client is attached to on that server.
///
/// Returns the ENTRY rather than one field of it, because two broadcasts are
/// derived from the same answer -- [`PluginEvent::FocusedCwd`] takes its `cwd`
/// and [`PluginEvent::FocusedPane`] its `id`. One walk is what keeps them
/// agreeing about WHICH pane: split into two walks they could drift, and a
/// panel marking one pane while another browsed a different pane's directory is
/// the same disagreement `PluginRequest`'s note records for `foreground()`
/// against the tree.
fn focused_pane<'a>(
    folders: &'a [crate::protocol::FolderTreeEntry],
    unfiled: &'a [crate::protocol::SessionTreeEntry],
) -> Option<&'a crate::protocol::PaneTreeEntry> {
    folders
        .iter()
        .flat_map(|f| f.sessions.iter())
        .chain(unfiled.iter())
        .find(|s| s.is_current)
        .and_then(active_tab_focused_pane)
}

/// `focus`, the pane the foreground server's session tree last named, if it
/// still says where the user is.
///
/// It is only refreshed by a tree push from the foreground server, so it goes
/// stale in three ways: the tree is unsubscribed, the connection drops (the
/// reconcile then forgets it, so both read as "not in `subscribed`"), or another
/// server comes to the foreground. A stale focus would suppress notifications
/// for a pane the user is no longer looking at.
fn current_tree_focus(
    focus: Option<(ConnId, crate::protocol::PaneId)>,
    subscribed: &std::collections::HashSet<ConnId>,
    is_foreground: impl Fn(&ConnId) -> bool,
) -> Option<(ConnId, crate::protocol::PaneId)> {
    focus.filter(|(conn, _)| subscribed.contains(conn) && is_foreground(conn))
}

/// A session's active tab's focused pane. `None` when no tab is marked active
/// (an older peer) or the active tab marks no focused pane.
fn active_tab_focused_pane(
    session: &crate::protocol::SessionTreeEntry,
) -> Option<&crate::protocol::PaneTreeEntry> {
    session
        .tabs
        .iter()
        .find(|t| t.is_active)
        .and_then(|t| t.panes.iter().find(|p| p.is_focused))
}

/// The pane `Prefix+w a` adds to a view: the target session's active tab's
/// focused pane.
///
/// The session is `want` by name when given (the caller passes it only when
/// `current_attached` is on the SAME connection as the tree, so a same-named
/// session on another machine can never match), else the one marked
/// `is_current`.
///
/// `is_focused` is per-tab -- every tab names one -- so `is_active` is what
/// picks the tab. That field is `#[serde(default)]`: an older peer marks no tab
/// at all, and only then does this fall back to the first focused pane in tab
/// order, which is the best that tree can say.
fn view_add_target(
    folders: &[crate::protocol::FolderTreeEntry],
    unfiled: &[crate::protocol::SessionTreeEntry],
    want: Option<&str>,
) -> Option<crate::protocol::PaneId> {
    let session = folders
        .iter()
        .flat_map(|f| f.sessions.iter())
        .chain(unfiled.iter())
        .find(|s| match want {
            Some(name) => s.name == name,
            None => s.is_current,
        })?;
    if session.tabs.iter().any(|t| t.is_active) {
        return active_tab_focused_pane(session).map(|p| p.id);
    }
    log::debug!(
        "view: session {:?} marks no active tab (older peer?); taking the first focused pane",
        session.name
    );
    session
        .tabs
        .iter()
        .flat_map(|t| t.panes.iter())
        .find(|p| p.is_focused)
        .map(|p| p.id)
}

/// Make sure every live connection carries this push subscription, and forget
/// the ones that went away.
///
/// Reconciled once per loop pass rather than at each connect site: remotes are
/// dialled from five different places (startup auto-connect, the session
/// manager, a lazy view-cell connect, a background dial completing, a foreground
/// handoff), and a subscription missed at any one of them is a panel that
/// silently stops updating for that server.
///
/// One function for both pushes. They differ only in the message and the label,
/// and the part that is easy to get wrong -- forgetting a dropped connection, so
/// that reconnecting re-subscribes -- should exist once.
async fn reconcile_push_subscription(
    wanted: bool,
    subscribed: &mut std::collections::HashSet<ConnId>,
    mgr: &mut ConnectionManager,
    subscribe: ClientMessage,
    what: &str,
) {
    if !wanted {
        return;
    }
    let live = mgr.connected_ids();
    for id in &live {
        if subscribed.insert(id.clone()) {
            log::debug!("sidebar: subscribing to {what} on {id:?}");
            if let Err(e) = mgr.send(id, subscribe.clone()).await {
                log::warn!("sidebar: subscribing to {what} on {id:?} failed: {e:#}");
                subscribed.remove(id);
            }
        }
    }
    // A dropped connection must be forgotten, or reconnecting it would never
    // re-subscribe (the server forgets the subscription along with the client
    // that held it).
    subscribed.retain(|id| live.contains(id));
}

/// What the panels are told of a report from `src`, or `None` when that
/// connection is gone: a report queued before a disconnect is read after the
/// panels dropped that machine's numbers, and the account may be another one
/// after a reconnect.
fn quota_event(
    src: &ConnId,
    providers: Vec<crate::protocol::ProviderQuota>,
    connected: &[ConnId],
) -> Option<crate::client::sidebar::PluginEvent> {
    connected
        .contains(src)
        .then(|| crate::client::sidebar::PluginEvent::Quota {
            conn: src.clone(),
            providers,
        })
}

/// Keep the quota subscription on `wanted` alone, and on nobody for `None`.
///
/// Never on every connection, as the other pushes are: the subscription makes
/// that machine run its agents' CLIs.
async fn reconcile_quota_subscription(
    wanted: Option<ConnId>,
    subscribed: &mut Option<ConnId>,
    mgr: &mut ConnectionManager,
) {
    if *subscribed == wanted {
        return;
    }
    if let Some(old) = subscribed.take() {
        // A dropped connection took its subscription with it. Forgetting it
        // here is what subscribes again after a reconnect.
        if mgr.connected_ids().contains(&old) {
            log::debug!("sidebar: unsubscribing from the quota on {old:?}");
            if let Err(e) = mgr.send(&old, ClientMessage::UnsubscribeQuota).await {
                log::warn!("sidebar: UnsubscribeQuota to {old:?} failed: {e:#}");
            }
        }
    }
    if let Some(new) = wanted {
        log::debug!("sidebar: subscribing to the quota on {new:?}");
        match mgr.send(&new, ClientMessage::SubscribeQuota).await {
            Ok(()) => *subscribed = Some(new),
            Err(e) => log::warn!("sidebar: SubscribeQuota to {new:?} failed: {e:#}"),
        }
    }
}

/// What a sidebar change needs to repaint, borrowed from the client loop.
struct SidebarApply<'a> {
    renderer: &'a mut Renderer,
    chrome: &'a mut crate::client::chrome::Chrome,
    mgr: &'a mut ConnectionManager,
    views: &'a mut [crate::client::view::ClientView],
    active_view: Option<usize>,
    input: &'a InputHandler,
    whichkey: &'a mut WhichKeyPopup,
    theme: &'a crate::config::theme::Theme,
    compositor_theme: &'a crate::config::theme::CompositorTheme,
    view_border_style: &'a crate::config::BorderStyle,
    which_key_position: &'a crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&'a crate::protocol::PaneRect>,
    /// The cursor the shell last reported: `(x, y, visible)`.
    cursor: (u16, u16, bool),
}

/// Apply a sidebar intent and bring the screen, the server's `Resize`, the
/// persisted state and any live view into agreement with it.
///
/// The one path for the keyboard (`Prefix b ...`) and the mouse (the collapse
/// chip and a collapsed strip), so both leave identical state, a live view
/// included.
async fn apply_sidebar_intent(ctx: SidebarApply<'_>, intent: SidebarIntent) -> Result<()> {
    let SidebarApply {
        renderer,
        chrome,
        mgr,
        views,
        active_view,
        input,
        whichkey,
        theme,
        compositor_theme,
        view_border_style,
        which_key_position,
        viewport_top,
        focused_pane_rect,
        cursor: (last_cursor_x, last_cursor_y, last_cursor_visible),
    } = ctx;
    let (tc, tr) = renderer.size();
    // Tear the which-key popup down HERE -- before
    // the refusal gate below can `continue`, and
    // unconditionally, the way every other
    // client-action arm does it.
    //
    // This arm used to have no `whichkey` teardown
    // at all and lean on a side effect: a toggle
    // that moves the content rect sends a `Resize`,
    // the server answers with a `FullRender`, and
    // the full repaint incidentally erased the
    // popup. Every intent that changes NOTHING --
    // a toggle for an edge with no sidebar
    // configured, a cycle with no sidebars, a focus
    // refused because a view owns the keyboard --
    // repainted nothing (`Chrome::paint` over zero
    // panel rects emits zero bytes) and stranded
    // the popup on screen forever, while the mode
    // reset underneath it fed the next keystroke
    // straight to the shell.
    let tore_down_popup = whichkey.visible;
    if tore_down_popup {
        whichkey.hide();
        renderer.clear_overlay()?;
    }
    // FOCUS intents are refused while a view is live.
    // A panel CAN hold the keyboard there -- a
    // directional key deliberately hands it one --
    // so this is a deliberate scope choice, not a
    // technical impossibility: these name an EDGE
    // with no regard for where the user is, so
    // `Prefix b H` would pull them out of a cell
    // they never left. Lifting it is a decision
    // about behaviour, not a bug to fix.
    // TOGGLE is honoured: the view is
    // composited into the content rect now, and the
    // panels it would show or hide are on screen next
    // to it, so a toggle that did nothing would read as
    // a dropped keypress. Logged either way, because a
    // no-op that leaves no trace reads as one too.
    if active_view.is_some() && !matches!(intent, SidebarIntent::Toggle(_)) {
        log::debug!("sidebar: ignoring {intent:?} -- a view owns the keyboard");
        // Nothing else runs, so the popup teardown
        // above needs its own repaint: `paint_view`
        // is what puts the view's cells and its
        // cursor back after `clear_overlay`.
        if tore_down_popup {
            if let Some(av) = active_view {
                paint_view(
                    &mut *renderer,
                    chrome,
                    &views[av],
                    input,
                    whichkey,
                    theme,
                    compositor_theme,
                    view_border_style,
                    which_key_position,
                    viewport_top,
                    focused_pane_rect,
                )?;
            }
        }
        return Ok(());
    }
    let before = chrome.content_rect(tc, tr);
    // Snapshot of everything that OUTLIVES this
    // client, so the save below fires on a real
    // change and only on a real change. Comparing
    // state rather than naming the intents keeps
    // this correct for `Focus` (which opens a hidden
    // sidebar) and for the resize/weight commands a
    // later phase adds, and keeps a no-op toggle --
    // including every toggle with no sidebar
    // configured -- from writing a file at all.
    let persisted_before = crate::client::sidebar_state::SidebarState::from_chrome(chrome);
    match intent {
        SidebarIntent::Toggle(edge) => {
            chrome.toggle_edge(edge);
        }
        SidebarIntent::Focus(edge) => {
            chrome.focus_edge(edge, tc, tr);
        }
        SidebarIntent::Cycle => chrome.cycle_focus(tc, tr),
    }
    if crate::client::sidebar_state::SidebarState::from_chrome(chrome) != persisted_before {
        crate::client::sidebar_state::save(chrome);
    }
    // Showing or hiding a sidebar moves the content
    // rect, which is the server's whole world: the
    // origin and the `Resize` must travel together
    // (see `sync_content_rect`). Focus/cycle leave
    // the geometry alone, so nothing is sent.
    let content = chrome.content_rect(tc, tr);
    if content != before {
        sync_content_rect(&mut *renderer, chrome, &content);
        mgr.send_foreground(ClientMessage::Resize {
            cols: content.width,
            rows: content.height,
        })
        .await?;
    }
    match active_view {
        // A live view owns the screen: its cells just
        // changed size with the content rect, so
        // re-demand their panes and recomposite -- the
        // same pair the SIGWINCH path runs, for the
        // same reason. `paint_view` paints the panels.
        Some(av) => {
            subscribe_view_cells(mgr, chrome, renderer, &mut views[av], view_border_style).await?;
            paint_view(
                &mut *renderer,
                chrome,
                &views[av],
                input,
                whichkey,
                theme,
                compositor_theme,
                view_border_style,
                which_key_position,
                viewport_top,
                focused_pane_rect,
            )?;
        }
        None => {
            chrome.paint(
                renderer,
                tc,
                tr,
                compositor_theme,
                focused_pane_rect.filter(|_| active_view.is_none()),
            )?;
            // `clear_overlay` replays the front
            // buffer with the cursor hidden, and
            // only `paint_panel` puts it back --
            // so with no panel on screen (which is
            // exactly the no-op case above) the
            // shell would be left with no cursor.
            if tore_down_popup {
                renderer.restore_cursor(last_cursor_x, last_cursor_y, last_cursor_visible)?;
            }
            renderer.flush()?;
        }
    }
    Ok(())
}

/// What a resize drag is moving.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResizeTarget {
    SidebarEdge {
        sidebar: usize,
    },
    PanelRule {
        sidebar: usize,
        before: usize,
        after: usize,
    },
    /// A split of a View's tree, which lives on the local server.
    ViewSplit {
        view: ViewId,
        path: Vec<bool>,
        direction: crate::server::layout::Direction,
        /// How far the press was past the split's boundary, kept so the
        /// boundary does not jump to the pointer.
        grab: i32,
    },
}

impl ResizeTarget {
    fn of_handle(h: crate::client::chrome::DragHandle) -> Self {
        use crate::client::chrome::DragHandle;
        match h {
            DragHandle::Edge { sidebar } => ResizeTarget::SidebarEdge { sidebar },
            DragHandle::Rule {
                sidebar,
                before,
                after,
            } => ResizeTarget::PanelRule {
                sidebar,
                before,
                after,
            },
        }
    }

    fn sidebar(&self) -> Option<usize> {
        match *self {
            ResizeTarget::SidebarEdge { sidebar } | ResizeTarget::PanelRule { sidebar, .. } => {
                Some(sidebar)
            }
            ResizeTarget::ViewSplit { .. } => None,
        }
    }
}

/// What a press on a sidebar handle remembers until its release.
struct SidebarPress {
    /// `sidebar.json` is written on release only when the state differs from
    /// this.
    persisted: crate::client::sidebar_state::SidebarState,
    /// The weights a rule press replaced with cell counts, put back when the
    /// release finds every panel where the press found it.
    weights: Option<Vec<u16>>,
    panels: Vec<(usize, usize, crate::server::layout::Rect)>,
}

/// What a resize gesture remembers from its press, by kind of target.
enum PressState {
    Sidebar(SidebarPress),
    /// The ratio the pointer last asked for. The View is not laid out from it:
    /// the divider moves when the local server's `ViewList` comes back.
    View {
        ratio: Option<f32>,
        sides: (Vec<u64>, Vec<u64>),
    },
}

/// A live resize drag, from press to release.
struct ResizeDrag {
    gesture: crate::client::drag::DragGesture<ResizeTarget>,
    press: PressState,
    /// Where every `Resize` of the gesture goes: the foreground at the press.
    /// A change of foreground ends the gesture, and its owed send still goes
    /// here, to the server whose content it resized.
    conn: ConnId,
    resizes_sent: u32,
}

impl ResizeDrag {
    fn press(
        chrome: &mut crate::client::chrome::Chrome,
        target: ResizeTarget,
        at: (u16, u16),
        (tc, tr): (u16, u16),
        conn: ConnId,
    ) -> Option<Self> {
        let persisted = crate::client::sidebar_state::SidebarState::from_chrome(chrome);
        let panels = chrome.panel_rects(tc, tr);
        // A rule drag without the rescale would set two weights to cell
        // counts beside weights that are not, which moves every other panel.
        let weights = match target {
            ResizeTarget::PanelRule { sidebar, .. } => {
                let Some(old) = chrome.rescale_weights_to_cells(sidebar, tc, tr) else {
                    log::debug!(
                        "sidebar drag: refused {target:?}: its weights cannot be rescaled \
                         without moving a panel"
                    );
                    return None;
                };
                Some(old)
            }
            ResizeTarget::SidebarEdge { .. } | ResizeTarget::ViewSplit { .. } => None,
        };
        log::debug!("sidebar drag: start {target:?} at ({}, {})", at.0, at.1);
        Some(Self {
            gesture: crate::client::drag::DragGesture::press(target, at),
            press: PressState::Sidebar(SidebarPress {
                persisted,
                weights,
                panels,
            }),
            conn,
            resizes_sent: 0,
        })
    }

    /// A drag of the View split `split`, pressed at `at` (terminal
    /// coordinates) and `grab` cells past its boundary. A View's layout is the
    /// local server's whichever connection is in the foreground.
    fn view_split(
        view: ViewId,
        split: crate::server::layout::SplitGeom,
        sides: (Vec<u64>, Vec<u64>),
        grab: i32,
        at: (u16, u16),
    ) -> Self {
        let target = ResizeTarget::ViewSplit {
            view,
            path: split.path,
            direction: split.direction,
            grab,
        };
        log::debug!("view drag: start {target:?} at ({}, {})", at.0, at.1);
        Self {
            gesture: crate::client::drag::DragGesture::press(target, at),
            press: PressState::View { ratio: None, sides },
            conn: ConnId::Local,
            resizes_sent: 0,
        }
    }

    /// Whether this drag can no longer apply: a prompt, an overlay or a menu
    /// owns the screen, or what it resizes is gone from it.
    fn interrupted(&self, input: &InputHandler, foreground: &ConnId, view: Option<ViewId>) -> bool {
        let screen_taken =
            input.mode != Mode::Normal || input.has_overlay() || input.context_menu.is_some();
        screen_taken
            || match &self.gesture.target {
                ResizeTarget::ViewSplit { view: id, .. } => view != Some(*id),
                ResizeTarget::SidebarEdge { .. } | ResizeTarget::PanelRule { .. } => {
                    foreground != &self.conn
                }
            }
    }
}

/// The split a View drag holds, if the View on screen still has it at the
/// same path, with the same direction and the same cells on each side as at
/// the press. `content` is the rect the View is drawn in.
fn view_drag_split(
    content: crate::server::layout::Rect,
    views: &[crate::client::view::ClientView],
    active_view: Option<usize>,
    drag: &ResizeDrag,
) -> Option<crate::server::layout::SplitGeom> {
    let (
        ResizeTarget::ViewSplit {
            view,
            path,
            direction,
            ..
        },
        PressState::View { sides, .. },
    ) = (&drag.gesture.target, &drag.press)
    else {
        return None;
    };
    let area = crate::server::layout::Rect {
        x: 0,
        y: 0,
        width: content.width,
        height: content.height,
    };
    active_view
        .and_then(|av| views.get(av))
        .filter(|v| v.id == *view)
        .filter(|v| crate::client::view::view_split_sides(v, path).as_ref() == Some(sides))
        .and_then(|v| crate::client::view::view_split_by_path(v, area, path, direction))
}

/// The message for the ratio a View drag still owes, if it owes one and the
/// split is still the one it was asked for. A ratio for a split that has gone
/// is dropped: the path may name another split by now.
fn owed_view_ratio(
    content: crate::server::layout::Rect,
    views: &[crate::client::view::ClientView],
    active_view: Option<usize>,
    drag: &mut ResizeDrag,
) -> Option<ClientMessage> {
    let valid = view_drag_split(content, views, active_view, drag).is_some();
    let (
        ResizeTarget::ViewSplit {
            view,
            path,
            direction,
            ..
        },
        PressState::View { ratio, sides },
    ) = (&drag.gesture.target, &mut drag.press)
    else {
        return None;
    };
    if !valid {
        *ratio = None;
    }
    let ratio = (*ratio)?;
    Some(ClientMessage::ViewSetSplitRatio {
        id: *view,
        path: path.clone(),
        direction: direction.clone(),
        first_cells: sides.0.clone(),
        second_cells: sides.1.clone(),
        ratio,
    })
}

/// Send a View drag's owed ratio to the local server, whatever connection is
/// in the foreground, because a View's layout is the local server's.
async fn send_view_ratio(
    mgr: &mut ConnectionManager,
    content: crate::server::layout::Rect,
    views: &[crate::client::view::ClientView],
    active_view: Option<usize>,
    drag: &mut ResizeDrag,
) -> Result<()> {
    if let Some(msg) = owed_view_ratio(content, views, active_view, drag) {
        mgr.send(&ConnId::Local, msg).await?;
        drag.resizes_sent += 1;
    }
    Ok(())
}

/// Apply the pointer at `at` to a View split drag. `false` when the View on
/// screen no longer has the split: another View was entered, or a `ViewList`
/// re-laid this one. A ratio still owed then is dropped.
fn move_view_drag(
    content: crate::server::layout::Rect,
    views: &[crate::client::view::ClientView],
    active_view: Option<usize>,
    drag: &mut ResizeDrag,
    at: (u16, u16),
) -> bool {
    let split = view_drag_split(content, views, active_view, drag);
    let (ResizeTarget::ViewSplit { grab, .. }, PressState::View { ratio, .. }) =
        (&drag.gesture.target, &mut drag.press)
    else {
        return true;
    };
    let Some(split) = split else {
        *ratio = None;
        return false;
    };
    let x =
        at.0.saturating_sub(content.x)
            .min(content.width.saturating_sub(1));
    let y =
        at.1.saturating_sub(content.y)
            .min(content.height.saturating_sub(1));
    // Until a ratio is asked for, a pointer that would leave the boundary
    // where it is asks for nothing. `ratio_for` is in cells, not the stored
    // ratio, so sending it would eject an automatic View with no cell moved.
    if ratio.is_none() && crate::server::layout::grab_offset(&split, x, y) == *grab {
        return true;
    }
    let wanted = crate::client::view::view_split_ratio(&split, *grab, x, y);
    if *ratio != Some(wanted) {
        *ratio = Some(wanted);
        drag.gesture.mark_dirty();
    }
    true
}

/// Tell `conn` the content size, and re-demand a View's cells, which are
/// sized to the content rect. The same pair the keyboard path sends.
#[allow(clippy::too_many_arguments)]
async fn send_drag_resize(
    conn: &ConnId,
    mgr: &mut ConnectionManager,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    views: &mut [crate::client::view::ClientView],
    active_view: Option<usize>,
    view_border_style: &crate::config::BorderStyle,
) -> Result<()> {
    let (tc, tr) = renderer.size();
    let content = chrome.content_rect(tc, tr);
    mgr.send(
        conn,
        ClientMessage::Resize {
            cols: content.width,
            rows: content.height,
        },
    )
    .await?;
    if let Some(av) = active_view {
        subscribe_view_cells(mgr, chrome, renderer, &mut views[av], view_border_style).await?;
    }
    Ok(())
}

/// Apply the pointer at `at` to a live drag: a sidebar's layout follows at
/// once, and the server hears of a change at most once per
/// [`crate::client::drag::RESIZE_INTERVAL`]. `false` when the drag can no
/// longer apply and must end.
async fn move_resize_drag(
    ctx: SidebarApply<'_>,
    drag: &mut ResizeDrag,
    at: (u16, u16),
) -> Result<bool> {
    let SidebarApply {
        renderer,
        chrome,
        mgr,
        views,
        active_view,
        input,
        whichkey,
        theme,
        compositor_theme,
        view_border_style,
        which_key_position,
        viewport_top,
        focused_pane_rect,
        ..
    } = ctx;
    if !drag.gesture.moved(at) {
        return Ok(true);
    }
    let (tc, tr) = renderer.size();
    let before = chrome.content_rect(tc, tr);
    let (x, y) = at;
    let changed = match drag.gesture.target {
        ResizeTarget::SidebarEdge { sidebar } => chrome.drag_edge_to(sidebar, x, y, tc, tr),
        ResizeTarget::PanelRule {
            sidebar,
            before,
            after,
        } => chrome.drag_rule_to(sidebar, before, after, x, y, tc, tr),
        ResizeTarget::ViewSplit { .. } => {
            let content = chrome.content_rect(tc, tr);
            if !move_view_drag(content, views, active_view, drag, at) {
                return Ok(false);
            }
            if drag.gesture.send_due(Instant::now()) {
                send_view_ratio(mgr, content, views, active_view, drag).await?;
            }
            return Ok(true);
        }
    };
    if !changed {
        return Ok(true);
    }
    let content = chrome.content_rect(tc, tr);
    if content != before {
        sync_content_rect(&mut *renderer, chrome, &content);
        drag.gesture.mark_dirty();
    }
    if drag.gesture.send_due(Instant::now()) {
        send_drag_resize(
            &drag.conn,
            mgr,
            chrome,
            renderer,
            views,
            active_view,
            view_border_style,
        )
        .await?;
        drag.resizes_sent += 1;
    }
    match active_view {
        Some(av) => paint_view(
            &mut *renderer,
            chrome,
            &views[av],
            input,
            whichkey,
            theme,
            compositor_theme,
            view_border_style,
            which_key_position,
            viewport_top,
            focused_pane_rect,
        )?,
        None => {
            chrome.paint(renderer, tc, tr, compositor_theme, focused_pane_rect)?;
            renderer.flush()?;
        }
    }
    Ok(true)
}

/// The trailing send of a drag whose pointer stopped inside an interval.
async fn tick_resize_drag(ctx: SidebarApply<'_>, drag: &mut ResizeDrag) -> Result<()> {
    if !drag.gesture.send_due(Instant::now()) {
        return Ok(());
    }
    if let ResizeTarget::ViewSplit { .. } = drag.gesture.target {
        let (tc, tr) = ctx.renderer.size();
        let content = ctx.chrome.content_rect(tc, tr);
        send_view_ratio(ctx.mgr, content, ctx.views, ctx.active_view, drag).await?;
    } else {
        send_drag_resize(
            &drag.conn,
            ctx.mgr,
            ctx.chrome,
            ctx.renderer,
            ctx.views,
            ctx.active_view,
            ctx.view_border_style,
        )
        .await?;
        drag.resizes_sent += 1;
    }
    Ok(())
}

/// End a drag as a release at the last applied position: the owed send, a
/// motionless rule press's weights put back, and `sidebar.json` written if the
/// state changed since the press.
async fn finish_resize_drag(ctx: SidebarApply<'_>, drag: ResizeDrag, why: &str) -> Result<()> {
    let ResizeDrag {
        gesture,
        press,
        conn,
        mut resizes_sent,
    } = drag;
    let SidebarPress {
        persisted,
        weights,
        panels,
    } = match press {
        PressState::Sidebar(p) => p,
        press @ PressState::View { .. } => {
            let drag = ResizeDrag {
                gesture,
                press,
                conn,
                resizes_sent,
            };
            finish_view_drag(ctx, drag, why).await;
            return Ok(());
        }
    };
    let SidebarApply {
        renderer,
        chrome,
        mgr,
        views,
        active_view,
        view_border_style,
        ..
    } = ctx;
    let (tc, tr) = renderer.size();
    let (target, owed) = gesture.finish();
    if owed {
        // The connection can be gone by now (a foreground change ends the
        // gesture), and a lost `Resize` must not end the client.
        match send_drag_resize(
            &conn,
            mgr,
            chrome,
            renderer,
            views,
            active_view,
            view_border_style,
        )
        .await
        {
            Ok(()) => resizes_sent += 1,
            Err(e) => log::warn!("sidebar drag: the final Resize to {conn:?} failed: {e:#}"),
        }
    }
    if let (ResizeTarget::PanelRule { sidebar, .. }, Some(weights)) = (&target, weights) {
        if chrome.panel_rects(tc, tr) == panels {
            chrome.restore_weights(*sidebar, &weights);
        }
    }
    let saved = crate::client::sidebar_state::SidebarState::from_chrome(chrome) != persisted;
    if saved {
        crate::client::sidebar_state::save(chrome);
    }
    let (size, weights) = target
        .sidebar()
        .and_then(|i| chrome.sidebars.get(i))
        .map(|s| {
            (
                s.size,
                s.panels.iter().map(|p| p.weight).collect::<Vec<_>>(),
            )
        })
        .unwrap_or_default();
    log::debug!(
        "sidebar drag: end ({why}) size={size} weights={weights:?} saved={saved} \
         resizes_sent={resizes_sent}"
    );
    Ok(())
}

/// End a View split drag: the owed ratio goes to the local server. A press
/// released without motion owes nothing, so a click on a border changes
/// nothing.
async fn finish_view_drag(ctx: SidebarApply<'_>, mut drag: ResizeDrag, why: &str) {
    if drag.gesture.deadline().is_some() {
        let (tc, tr) = ctx.renderer.size();
        let content = ctx.chrome.content_rect(tc, tr);
        if let Err(e) =
            send_view_ratio(ctx.mgr, content, ctx.views, ctx.active_view, &mut drag).await
        {
            log::warn!("view drag: the final ratio failed: {e:#}");
        }
    }
    log::debug!(
        "view drag: end ({why}) {:?} sent={}",
        drag.gesture.target,
        drag.resizes_sent
    );
}

#[allow(clippy::too_many_arguments)]
async fn handle_plugin_action(
    action: crate::client::sidebar::PluginAction,
    chrome: &mut crate::client::chrome::Chrome,
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    theme: &crate::config::theme::CompositorTheme,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
    views: &mut [crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    mouse_grab: &mut Option<MouseGrab>,
    last_local_session: &mut Option<String>,
    current_attached: &mut Option<(ConnId, String)>,
    previous_attached: &mut Option<(ConnId, String)>,
    attach_check: &mut Option<AttachCheck>,
    input: &InputHandler,
    view_paint: ViewPaint<'_>,
) -> Result<()> {
    use crate::client::sidebar::PluginAction;
    let (c, r) = renderer.size();
    match action {
        PluginAction::None => {}
        PluginAction::Redraw => {
            chrome.paint(renderer, c, r, theme, focused_pane_rect)?;
            renderer.flush()?;
        }
        // Only `on_key` yields these, and the key gate runs them where it can
        // reach the menu state this function cannot.
        PluginAction::OpenMenu { .. } | PluginAction::RunMenuAction(_) => {
            log::warn!("sidebar: a menu action reached the plain action path");
        }
        PluginAction::LeaveTo(dir) => {
            log::debug!("sidebar: plugin asked to leave towards {dir:?}");
            chrome.leave_sidebar();
            chrome.paint(renderer, c, r, theme, focused_pane_rect)?;
            renderer.flush()?;
        }
        PluginAction::Leave => {
            // No direction, and none invented. The panel is leaving because it
            // did something (`files` opening a file in a split), and the pane
            // it wants the user in is the one the server is about to create --
            // which is where the server's own focus already goes.
            log::debug!("sidebar: plugin asked to leave");
            chrome.leave_sidebar();
            chrome.paint(renderer, c, r, theme, focused_pane_rect)?;
            renderer.flush()?;
        }
        PluginAction::JumpTo(target) => {
            log::debug!("sidebar: plugin jump to {target:?}");
            let switched = request_jump(
                mgr,
                renderer,
                chrome,
                views,
                active_view,
                active_view_id,
                mouse_grab,
                last_local_session,
                current_attached,
                previous_attached,
                attach_check,
                target,
                None,
            )
            .await?;
            if switched {
                chrome.leave_sidebar();
            }
        }
        PluginAction::EnterView(id) => {
            let ViewPaint {
                whichkey,
                theme: client_theme,
                border_style,
                which_key_position,
                viewport_top,
            } = view_paint;
            use crate::client::view::{resolve_view_entry, ViewEntry};
            match resolve_view_entry(views.iter().map(|v| v.id), *active_view, id) {
                ViewEntry::Gone => {
                    log::warn!("views panel: view {id} is gone; not entering it");
                    chrome.paint(renderer, c, r, theme, focused_pane_rect)?;
                    renderer.flush()?;
                }
                ViewEntry::OnScreen(idx) => {
                    // Already on screen. Re-entering would Detach and
                    // re-subscribe for nothing; the user asked to be IN the
                    // view, so only the keyboard moves to its cells.
                    chrome.leave_sidebar();
                    paint_view(
                        renderer,
                        chrome,
                        &views[idx],
                        input,
                        whichkey,
                        client_theme,
                        theme,
                        border_style,
                        which_key_position,
                        viewport_top,
                        focused_pane_rect,
                    )?;
                    renderer.flush()?;
                }
                ViewEntry::Enter(idx) => {
                    enter_view(
                        mgr,
                        views,
                        active_view,
                        active_view_id,
                        chrome,
                        mouse_grab,
                        idx,
                        current_attached,
                        renderer,
                        input,
                        whichkey,
                        client_theme,
                        theme,
                        border_style,
                        which_key_position,
                        viewport_top,
                        focused_pane_rect,
                    )
                    .await?;
                    renderer.flush()?;
                }
            }
        }
    }
    Ok(())
}

/// What [`enter_view`] and [`paint_view`] need beyond the state a plugin
/// action already touches, so that a sidebar panel can enter a view through
/// the same path as the switcher and the session manager.
#[derive(Clone, Copy)]
struct ViewPaint<'a> {
    whichkey: &'a WhichKeyPopup,
    theme: &'a crate::config::theme::Theme,
    border_style: &'a crate::config::BorderStyle,
    which_key_position: &'a crate::config::WhichKeyPosition,
    viewport_top: usize,
}

/// Open the rename prompt for `what`. Enter applies the name to that entity, not
/// to whatever is focused by then.
async fn open_rename_prompt(
    what: crate::client::context_menu::RenameFor,
    input: &mut InputHandler,
    renderer: &mut Renderer,
    mgr: &mut ConnectionManager,
) -> Result<()> {
    let (target, label) = match &what {
        crate::client::context_menu::RenameFor::Pane(_) => (RenameTarget::Pane, "Pane"),
        crate::client::context_menu::RenameFor::Tab(_)
        | crate::client::context_menu::RenameFor::SessionTab { .. } => (RenameTarget::Tab, "Tab"),
        crate::client::context_menu::RenameFor::Session { .. } => {
            (RenameTarget::Session, "Session")
        }
        crate::client::context_menu::RenameFor::Folder { .. } => (RenameTarget::Folder, "Folder"),
    };
    debug_assert_eq!(label, what.label());
    input.rename_overlay = Some(crate::client::input::RenameOverlay {
        buffer: String::new(),
        cursor: 0,
        target,
    });
    input.rename_explicit = Some(what);
    let (c, r) = crossterm::terminal::size()?;
    renderer.render_rename_popup("", label, c, r)?;
    renderer.flush()?;
    mgr.send_foreground(ClientMessage::ModeChanged {
        mode: "COMMAND".to_string(),
    })
    .await
}

/// Open the tab picker pinned to `conn`, moving `pane` or, with `None`, the
/// pane focused when Enter is pressed. The picker lists the tree `conn` sends
/// next and takes its source tab from that tree's current session.
async fn open_tab_picker(
    conn: ConnId,
    pane: Option<crate::protocol::PaneId>,
    input: &mut InputHandler,
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    move_follow: &mut MoveFollow,
    theme: &crate::config::theme::Theme,
) -> Result<()> {
    mgr.send(&conn, ClientMessage::ListSessionTree).await?;
    move_follow.picker_opened();
    let picker = TabPickerOverlay::for_pane(conn, pane);
    let (c, r) = crossterm::terminal::size()?;
    renderer.clear_overlay()?;
    renderer.render_whichkey_overlay(&picker.render(c, r, theme))?;
    renderer.flush()?;
    input.tab_picker = Some(picker);
    input.mode = Mode::Command;
    mgr.send_foreground(ClientMessage::ModeChanged {
        mode: "COMMAND".to_string(),
    })
    .await
}

/// Run the action of a chosen context-menu row.
#[allow(clippy::too_many_arguments)]
async fn run_menu_action(
    action: crate::client::context_menu::MenuAction,
    input: &mut InputHandler,
    chrome: &mut crate::client::chrome::Chrome,
    mgr: &mut ConnectionManager,
    renderer: &mut Renderer,
    theme: &crate::config::theme::CompositorTheme,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
    views: &mut [crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    mouse_grab: &mut Option<MouseGrab>,
    last_local_session: &mut Option<String>,
    current_attached: &mut Option<(ConnId, String)>,
    previous_attached: &mut Option<(ConnId, String)>,
    move_follow: &mut MoveFollow,
    attach_check: &mut Option<AttachCheck>,
    live_sessions: &HashMap<ConnId, Vec<String>>,
    view_paint: ViewPaint<'_>,
) -> Result<()> {
    use crate::client::context_menu::MenuAction;
    use crate::client::sidebar::PluginAction;
    log::debug!("context menu: run {action:?}");
    match action {
        MenuAction::Command(cmd) => {
            mgr.send_foreground(ClientMessage::Command(cmd)).await?;
        }
        MenuAction::Rename(what) => open_rename_prompt(what, input, renderer, mgr).await?,
        MenuAction::Jump(target) => {
            handle_plugin_action(
                PluginAction::JumpTo(target),
                chrome,
                mgr,
                renderer,
                theme,
                focused_pane_rect,
                views,
                active_view,
                active_view_id,
                mouse_grab,
                last_local_session,
                current_attached,
                previous_attached,
                attach_check,
                input,
                view_paint,
            )
            .await?;
        }
        MenuAction::JumpThen(target, then) => {
            let then = match *then {
                MenuAction::Command(cmd) => Some(cmd),
                other => {
                    log::warn!("context menu: no action follows a jump for {other:?}");
                    None
                }
            };
            let switched = request_jump(
                mgr,
                renderer,
                chrome,
                views,
                active_view,
                active_view_id,
                mouse_grab,
                last_local_session,
                current_attached,
                previous_attached,
                attach_check,
                target,
                then,
            )
            .await?;
            if switched {
                chrome.leave_sidebar();
            }
        }
        MenuAction::KillSession { conn, name } => {
            mgr.send(&conn, ClientMessage::KillSession { name }).await?;
            mgr.send(&conn, ClientMessage::ListSessionTree).await?;
        }
        MenuAction::MoveSession {
            conn,
            session,
            folder,
        } => {
            mgr.send(
                &conn,
                ClientMessage::Command(RemuxCommand::FolderMoveSession { session, folder }),
            )
            .await?;
            mgr.send(&conn, ClientMessage::ListSessionTree).await?;
        }
        MenuAction::MoveTab {
            conn,
            tab_id,
            from,
            to,
            follows,
        } => {
            // The server decides from the tab it has active, and a menu built from
            // an older tree can disagree, so every move out of the client's own
            // session is armed. `MoveFollow` records the follow when a tree shows
            // the client in `to`; a move the server does not follow stays armed,
            // as `MoveFollow` describes.
            let from_current = current_attached
                .as_ref()
                .is_some_and(|(c, s)| *c == conn && *s == from);
            if follows || from_current {
                move_follow.arm((conn.clone(), to.clone()));
            }
            mgr.send(
                &conn,
                ClientMessage::Command(RemuxCommand::TabMoveToSession { tab_id, from, to }),
            )
            .await?;
            mgr.send(&conn, ClientMessage::ListSessionTree).await?;
        }
        MenuAction::DeleteFolder { conn, name } => {
            mgr.send(
                &conn,
                ClientMessage::Command(RemuxCommand::FolderDelete(name)),
            )
            .await?;
            mgr.send(&conn, ClientMessage::ListSessionTree).await?;
        }
        MenuAction::CloseTab {
            conn,
            session,
            tab_id,
        } => {
            mgr.send(
                &conn,
                ClientMessage::Command(RemuxCommand::TabCloseById { session, tab_id }),
            )
            .await?;
            mgr.send(&conn, ClientMessage::ListSessionTree).await?;
        }
        MenuAction::ClosePane {
            conn,
            session,
            pane_id,
        } => {
            mgr.send(
                &conn,
                ClientMessage::Command(RemuxCommand::PaneCloseById { session, pane_id }),
            )
            .await?;
            mgr.send(&conn, ClientMessage::ListSessionTree).await?;
        }
        MenuAction::Request(request) => {
            dispatch_plugin_request(
                0,
                0,
                request,
                mgr,
                renderer,
                chrome,
                views,
                active_view,
                active_view_id,
                mouse_grab,
                last_local_session,
                current_attached,
                previous_attached,
                live_sessions,
            )
            .await;
            // As the panel's own Enter does: the user asked for the file to be
            // open, and the keys must reach the editor, not the panel.
            handle_plugin_action(
                PluginAction::Leave,
                chrome,
                mgr,
                renderer,
                theme,
                focused_pane_rect,
                views,
                active_view,
                active_view_id,
                mouse_grab,
                last_local_session,
                current_attached,
                previous_attached,
                attach_check,
                input,
                view_paint,
            )
            .await?;
        }
        MenuAction::CopyText(text) => {
            if let Err(e) = copy_to_clipboard(&text) {
                log::error!("Failed to copy to clipboard: {e}");
            }
        }
        MenuAction::DisconnectRemote(name) => {
            log::warn!("context menu: disconnect '{name}' reached run_menu_action; ignored");
        }
        MenuAction::CopyMode { pane_id } => {
            log::warn!(
                "context menu: copy mode for pane {pane_id} reached run_menu_action; ignored"
            );
        }
        MenuAction::MoveToTab { pane_id } => {
            // The picker takes its source tab from the tree's focus, so the
            // focus step goes first; one connection answers in order.
            let conn = mgr.foreground().clone();
            mgr.send(
                &conn,
                ClientMessage::Command(crate::client::context_menu::on_pane(
                    pane_id,
                    RemuxCommand::EnterNormal,
                )),
            )
            .await?;
            open_tab_picker(
                conn,
                Some(pane_id),
                input,
                mgr,
                renderer,
                move_follow,
                view_paint.theme,
            )
            .await?;
        }
        MenuAction::ViewCell { view, cell, op } => {
            log::warn!(
                "context menu: view {view} cell {cell} {op:?} reached run_menu_action; ignored"
            );
        }
        MenuAction::Cancel => {}
    }
    Ok(())
}

/// Repaint the whole screen from the front buffer and re-send the terminal
/// modes, for a screen the outer terminal cleared without telling remux.
///
/// The front buffer holds what the client last painted, chrome and View cells
/// included, so replaying it restores the screen with no server round trip,
/// even while scrolled back.
#[allow(clippy::too_many_arguments)]
fn redraw_screen(
    renderer: &mut Renderer,
    input: &InputHandler,
    whichkey: &mut WhichKeyPopup,
    theme: &crate::config::theme::Theme,
    which_key_position: &crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
    cursor: (u16, u16, bool),
) -> Result<()> {
    if whichkey.visible {
        whichkey.hide();
    }
    crate::client::terminal::enable_terminal_modes()?;
    repaint_overlays(
        renderer,
        input,
        whichkey,
        theme,
        which_key_position,
        viewport_top,
        focused_pane_rect,
        cursor,
    )
}

/// A pane clear runs where the terminal's own clear key used to, and some
/// terminals both clear their screen and send the key, so the client repaints
/// everything it owns instead of trusting its diff baseline.
fn redraws_after(cmd: &RemuxCommand) -> bool {
    matches!(
        cmd,
        RemuxCommand::PaneClear | RemuxCommand::PaneClearScrollback
    )
}

/// Repaint the screen under the context menu and lay the overlays back on, the
/// menu last. Used when the highlight moves or the menu closes, since both
/// leave cells of the old frame on screen.
#[allow(clippy::too_many_arguments)]
fn repaint_overlays(
    renderer: &mut Renderer,
    input: &InputHandler,
    whichkey: &WhichKeyPopup,
    theme: &crate::config::theme::Theme,
    which_key_position: &crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
    cursor: (u16, u16, bool),
) -> Result<()> {
    renderer.clear_overlay()?;
    relay_overlays(
        renderer,
        input,
        whichkey,
        theme,
        which_key_position,
        viewport_top,
        focused_pane_rect,
    )?;
    renderer.restore_cursor(cursor.0, cursor.1, cursor.2)?;
    renderer.flush()?;
    Ok(())
}

/// Point the renderer at `content`.
///
/// The origin and the content size are ONE piece of state and must always be
/// set together. `Renderer::resize` resets the content size to the full
/// terminal but deliberately leaves the origin alone, so setting only one
/// leaves a stale origin paired with a full-terminal content rect -- in which
/// the end-of-row clear runs to the terminal's right edge and blanks a right
/// sidebar.
///
/// Whether the client owns the status bar is part of that same state: it
/// decides whether the content rect's last row is on screen at all.
///
/// Ownership is asked of the sidebars rather than read off `content`: several
/// callers compute `content` from a fresh `terminal::size()`, which disagrees
/// with the renderer's size between a SIGWINCH and the `Resize` event, and a
/// content rect compared against the wrong terminal would look like a sidebar
/// with none configured.
fn sync_content_rect(
    renderer: &mut Renderer,
    chrome: &crate::client::chrome::Chrome,
    content: &crate::server::layout::Rect,
) {
    let (tc, tr) = renderer.size();
    let owned = chrome.has_any_visible(tc, tr);
    renderer.set_origin(content.x, content.y);
    renderer.set_content_size(
        content.width,
        content.height - u16::from(owned && content.height > 0),
    );
    renderer.set_status_row_owned(owned);
}

/// The key a session's runtime popup resize is kept under: the server and the
/// session on it, so two servers' sessions of the same name do not share one.
fn popup_key(attached: &Option<(ConnId, String)>) -> String {
    match attached {
        Some((conn, name)) => format!("{conn:?}/{name}"),
        None => String::new(),
    }
}

/// Follow the rename of session `old` to `new` on server `conn`: in the
/// attached and the last session, in the local session a fallback re-attaches
/// to, and in the popup state kept under the name.
///
/// The attachment is otherwise only set by a switch, so without this every
/// popup lookup that starts from it would use the old name while the frames use
/// the new one, and the two would place different boxes. A fallback to the old
/// local name would attach to a session that no longer exists under it.
fn apply_session_rename(
    conn: &ConnId,
    old: &str,
    new: &str,
    current: &mut Option<(ConnId, String)>,
    previous: &mut Option<(ConnId, String)>,
    last_local: &mut Option<String>,
    popup: &mut PopupState,
) {
    let old_key = popup_key(&Some((conn.clone(), old.to_string())));
    let new_key = popup_key(&Some((conn.clone(), new.to_string())));
    popup.rename_session(&old_key, &new_key);
    for (c, name) in [current, previous].into_iter().flatten() {
        if c == conn && name == old {
            *name = new.to_string();
        }
    }
    if matches!(conn, ConnId::Local) && last_local.as_deref() == Some(old) {
        *last_local = Some(new.to_string());
    }
}

/// Bring the session names held for `conn` into line with `live`, the sessions
/// that server has now.
///
/// The server moves a client off a deleted session without naming either one,
/// so a tree or a session list is the only way to learn of it. Attaching to a
/// name the server no longer has is refused, and a client that has already
/// detached then has a blank screen and loses its input.
///
/// Only a name that `live` proves dead is changed. A tree can be in flight while
/// the user switches, and it then marks the session being left as current. The
/// session being switched to exists, so that tree changes nothing here. The one
/// session that can be absent from such a tree is the one `creating` names, whose
/// `CreateSession` the server has not answered yet.
///
/// `landed` is the session the server says this client is on. The caller passes
/// it only for the foreground connection, and it is `None` for a client that is
/// detached, which leaves the current name for the caller to resolve. The current
/// name does not go through [`record_switch`], because the user did not switch
/// and Alt+o must not offer the deleted session. A previous name that is dead, or
/// that the client has just landed on, is cleared, so Alt+o does nothing.
fn reconcile_session_names(
    conn: &ConnId,
    live: &[String],
    landed: Option<&str>,
    creating: Option<&(ConnId, String)>,
    current: &mut Option<(ConnId, String)>,
    previous: &mut Option<(ConnId, String)>,
    last_local: &mut Option<String>,
) {
    let gone = |entry: &(ConnId, String)| {
        entry.0 == *conn && !live.contains(&entry.1) && creating != Some(entry)
    };
    if let Some(landed) = landed.filter(|_| current.as_ref().is_some_and(gone)) {
        log::debug!("session names: on {conn:?} the current session is gone; now on {landed:?}");
        if matches!(conn, ConnId::Local) {
            *last_local = Some(landed.to_string());
        }
        *current = Some((conn.clone(), landed.to_string()));
    }
    if previous
        .as_ref()
        .is_some_and(|p| gone(p) || current.as_ref() == Some(p))
    {
        log::debug!("session names: the last session {previous:?} is no longer one to return to");
        *previous = None;
    }
}

/// What the client does with the `SessionList` it asked for around an attach
/// from a remembered name.
///
/// A client that is detached hears nothing when a session is deleted: the server
/// moves only clients attached to it. That is a client inside a View, and a
/// connection in the background. So the list is asked for at the moment the name
/// is needed, instead of relying on a push that does not come. A connection
/// delivers in order, so the reply also reflects everything sent before it.
///
/// Where the client can survive a refusal, the `Attach` goes first and the reply
/// only repairs a dead name, because the server drops input from an unattached
/// client and keys typed during the round trip must reach the session.
#[derive(Debug, Clone, PartialEq)]
enum AttachCheck {
    /// The foreground left a remote, so land on a local session.
    LocalFallback,
    /// A View closed and the session behind it was re-attached. A refusal leaves
    /// the client detached, so a dead name needs another attach.
    ViewExit { conn: ConnId },
    /// Alt+o to another server or out of a View, where the switch detaches the
    /// client. It waits for the reply, so that a dead target leaves the client
    /// where it is.
    SwitchLast { conn: ConnId, session: String },
    /// Alt+o on the foreground server, already attached and recorded. A refusal
    /// leaves the client on the session it was on, so only the names need repair.
    SwitchedLast { conn: ConnId, session: String },
    /// A jump to another server or out of a View, where the switch detaches the
    /// client. It waits for the reply, so that a jump to a session deleted since
    /// the tree was drawn leaves the client where it is.
    Jump {
        target: JumpTarget,
        then: Option<RemuxCommand>,
        /// The View on screen when the jump was asked for. The reply can
        /// arrive after the user left it or entered another, and then the jump
        /// is stale and must not pull them out of what they are looking at.
        origin_view: Option<ViewId>,
    },
    /// A jump on the foreground server, already attached and recorded. A refusal
    /// leaves the client on the session it was on, so the names go back to what
    /// they were before the jump.
    Jumped {
        conn: ConnId,
        session: String,
        before: Box<SessionNames>,
    },
}

/// The client's three session names, as [`switch_to_target`] leaves them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionNames {
    current: Option<(ConnId, String)>,
    previous: Option<(ConnId, String)>,
    last_local: Option<String>,
}

impl AttachCheck {
    /// The connection whose `SessionList` settles this check.
    fn conn(&self) -> &ConnId {
        match self {
            AttachCheck::LocalFallback => &ConnId::Local,
            AttachCheck::Jump { target, .. } => target.conn(),
            AttachCheck::ViewExit { conn }
            | AttachCheck::SwitchLast { conn, .. }
            | AttachCheck::SwitchedLast { conn, .. }
            | AttachCheck::Jumped { conn, .. } => conn,
        }
    }

    /// Whether the client can be left detached unless this check is settled, so
    /// that neither Alt+o nor a jump may replace it. A switch's check owes
    /// nothing, so one aimed at a server that never answers cannot disable either.
    fn owes_attach(&self) -> bool {
        match self {
            AttachCheck::LocalFallback | AttachCheck::ViewExit { .. } => true,
            AttachCheck::SwitchLast { .. }
            | AttachCheck::SwitchedLast { .. }
            | AttachCheck::Jump { .. }
            | AttachCheck::Jumped { .. } => false,
        }
    }
}

/// Re-attach the session behind a closed View, and ask for the session list that
/// shows whether the name was still good. Without a known session there is
/// nothing to re-attach, and a pending local fallback will attach by itself.
/// What a waiting jump does with the `SessionList` from its target server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JumpSettle {
    /// The View on screen is not the one the jump was asked from.
    ViewChanged,
    SessionGone,
    Switch,
}

/// The View is compared before the session: a jump the user has moved on
/// from is dropped quietly even when its session is also gone, because its
/// notice would land on a View it was never asked from.
fn settle_jump(
    session: &str,
    origin_view: Option<ViewId>,
    active_view_id: Option<ViewId>,
    live: &[String],
) -> JumpSettle {
    if origin_view != active_view_id {
        JumpSettle::ViewChanged
    } else if live.iter().any(|s| s == session) {
        JumpSettle::Switch
    } else {
        JumpSettle::SessionGone
    }
}

async fn reattach_after_view(
    mgr: &mut ConnectionManager,
    current_attached: &Option<(ConnId, String)>,
    attach_check: &mut Option<AttachCheck>,
) -> Result<()> {
    if matches!(attach_check, Some(AttachCheck::LocalFallback)) {
        return Ok(());
    }
    if let Some((_, session)) = current_attached {
        let conn = mgr.foreground().clone();
        mgr.send(
            &conn,
            ClientMessage::Attach {
                session_name: session.clone(),
            },
        )
        .await?;
        mgr.send(&conn, ClientMessage::ListSessions).await?;
        *attach_check = Some(AttachCheck::ViewExit { conn });
    }
    Ok(())
}

/// The session a refused Alt+o left the client on: the one the switch recorded as
/// previous, while the switch's target is still the current name and is dead.
fn stayed_after_refused_switch(
    conn: &ConnId,
    session: &str,
    live: &[String],
    current: &Option<(ConnId, String)>,
    previous: &Option<(ConnId, String)>,
) -> Option<String> {
    let refused = !live.iter().any(|s| s == session)
        && current
            .as_ref()
            .is_some_and(|(c, name)| c == conn && name == session);
    previous
        .as_ref()
        .filter(|(c, _)| refused && c == conn)
        .map(|(_, name)| name.clone())
}

/// Whether `message` from `src` refuses the session the client is creating. Any
/// other error leaves the create in flight, and a tree that does not list the
/// session yet must still not move the client's names off it.
fn refuses_creation(creating: &(ConnId, String), src: &ConnId, message: &str) -> bool {
    creating.0 == *src && message.contains(&format!("'{}'", creating.1))
}

/// Forget what was waiting on `conn`, which has gone away and will never answer.
fn forget_pending_on(
    conn: &ConnId,
    attach_check: &mut Option<AttachCheck>,
    creating: &mut Option<(ConnId, String)>,
) {
    if attach_check.as_ref().is_some_and(|c| c.conn() == conn) {
        *attach_check = None;
    }
    if creating.as_ref().is_some_and(|(c, _)| c == conn) {
        *creating = None;
    }
}

/// The session a server frame belongs to, as `(server, session)`.
///
/// Usually the attached one, but not always: the attachment changes when the
/// `Attach` is sent, so a frame the server sent for the session being left can
/// still arrive after it. Its popup bookkeeping (which popups are alive, which
/// one is on screen) is that session's, and filing it under the new one would
/// drop the new session's records. A frame with no status bar description, from
/// a server too old to send one, is taken as the attached session's.
fn frame_attached(
    current: &Option<(ConnId, String)>,
    status: Option<&crate::server::compositor::StatusInfo>,
) -> Option<(ConnId, String)> {
    match (current, status) {
        (Some((conn, _)), Some(status)) => Some((conn.clone(), status.session_name.clone())),
        _ => current.clone(),
    }
}

/// The popup box for the foreground session, in the terminal as the renderer
/// sees it. The size is the renderer's, not a fresh `terminal::size()`, for the
/// reason `Renderer::size` gives.
fn popup_box_now(
    popup: &PopupState,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    attached: &Option<(ConnId, String)>,
) -> PopupBox {
    let (tc, tr) = renderer.size();
    popup.popup_box(&popup_key(attached), (tc, tr), chrome.content_rect(tc, tr))
}

/// What a popup layer changes about what the client knows of the focused pane
/// and the cursor: both belong to the layer while it is up.
struct PopupFocus {
    /// Window-absolute `(x, y, visible, style)`.
    cursor: (u16, u16, bool, u8),
    /// The shared interior placed at the box's interior, window-absolute.
    focused_pane_rect: crate::protocol::PaneRect,
}

/// Bring the popup box in line with a frame's `popup`: compose the box, show it
/// and start masking it.
///
/// Called FIRST in the frame arms, before the frame is painted, so the frame
/// skips the cells the box covers. `None` drops the box, and the frame that
/// follows repaints what it covered.
fn sync_popup(
    layer: Option<Box<crate::protocol::PopupCells>>,
    popup: &mut PopupState,
    chrome: &crate::client::chrome::Chrome,
    renderer: &mut Renderer,
    attached: &Option<(ConnId, String)>,
    theme: &crate::config::theme::CompositorTheme,
) -> Result<Option<PopupFocus>> {
    let key = popup_key(attached);
    let Some(frame) = layer else {
        renderer.clear_popup();
        popup.bind_layer(&key, None);
        return Ok(None);
    };
    // Before the box is placed: which popup this is decides where it goes.
    popup.bind_layer(&key, Some(frame.pane_id));
    let placed = popup_box_now(popup, chrome, renderer, attached);
    // A frame that leaves the layer as it was, for a box that has not moved,
    // can only have moved the cursor: the box on screen is already right.
    let unchanged =
        frame.cells.is_none() && frame.changes.is_empty() && renderer.popup_box() == Some(placed);
    let Some(held) = HeldLayer::from_frame(renderer.take_held_layer(), &frame) else {
        // Without a held layer no later diff applies either, so ask for the
        // full one rather than show nothing until the box next moves.
        renderer.clear_popup();
        popup.bind_layer(&key, None);
        popup.reannounce();
        return Ok(None);
    };
    let interior = placed.interior;
    let cursor = (
        interior.x + held.cursor_x.min(interior.width.saturating_sub(1)),
        interior.y + held.cursor_y.min(interior.height.saturating_sub(1)),
        held.cursor_visible,
        held.cursor_style,
    );
    let focused_pane_rect = crate::protocol::PaneRect {
        x: interior.x,
        y: interior.y,
        width: held.cols.min(interior.width),
        height: held.rows.min(interior.height),
        neighbors: crate::protocol::FocusNeighbors::default(),
    };
    if unchanged {
        renderer.set_popup_cursor(cursor);
    } else {
        let cells = crate::client::popup::compose_box(&placed, Some(&held), theme);
        renderer.set_popup(placed.rect, cells, cursor);
    }
    renderer.set_held_layer(held, placed);
    Ok(Some(PopupFocus {
        cursor,
        focused_pane_rect,
    }))
}

/// Tell the foreground server the popup interior this client wants, when it has
/// not been told for the current box.
async fn send_popup_size(
    mgr: &mut ConnectionManager,
    popup: &mut PopupState,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    attached: &Option<(ConnId, String)>,
) -> Result<()> {
    let conn = mgr.foreground().clone();
    if let Some((cols, rows)) = popup_size_to_send(popup, chrome, renderer, attached, &conn) {
        mgr.send_foreground(ClientMessage::PopupSize { cols, rows })
            .await?;
    }
    Ok(())
}

/// The body of [`send_popup_size`] without the send: the interior to announce
/// to `conn`, if any.
fn popup_size_to_send(
    popup: &mut PopupState,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    attached: &Option<(ConnId, String)>,
    conn: &ConnId,
) -> Option<(u16, u16)> {
    let placed = popup_box_now(popup, chrome, renderer, attached);
    let size = popup.announce(conn, &placed);
    if let Some((cols, rows)) = size {
        log::debug!(
            "popup: PopupSize {cols}x{rows} for the box at {:?}",
            placed.rect
        );
    }
    size
}

/// What a command is to [`prepare_popup_toggle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupToggleStep {
    /// Not a `PopupToggle`: forward it as it is.
    NotAToggle,
    /// A `PopupToggle` that must not reach the server.
    Swallow,
    /// A `PopupToggle`, stripped of its position and size, to forward.
    Forward,
}

/// Ready a `PopupToggle` for the foreground server, which learns neither the
/// position nor the size.
/// Returns `true` when the command must not be sent.
///
/// The placement the key named is recorded here instead, and when the toggle
/// opens the popup the box it opens is announced FIRST, so the server spawns
/// or shows the popup at that size rather than resizing it a frame later. A
/// visible popup is closed by any popup key, so then nothing is announced.
async fn prepare_popup_toggle(
    cmd: &mut RemuxCommand,
    mgr: &mut ConnectionManager,
    popup: &mut PopupState,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    attached: &Option<(ConnId, String)>,
    view_active: bool,
) -> Result<bool> {
    let step = plan_popup_toggle(cmd, popup, renderer, attached, view_active);
    if step == PopupToggleStep::Forward && popup.is_opening() {
        send_popup_size(mgr, popup, chrome, renderer, attached).await?;
    }
    Ok(step == PopupToggleStep::Swallow)
}

/// The decision [`prepare_popup_toggle`] acts on, and the state it records.
///
/// - While a View is up, a popup key is swallowed. The View owns the screen and
///   shows no popup, so the client cannot tell an open from a close, and a
///   recorded open would place whichever popup next appears.
/// - A popup on screen, or one whose open is still waiting for its first
///   layer, counts as visible, so a second key pressed before that layer
///   closes it rather than recording a second open.
fn plan_popup_toggle(
    cmd: &mut RemuxCommand,
    popup: &mut PopupState,
    renderer: &Renderer,
    attached: &Option<(ConnId, String)>,
    view_active: bool,
) -> PopupToggleStep {
    let RemuxCommand::PopupToggle(placement) = cmd else {
        return PopupToggleStep::NotAToggle;
    };
    if view_active {
        log::debug!("popup: toggle placement={placement:?} ignored while a View is up");
        return PopupToggleStep::Swallow;
    }
    let visible = renderer.popup_box().is_some() || popup.is_opening();
    log::debug!("popup: toggle placement={placement:?} visible={visible}");
    popup.toggle(&popup_key(attached), *placement, visible);
    *placement = None;
    PopupToggleStep::Forward
}

/// Where a mouse event lands relative to the popup box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupPointer {
    /// In the popup's terminal, as interior-local coordinates.
    Interior(u16, u16),
    /// On the frame: it belongs to the popup and does nothing.
    Frame,
}

/// Where `mouse` lands relative to the popup box, or `None` when the popup has
/// no claim on it.
///
/// The box is over everything, so a press or a wheel step inside it is the
/// popup's whichever sidebar or pane lies beneath. A drag or release follows
/// the grab its press made: one that began in the interior keeps feeding the
/// popup and is clamped into the interior, and one that began elsewhere is not
/// the popup's even when it crosses the box. With no press behind it, motion
/// over the box is swallowed.
fn popup_pointer(
    popup: &PopupBox,
    grab: Option<MouseGrab>,
    mouse: &crossterm::event::MouseEvent,
) -> Option<PopupPointer> {
    let inside = |r: &crate::server::layout::Rect| {
        mouse.column >= r.x
            && mouse.column < r.x + r.width
            && mouse.row >= r.y
            && mouse.row < r.y + r.height
    };
    let interior = popup.interior;
    let local = || {
        let x = mouse
            .column
            .clamp(interior.x, interior.x + interior.width.saturating_sub(1));
        let y = mouse
            .row
            .clamp(interior.y, interior.y + interior.height.saturating_sub(1));
        PopupPointer::Interior(x - interior.x, y - interior.y)
    };
    match mouse.kind {
        MouseEventKind::Drag(_) | MouseEventKind::Up(_) => match grab {
            Some(MouseGrab::Popup) => Some(local()),
            Some(_) => None,
            None => inside(&popup.rect).then_some(PopupPointer::Frame),
        },
        _ if inside(&interior) => Some(local()),
        _ if inside(&popup.rect) => Some(PopupPointer::Frame),
        _ => None,
    }
}

/// [`popup_pointer`] against the box on screen, `on_screen`, while `wanted` is
/// the box the client now asks the server for.
///
/// The two differ between a change that moves the box (a config reload, a
/// runtime resize) and the server's answer, which is what replaces the box on
/// screen. Until then an event the visible box claims is swallowed: its
/// interior no longer matches the size the client asked for, and letting it
/// fall through would hand it to whatever lies beneath the box.
fn popup_hit(
    on_screen: Option<PopupBox>,
    wanted: &PopupBox,
    grab: Option<MouseGrab>,
    mouse: &crossterm::event::MouseEvent,
) -> Option<PopupPointer> {
    let on_screen = on_screen?;
    let hit = popup_pointer(&on_screen, grab, mouse)?;
    if on_screen != *wanted {
        return Some(PopupPointer::Frame);
    }
    Some(hit)
}

/// Whether `mouse` dismisses the popup: a left press the popup has no claim on,
/// with a popup box on screen or an open still waiting for its first layer.
///
/// Only a press does. The wheel acts on what is under the pointer, so the popup
/// stays, and a drag or release belongs to the press that began it.
///
/// A dismissing press also cancels a pending open. The server hides the popup
/// the press finds, one the user may not have seen yet, so the open this client
/// is waiting on will not happen, and the next popup key must open a popup, not
/// read as a close of one.
fn dismisses_popup(
    popup: &mut PopupState,
    popup_on_screen: bool,
    pointer: Option<PopupPointer>,
    mouse: &crossterm::event::MouseEvent,
) -> bool {
    let up = popup_on_screen || popup.is_opening();
    let dismisses =
        up && pointer.is_none() && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
    if dismisses {
        popup.cancel_opening();
    }
    dismisses
}

/// The message that closes the popup for a press the client answers itself
/// (a sidebar, its frame or collapse chip, the bar's tail), so the press has no
/// server message of its own to carry the close. A press the server gets closes
/// the popup there instead, in the handler that acts on the press.
///
/// A `PopupToggle` would flip the popup, and the client's view of it lags the
/// server's by a frame: sent after another client's close, or after this
/// client's own earlier close, it would open the popup again. A press at
/// `(u16::MAX, u16::MAX)` hits no pane, tab or stack label, so the server only
/// runs the popup's dismissal, which hides and never opens. It also clears the
/// client's content selection, as a press anywhere else in the content does.
fn popup_dismiss_message() -> ClientMessage {
    ClientMessage::MouseClick {
        x: u16::MAX,
        y: u16::MAX,
        pane_id: None,
        release: false,
        popup: false,
    }
}

async fn dismiss_popup(mgr: &mut ConnectionManager) -> Result<()> {
    log::debug!("popup: closing for a press outside the box");
    mgr.send_foreground(popup_dismiss_message()).await
}

/// Resize the popup instead of the layout, when a popup is up and the keyboard
/// is in the content. Returns `true` when the command was consumed.
///
/// A `Resize*` while the popup is visible adjusts the popup on the axis its
/// position uses; the other axis is ignored and logged. It never reaches the
/// server, which keeps the layout from being resized underneath the popup. The
/// new box is announced by the next [`send_popup_size`].
fn intercept_popup_resize(
    cmd: &RemuxCommand,
    popup: &mut PopupState,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    attached: &Option<(ConnId, String)>,
) -> bool {
    use crate::server::layout::FocusDirection;
    if renderer.popup_rect().is_none()
        || !matches!(chrome.focus, crate::client::chrome::ChromeFocus::Content)
    {
        return false;
    }
    let Some((dir, amount)) = resize_of(cmd) else {
        return false;
    };
    let amount = amount as i16;
    let (dw, dh) = match dir {
        FocusDirection::Left => (-amount, 0),
        FocusDirection::Right => (amount, 0),
        FocusDirection::Up => (0, -amount),
        FocusDirection::Down => (0, amount),
    };
    popup.resize(&popup_key(attached), dw, dh);
    true
}

/// Paint the server's status bar across the terminal's last row, when the
/// client owns it. `status` is `None` from a server too old to describe its
/// bar, which leaves the row the renderer withheld from the last frame.
fn paint_server_status_bar(
    renderer: &mut Renderer,
    chrome: &crate::client::chrome::Chrome,
    status: Option<&crate::server::compositor::StatusInfo>,
    theme: &crate::config::theme::CompositorTheme,
) -> Result<()> {
    let (tc, tr) = renderer.size();
    let fallback = renderer.frame_status_row().to_vec();
    chrome.paint_status_bar(renderer, tc, tr, |cols| match status {
        Some(info) => crate::server::compositor::status_bar_row(info, cols, theme),
        None => fallback,
    })
}

/// Paint the match highlights and the `/query (x/y)` prompt together.
///
/// Every site that moves `current_match` without waiting for a server frame
/// must repaint both, because the prompt carries the match counter. Painting
/// only the highlights leaves the counter at its old value.
fn paint_search_overlay(
    renderer: &Renderer,
    ss: &crate::client::input::SearchState,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
    theme: &crate::config::theme::Theme,
) -> Result<()> {
    let query = ss.confirmed_query.as_deref().unwrap_or(&ss.query_buffer);
    let match_info = if ss.matches.is_empty() {
        None
    } else {
        Some((ss.current_match, ss.matches.len()))
    };
    let (c, r) = crossterm::terminal::size()?;
    renderer.render_search_highlight(
        &ss.matches,
        ss.current_match,
        query.len(),
        viewport_top,
        focused_pane_rect,
        theme,
    )?;
    renderer.render_search_prompt(query, ss.phase, match_info, c, r)
}

/// Re-render whichever transient overlay is currently active on top of the
/// freshly-painted base frame. Extracted from the (previously triplicated)
/// FullRender/RenderDiff/ScrollRender arms so the View compositor (PaneContent
/// arm) can reuse the exact same overlay layering. The caller paints the base
/// frame and flushes; this only lays the overlays between those two steps.
///
/// The which-key popup is laid out against `Renderer::size`, the size the front
/// buffer under it was allocated for. The keypress arms that open it use the
/// same size. A popup re-laid at any other size lands somewhere else on the
/// screen, and the copy the keypress drew stays there until something repaints
/// the whole screen.
#[allow(clippy::too_many_arguments)]
fn relay_overlays(
    renderer: &mut Renderer,
    input: &InputHandler,
    whichkey: &WhichKeyPopup,
    theme: &crate::config::theme::Theme,
    which_key_position: &crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
) -> Result<()> {
    // Re-render visual overlay on top if in visual mode
    if let Some(ref vs) = input.visual_state {
        renderer.render_visual_overlay(vs)?;
    }
    // Re-render rename popup on top if active
    if let Some(ref overlay) = input.rename_overlay {
        let target_str = match overlay.target {
            RenameTarget::Tab => "Tab",
            RenameTarget::Pane => "Pane",
            RenameTarget::Session => "Session",
            RenameTarget::Folder => "Folder",
            RenameTarget::NewSession => "New Session",
            RenameTarget::NewView => "New View",
            RenameTarget::ViewRename => "Rename View",
        };
        let (c, r) = crossterm::terminal::size()?;
        renderer.render_rename_popup(&overlay.buffer, target_str, c, r)?;
    }
    // Re-render command palette on top if active
    else if let Some(ref palette) = input.command_palette {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = palette.render(c, r, theme);
        renderer.render_command_palette_overlay(&draw_cmds)?;
    }
    // Re-render search prompt and highlights on top if in search mode
    else if let Some(ref ss) = input.search_state {
        paint_search_overlay(renderer, ss, viewport_top, focused_pane_rect, theme)?;
    }
    // Re-render session switch overlay on top if active
    else if let Some(ref ss) = input.session_switch {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = ss.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    }
    // Re-render agent switch overlay on top if active
    else if let Some(ref sw) = input.agent_switch {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = sw.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    } else if let Some(ref tp) = input.tab_picker {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = tp.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    } else if let Some(ref ls) = input.layout_switch {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = ls.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    }
    // Re-render view picker overlay on top if active
    else if let Some(ref vp) = input.view_picker {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = vp.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    }
    // Re-render folder select overlay on top if active
    else if let Some(ref fs) = input.folder_select {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = fs.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    }
    // Re-render session manager on top if active
    else if let Some(ref sm) = input.session_manager {
        let (c, r) = crossterm::terminal::size()?;
        let draw_cmds = sm.render(c, r, theme);
        renderer.render_whichkey_overlay(&draw_cmds)?;
    }
    // Re-render popup on top if visible
    else if whichkey.visible {
        let (cols, rows) = renderer.size();
        let commands = whichkey.render(cols, rows, theme, which_key_position.clone());
        renderer.render_whichkey_overlay(&commands)?;
    }
    // The context menu goes last: it is over everything, the popup included.
    if let Some(ref menu) = input.context_menu {
        renderer.render_whichkey_overlay(&menu.render(theme))?;
    }
    Ok(())
}

/// Flip a border style, exactly as the server's `ToggleStyle` handler flips a
/// session's. Used to advance the client-local view border style
/// (`view_border_style` in [`run_client_loop`]) whenever `ToggleStyle` runs --
/// in a view or in a normal tab -- so `Ctrl-a g` reads as a single toggle and a
/// view opens in the style the user last chose.
fn toggled_border_style(style: &crate::config::BorderStyle) -> crate::config::BorderStyle {
    match style {
        crate::config::BorderStyle::ZellijStyle => crate::config::BorderStyle::TmuxStyle,
        crate::config::BorderStyle::TmuxStyle => crate::config::BorderStyle::ZellijStyle,
    }
}

/// Put `text` on `view`'s bar for [`VIEW_NOTICE_TTL`], replacing any notice
/// already showing. With no View on screen there is no client-drawn bar, so
/// nothing is set. Returns whether it was, for the caller to repaint.
///
/// [`VIEW_NOTICE_TTL`]: crate::client::view::VIEW_NOTICE_TTL
fn show_view_notice(
    input: &mut InputHandler,
    view: Option<&crate::client::view::ClientView>,
    text: impl Into<String>,
) -> bool {
    let Some(view) = view else {
        return false;
    };
    input.view_notice = Some(crate::client::view::ViewNotice {
        view: view.id,
        text: text.into(),
        until: Instant::now() + crate::client::view::VIEW_NOTICE_TTL,
    });
    true
}

/// How long a cell lookup waits for the cell's server to send its session tree.
const GOTO_TREE_WAIT: Duration = Duration::from_secs(3);

/// What a cell lookup is for, once the tree says where the pane lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LookupPurpose {
    Goto,
    Close,
}

impl LookupPurpose {
    /// How a notice or a log line names it.
    fn verb(self) -> &'static str {
        match self {
            LookupPurpose::Goto => "go to tab",
            LookupPurpose::Close => "close pane",
        }
    }

    /// The prefix of its log lines.
    fn tag(self) -> &'static str {
        match self {
            LookupPurpose::Goto => "view goto",
            LookupPurpose::Close => "view close",
        }
    }
}

/// A "go to tab" or "close pane" waiting for the session tree of the cell's
/// own connection, which is the only way to learn the pane's session.
#[derive(Debug, Clone)]
struct PendingCellLookup {
    view: ViewId,
    cell: crate::protocol::CellId,
    conn: ConnId,
    pane_id: crate::protocol::PaneId,
    asked: Instant,
    purpose: LookupPurpose,
    /// Asked for the focused cell by key, so a focus move makes it stale.
    needs_focus: bool,
}

fn not_connected_notice(purpose: LookupPurpose, conn: &ConnId) -> String {
    let reason = crate::client::view::GotoRefusal::NotConnected(conn.clone()).reason();
    format!("{}: {reason}", purpose.verb())
}

/// Ask `cell`'s own connection where its pane lives, for `purpose` on `view`,
/// the View on screen; the tree's arrival does the rest
/// ([`resolve_cell_lookup`]). A failed send shows the `not connected` notice
/// and never ends the client. The caller repaints the View.
async fn ask_cell_lookup(
    mgr: &mut ConnectionManager,
    input: &mut InputHandler,
    view: &crate::client::view::ClientView,
    cell: crate::client::view::GotoCell,
    purpose: LookupPurpose,
    needs_focus: bool,
    pending: &mut Option<PendingCellLookup>,
) {
    let tag = purpose.tag();
    if let Err(e) = mgr.send(&cell.conn, ClientMessage::ListSessionTree).await {
        log::warn!("{tag}: asking {:?} for the tree failed: {e:#}", cell.conn);
        *pending = None;
        show_view_notice(input, Some(view), not_connected_notice(purpose, &cell.conn));
        return;
    }
    log::debug!(
        "{tag}: asked {:?} for the tree, pane {}",
        cell.conn,
        cell.pane_id
    );
    *pending = Some(PendingCellLookup {
        view: view.id,
        cell: cell.cell,
        conn: cell.conn,
        pane_id: cell.pane_id,
        asked: Instant::now(),
        purpose,
        needs_focus,
    });
}

/// `purpose` for cell `idx` of `view`, the View on screen: refuse it with a
/// notice, or [`ask_cell_lookup`]. The caller repaints the View.
async fn begin_cell_lookup(
    mgr: &mut ConnectionManager,
    input: &mut InputHandler,
    view: &crate::client::view::ClientView,
    idx: usize,
    purpose: LookupPurpose,
    needs_focus: bool,
    pending: &mut Option<PendingCellLookup>,
) {
    use crate::client::view::{goto_cell_target_at, GotoRefusal};
    let (verb, tag) = (purpose.verb(), purpose.tag());
    let target = goto_cell_target_at(view, idx, |name| {
        mgr.remote_state(name) == RemoteState::Connected
    });
    let refusal = match target {
        Ok(cell) => {
            ask_cell_lookup(mgr, input, view, cell, purpose, needs_focus, pending).await;
            return;
        }
        Err(refusal) => refusal,
    };
    match &refusal {
        GotoRefusal::NoCell => log::warn!("{tag}: refused, the view has no cell"),
        GotoRefusal::Pending { kind, cell, .. } => {
            log::warn!("{tag}: refused, cell {cell} is pending ({kind:?})")
        }
        GotoRefusal::Exited { conn, pane_id } => {
            log::warn!("{tag}: refused, pane {pane_id} on {conn:?} has exited")
        }
        GotoRefusal::NotConnected(conn) => {
            log::warn!("{tag}: refused, {conn:?} is not connected")
        }
    }
    show_view_notice(input, Some(view), format!("{verb}: {}", refusal.reason()));
}

/// "Go to tab" on the focused cell of `view`, the View on screen. The caller
/// repaints the View.
async fn begin_view_goto(
    mgr: &mut ConnectionManager,
    input: &mut InputHandler,
    view: Option<&crate::client::view::ClientView>,
    pending: &mut Option<PendingCellLookup>,
) {
    let Some(view) = view else {
        log::debug!("view goto: refused, not in a view");
        return;
    };
    let focused = view.focused;
    begin_cell_lookup(
        mgr,
        input,
        view,
        focused,
        LookupPurpose::Goto,
        true,
        pending,
    )
    .await;
}

/// Drop cell `cell_id` from View `view_id`; its pane lives on. The one eject
/// every surface uses: `Prefix p x`, `Prefix w x` and the cell menu's rows.
async fn eject_view_cell(
    mgr: &mut ConnectionManager,
    view_id: ViewId,
    cell_id: crate::protocol::CellId,
) -> Result<()> {
    mgr.send(
        &ConnId::Local,
        ClientMessage::ViewRemoveCell {
            id: view_id,
            cell_id,
        },
    )
    .await
}

/// Composite the given active View into a full-screen frame and paint it,
/// re-laying any active overlay on top. Used by every code path that changes
/// what a live view shows (a fresh `PaneContent` snapshot, focus movement,
/// layout change, add/remove cell, terminal resize).
///
/// The focused cell's source cursor is shown at its mapped position (or hidden
/// when unavailable). The bottom row is reserved for a client-side status bar
/// (view name, focused cell title, input mode, layout name); cells are laid out
/// above it so they never overwrite it.
///
/// `border_style` is the client-local view border style (see
/// `view_border_style` in [`run_client_loop`]): the cells are framed with it
/// exactly as a normal tab's panes are framed with the session's style.
#[allow(clippy::too_many_arguments)]
fn paint_view(
    renderer: &mut Renderer,
    chrome: &crate::client::chrome::Chrome,
    view: &crate::client::view::ClientView,
    input: &InputHandler,
    whichkey: &WhichKeyPopup,
    theme: &crate::config::theme::Theme,
    compositor_theme: &crate::config::theme::CompositorTheme,
    border_style: &crate::config::BorderStyle,
    which_key_position: &crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
) -> Result<()> {
    // `Renderer::size`, not `terminal::size()`: the panels beside the view have
    // to be laid out against the front buffer (its own doc says so), and inside
    // the SIGWINCH-to-`Resize` window the two disagree. The view's hit tests
    // read the same source, so what is composited and what a click resolves
    // against can never be laid out for different terminal sizes.
    let (c, r) = renderer.size();
    let content = chrome.content_rect(c, r);
    // The view composites in content-relative coordinates; the renderer's
    // origin places it on screen, exactly as it does for server frames. Keep
    // this the SAME rect `subscribe_view_cells`, the hit tests and the visual
    // scope use -- see [`content_rect_now`].
    let area = crate::server::layout::Rect {
        x: 0,
        y: 0,
        width: content.width,
        height: content.height,
    };
    // Draw the client-side status bar on the reserved bottom row, mirroring the
    // normal (server) bar's left/right layout with the same theme colors.
    // A View's bar is drawn here rather than by a server, so the mirror label
    // follows the client's flag, which for a View is the whole of the state.
    let mirror_label;
    let mode = match input.mode {
        Mode::Normal if input.mirror => {
            mirror_label = format!("MIRROR {}", view_mirror_targets(view).len());
            mirror_label.as_str()
        }
        Mode::Normal => "NORMAL",
        Mode::Command => "COMMAND",
        Mode::Visual => "VISUAL",
        Mode::CommandPalette => "PALETTE",
        Mode::Search => "SEARCH",
        Mode::SessionManager => "SESSION_MANAGER",
    };
    let notice = input
        .view_notice
        .as_ref()
        .filter(|n| n.view == view.id)
        .map(|n| n.text.as_str());
    let mut composed =
        crate::client::view::composite(view, area, compositor_theme, mode, border_style);
    let cell_title = view
        .cells
        .get(view.focused)
        .and_then(|c| c.title.as_deref());
    // Mirror a normal tab's zoom marker (`format!("{} Z", name)` in the server
    // status bar): append ` Z` to the view name while a cell is zoomed.
    let view_name = if view.zoom.is_some() {
        format!("{} Z", view.name)
    } else {
        view.name.clone()
    };
    crate::client::view::draw_status_bar(
        &mut composed,
        area,
        mode,
        &view_name,
        cell_title,
        view.layout_name(),
        notice,
        compositor_theme,
    );
    // Show the terminal cursor at the focused cell's source cursor position (if
    // visible and in view); unfocused cells and hidden/clipped cursors leave it
    // off. This lets a mirrored interactive app (vim, claude) show a live cursor.
    let (cur_x, cur_y, cur_vis) =
        match crate::client::view::focused_cursor(view, area, border_style) {
            Some((x, y)) => (x, y, true),
            None => (0, 0, false),
        };
    renderer.render_full(&composed, cur_x, cur_y, cur_vis, 0)?;
    // The view only ever wrote inside the content rect, so the panels still
    // hold whatever the front buffer had -- but a repaint of the whole screen
    // (a resize, an overlay teardown) can drop them. Re-paint them with the
    // frame, as the server-frame arms do.
    // `None`: the content rect is showing the VIEW's own composite, not the
    // server frame `focused_pane_rect` describes, so there is no pane border
    // there to re-colour -- and the view frames its own cells through
    // `view::cell_border_fg`, which already tracks the focused cell.
    chrome.paint(renderer, c, r, compositor_theme, None)?;
    // With a sidebar shown the bar row drawn into `composed` above is withheld
    // like a server frame's, and this draws it across the whole last row.
    chrome.paint_status_bar(renderer, c, r, |cols| {
        crate::client::view::status_bar_row(
            mode,
            &view_name,
            cell_title,
            view.layout_name(),
            notice,
            cols,
            compositor_theme,
        )
    })?;
    relay_overlays(
        renderer,
        input,
        whichkey,
        theme,
        which_key_position,
        viewport_top,
        focused_pane_rect,
    )?;
    if input.context_menu.is_some() {
        renderer.restore_cursor(cur_x, cur_y, cur_vis)?;
    }
    renderer.flush()?;
    Ok(())
}

/// Subscribe every cell of `view` to its source pane, sizing each subscription
/// to the cell's interior (the box border steals one row/column on each side).
/// Idempotent: re-calling updates each subscription on the server, so it doubles
/// as the "cells changed" / "focus moved" re-subscribe. Cells whose interior
/// collapses to zero in either axis are skipped.
///
/// A cell sizes its pane to itself: every cell the current layout actually
/// SHOWS carries a real size demand (`size_demand = true`), so its source pane
/// reflows to the cell's interior whether or not it is focused. A pane added to
/// a view therefore fits the space it is given -- the earlier focus-only rule
/// left every other cell's pane at its home session's allotment, which a
/// reflowing shell hid but a full-screen app (neovim in a quarter-height pane)
/// exposed as a tiny render inside a big cell.
///
/// A hidden cell whose pane a visible cell shows is not subscribed at all
/// ([`ClientView::is_hidden_alias`](crate::client::view::ClientView::is_hidden_alias)).
/// Two cells impose NO demand:
/// - a cell HIDDEN by the current layout (Monocle's unfocused cells, and the
///   other cells under a fullscreen zoom): it is still subscribed -- at
///   the full cell area, so a cell that has just been focused releases its old
///   size clamp instead of staying pinned to it forever -- but a cell nobody
///   sees must not clamp the pane to a size nothing is drawing;
/// - a SESSION-VISIBLE cell: its pane is driven full-size by its real session
///   and the cell paints the "Active in session" placeholder, so it must not
///   shrink it (the server force-ignores such demands too, see
///   `recompute_pane_size`).
///
/// Several viewers of one pane still fold via min-across-subscribers on the
/// server, so the pane ends up small enough for every cell showing it.
///
/// Views are SHARED, so a cell can name a remote *this* terminal has never
/// connected (another terminal composed it) -- there is then no transport to
/// subscribe over. Such a cell is lazily dialed in the BACKGROUND
/// ([`ConnectionManager::begin_connect_remote`], never awaited here so the TUI
/// stays responsive) and meanwhile labelled with the honest reason via
/// [`ViewCell::unavailable`]; the `Incoming::RemoteDialed` arm re-subscribes once
/// the dial lands. Without this the cell sat on `waiting…` forever.
async fn subscribe_view_cells(
    mgr: &mut ConnectionManager,
    chrome: &crate::client::chrome::Chrome,
    renderer: &Renderer,
    view: &mut crate::client::view::ClientView,
    border_style: &crate::config::BorderStyle,
) -> Result<()> {
    // `Renderer::size` for the same reason `paint_view` uses it: the cells are
    // demanded at the size they are DRAWN at, and inside the SIGWINCH window
    // the front buffer is what is on screen.
    let (c, r) = renderer.size();
    // The cells are laid out in the SAME rect `paint_view` composites into.
    // Subscribing at the full terminal instead would reflow every source pane
    // to an interior wider than the cell it is drawn in -- borders in the right
    // place, content inside them cropped.
    let content = chrome.content_rect(c, r);
    let area = crate::server::layout::Rect {
        x: 0,
        y: 0,
        width: content.width,
        height: content.height,
    };
    let inner = crate::client::view::cells_area(area);
    let rects = crate::client::view::cell_rects(view, area);
    let contents: Vec<_> = (0..view.cells.len())
        .map(|i| {
            let rect = rects[i].unwrap_or(inner);
            crate::client::view::cell_content_rect(view, i, rect, border_style)
        })
        .collect();
    let hidden_aliases: Vec<bool> = (0..view.cells.len())
        .map(|i| view.is_hidden_alias(&rects, i))
        .collect();
    for (i, cell) in view.cells.iter_mut().enumerate() {
        // The source pane is gone (the server reported `PaneExited`). Nothing can
        // ever stream again, so skip it: re-subscribing would only make the
        // server repeat the event, and the cell keeps its honest `pane closed`
        // label instead of flickering back to `waiting…`.
        if cell.exited {
            continue;
        }
        // The server says the pane cannot stream yet. A dormant pane answers
        // `SubscribePane` with `PaneExited`, which would mark the cell `exited`
        // for good, and an unverified remote cell must not dial from here. The
        // `ViewList` that clears the marker runs this pass again.
        if cell.pending.is_some() {
            cell.unavailable = pending_reason(mgr, cell);
            continue;
        }
        if hidden_aliases[i] {
            continue;
        }
        // Visible cells subscribe at their rect's interior. Cells hidden by the
        // current layout (e.g. Monocle's unfocused cells) still get a
        // subscription -- at the full cell area with NO size demand -- so a
        // cell that was just focused releases its old size clamp instead of
        // staying pinned to the old cell size forever.
        {
            // `None` here IS "hidden by the current layout": `cell_rects` places
            // only the cells the layout draws.
            let placed = rects.get(i).copied().flatten();
            // The demanded size is the cell's CONTENT region, which depends on
            // the border style (zellij loses a row/column to each border edge,
            // tmux only a stack's bar). Sharing `cell_content_rect` with the
            // compositor keeps the reflowed pane exactly the size that is drawn,
            // instead of leaving two blank columns in tmux style.
            let (cols, rows) = (contents[i].width, contents[i].height);
            if cols > 0 && rows > 0 {
                // No transport for this cell's server: start/observe a lazy dial
                // and label the cell honestly instead of subscribing into the
                // void. Returning early keeps `unavailable` set for exactly as
                // long as the cell really is unreachable.
                if let Some(reason) = reach_conn(mgr, &cell.conn) {
                    log::info!(
                        "view: cell pane {} on {:?} unreachable: {reason}",
                        cell.pane_id,
                        cell.conn
                    );
                    cell.unavailable = Some(reason);
                    continue;
                }
                // Best-effort: a torn-down connection must not abort the whole
                // subscribe pass (nor exit the client). Log and move on -- the
                // cell simply never receives snapshots and, on the next
                // keystroke/close, is marked disconnected.
                if let Err(e) = mgr
                    .send(
                        &cell.conn,
                        ClientMessage::SubscribePane {
                            pane_id: cell.pane_id,
                            cols,
                            rows,
                            // Every cell the layout SHOWS sizes its pane to
                            // itself, focused or not -- that is what makes a pane
                            // added to a view fit the space it is given. A hidden
                            // cell (`placed.is_none()`) demands nothing: nothing
                            // draws it, so it must not clamp the pane. Nor does a
                            // session-visible cell: that pane is driven full-size
                            // by its real session and the cell shows the "Active in
                            // session" placeholder (matches the server, which
                            // ignores the demand for such a pane anyway).
                            size_demand: placed.is_some() && !cell.is_session_visible(),
                        },
                    )
                    .await
                {
                    log::warn!(
                        "view: SubscribePane to {:?} pane {} failed: {e}",
                        cell.conn,
                        cell.pane_id
                    );
                } else {
                    // The subscription is on its way: whatever made the cell
                    // unreachable is over.
                    cell.unavailable = None;
                }
            }
        }
    }
    Ok(())
}

/// One verification pass over the restored remote cells of `infos`, the raw
/// `ViewList` (never the filtered cache, which hides views of unverified
/// cells). See [`crate::client::view_verify`].
async fn verify_view_cells(
    mgr: &mut ConnectionManager,
    verifier: &mut crate::client::view_verify::Verifier,
    infos: &[crate::protocol::ViewInfo],
) -> Result<()> {
    use crate::client::view_verify::{pending_remote_cells, Step};
    let cells = pending_remote_cells(infos);
    let steps = verifier.plan(
        &cells,
        |r| mgr.remote_state(r),
        |r| mgr.failure(r),
        |r| mgr.has_remote(r),
        Instant::now(),
    );
    for step in steps {
        match step {
            Step::Dial(remote) => {
                log::info!("view verify: dialling remote '{remote}' to check restored view cells");
                mgr.begin_connect_remote(&remote);
            }
            Step::Redial(remote) => {
                log::info!(
                    "view verify: remote '{remote}' was lost before it answered; dialling it again"
                );
                if !mgr.begin_redial_remote(&remote) {
                    send_view_verdicts(mgr, verifier.unreachable(&remote, &cells)).await?;
                }
            }
            Step::AskTree(remote) => {
                let conn = ConnId::Remote(remote);
                if let Err(e) = mgr.send(&conn, ClientMessage::ListSessionTree).await {
                    log::warn!("view verify: ListSessionTree to {conn:?} failed: {e}");
                }
            }
            Step::Abandon(remote) => {
                log::info!("view verify: remote '{remote}' never sent its session tree");
                mgr.abandon_remote(&remote);
            }
            Step::Mismatch(remote) => {
                log::info!(
                    "view verify: remote '{remote}' runs another protocol; its cells stay unverified"
                );
            }
            Step::Unreachable(remote) => {
                log::info!("view verify: remote '{remote}' is unreachable");
                send_view_verdicts(mgr, verifier.unreachable(&remote, &cells)).await?;
            }
        }
    }
    Ok(())
}

/// Judge the pending cells on `remote` from a session tree it sent.
async fn verify_view_cells_from_tree(
    mgr: &mut ConnectionManager,
    verifier: &mut crate::client::view_verify::Verifier,
    infos: &[crate::protocol::ViewInfo],
    remote: &str,
    tree: &crate::client::view_verify::RemoteTree,
) -> Result<()> {
    let cells = crate::client::view_verify::pending_remote_cells(infos);
    if cells.is_empty() {
        return Ok(());
    }
    let verdicts = verifier.verdict(remote, &cells, tree);
    send_view_verdicts(mgr, verdicts).await
}

/// `ViewAddCells` carrying the `state_id` of each remote among `cells`.
fn view_add_cells(
    id: ViewId,
    cells: Vec<(ConnDescriptor, crate::protocol::PaneId)>,
    state_ids: &HashMap<String, String>,
) -> ClientMessage {
    let remote_state_ids = cells
        .iter()
        .filter_map(|(conn, _)| match conn {
            ConnDescriptor::Remote(name) => {
                state_ids.get(name).map(|id| (name.clone(), id.clone()))
            }
            ConnDescriptor::Local => None,
        })
        .collect();
    ClientMessage::ViewAddCells {
        id,
        cells,
        remote_state_ids,
    }
}

async fn send_view_verdicts(
    mgr: &mut ConnectionManager,
    verdicts: Vec<crate::client::view_verify::Verdict>,
) -> Result<()> {
    for v in verdicts {
        log::info!(
            "view verify: sending a verdict on view {}: {} live, {} dormant, {} gone",
            v.view,
            v.live.len(),
            v.dormant.len(),
            v.gone.len()
        );
        mgr.send(
            &ConnId::Local,
            ClientMessage::ViewCellsVerified {
                id: v.view,
                live: v.live,
                dormant: v.dormant,
                gone: v.gone,
            },
        )
        .await?;
    }
    Ok(())
}

/// Why a pending cell is still pending, when this client knows more than the
/// marker says: an unverified cell on a remote that answered with another
/// protocol is labelled so. Read from the registry on every subscribe pass,
/// so every view shows it, whenever it is entered.
fn pending_reason(mgr: &ConnectionManager, cell: &crate::client::view::ViewCell) -> Option<String> {
    match (&cell.conn, cell.pending) {
        (ConnId::Remote(name), Some(crate::protocol::CellPending::Unverified))
            if mgr.failure(name) == Some(crate::client::registry::FailKind::Skew) =>
        {
            Some(format!("build mismatch: {name}"))
        }
        _ => None,
    }
}

/// Whether `conn` can be subscribed over right now, and if not, the short label
/// a view cell on it should show ([`ViewCell::unavailable`]).
///
/// `None` means "reachable, go ahead". Otherwise a remote this terminal has not
/// connected is dialed in the BACKGROUND (never awaited: an SSH dial takes
/// seconds and this runs on the event loop) and reported as `connecting to x…`;
/// a remote whose dial already failed, or one absent from this terminal's
/// config, reports `not connected: x`. The local connection is always reachable
/// -- losing it exits the client.
fn reach_conn(mgr: &mut ConnectionManager, conn: &ConnId) -> Option<String> {
    let name = match conn {
        ConnId::Local => return None,
        ConnId::Remote(name) => name,
    };
    match mgr.remote_state(name) {
        RemoteState::Connected => None,
        // Idle and configured: kick off the dial. `begin_connect_remote` is a
        // no-op for an unknown remote, which is exactly the `not connected` case.
        RemoteState::NotConnected if mgr.begin_connect_remote(name) => {
            Some(format!("connecting to {name}…"))
        }
        RemoteState::Connecting => Some(format!("connecting to {name}…")),
        // Only the LABEL: deleting this arm sends `Disconnected` to the catch-all,
        // which also refuses to dial, so no harness goes red for it (checked by
        // deleting it). What it buys is naming who ended the connection on the one
        // cell that can see it -- a cell added to a view AFTER the disconnect, whose
        // `ViewCell::disconnected` was never set, since `handle_connection_drop`
        // marks only the cells that existed when the drop happened. Reaching that
        // needs a second terminal composing the view, so it is untested.
        //
        // Keep the arm ahead of the catch-all anyway: a guard added there later that
        // dialled would bring back the connection the user just closed.
        RemoteState::Disconnected => Some(format!("disconnected: {name}")),
        _ => Some(format!("not connected: {name}")),
    }
}

/// Unsubscribe every cell of `view` from its source pane (view leave / cell
/// removal). Best-effort per cell.
async fn unsubscribe_view_cells(
    mgr: &mut ConnectionManager,
    view: &crate::client::view::ClientView,
) -> Result<()> {
    for cell in &view.cells {
        // Best-effort per cell: a gone connection must not abort the leave/close
        // path or exit the client.
        if let Err(e) = mgr
            .send(
                &cell.conn,
                ClientMessage::UnsubscribePane {
                    pane_id: cell.pane_id,
                },
            )
            .await
        {
            log::warn!(
                "view: UnsubscribePane to {:?} pane {} failed: {e}",
                cell.conn,
                cell.pane_id
            );
        }
    }
    Ok(())
}

/// Send mouse capture and bracketed paste again when a remote connects or
/// drops. ssh's stderr is drained into the log, but a connect can still
/// overlap something else that writes to the terminal (a ProxyCommand that
/// opens `/dev/tty`, ssh's own prompts), and that may have turned them off.
///
/// The alternate screen is not sent here because entering it clears the
/// screen and no repaint follows. A `Redraw` sends the full set.
///
/// A failure is logged and not returned, because the client still works
/// without mouse capture.
fn reassert_input_modes(why: &str) {
    log::debug!("terminal: sending the input modes again: {why}");
    if let Err(e) = crate::client::terminal::enable_input_modes() {
        log::warn!("terminal: sending the input modes failed: {e:#}");
    }
}

/// Record that `name`'s transport is gone -- unless the USER is the reason it is.
///
/// A user disconnect kills the ssh child, so its pipe reports EOF a moment later
/// and the same cleanup runs a second time through `Incoming::Closed`. Everything
/// else on that path is idempotent, but `fail_remote` is not: it would overwrite
/// [`RemoteState::Disconnected`] with `Failed("connection lost")`, which redials
/// nothing but does put an error on a row the user closed deliberately.
fn mark_dropped(mgr: &mut ConnectionManager, name: &str) {
    if mgr.remote_state(name) == RemoteState::Disconnected {
        log::debug!("srv: connection closed for user-disconnected '{name}'; state left as is");
        return;
    }
    mgr.fail_remote_as(
        name,
        "connection lost".to_string(),
        crate::client::registry::FailKind::Lost,
    );
}

/// The client state [`handle_connection_drop`] and [`disconnect_remote_now`]
/// need, bundled so the two do not each take a parameter list nobody can read.
///
/// It is built at the three call sites (the `Incoming::Closed` arm and the two
/// disconnect handlers) out of the event loop's own locals, and is consumed by
/// the call.
struct DropCtx<'a> {
    mgr: &'a mut ConnectionManager,
    renderer: &'a mut Renderer,
    chrome: &'a mut crate::client::chrome::Chrome,
    views: &'a mut [crate::client::view::ClientView],
    active_view: &'a mut Option<usize>,
    input: &'a mut InputHandler,
    whichkey: &'a WhichKeyPopup,
    theme: &'a crate::config::theme::Theme,
    compositor_theme: &'a crate::config::theme::CompositorTheme,
    view_border_style: &'a crate::config::BorderStyle,
    which_key_position: &'a crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&'a crate::protocol::PaneRect>,
    last_local_session: &'a Option<String>,
    attach_check: &'a mut Option<AttachCheck>,
    creating_session: &'a mut Option<(ConnId, String)>,
    live_sessions: &'a mut HashMap<ConnId, Vec<String>>,
    move_follow: &'a mut MoveFollow,
    wants_session_tree: bool,
    wants_agents: bool,
}

/// Disconnect the remote `name` at the user's request: end the transport, then
/// run the SAME cleanup a dropped connection runs.
///
/// One function behind the session manager's `d y` and the `RemoteDisconnect`
/// command, so the two cannot drift. Naming a remote that is not up is a no-op
/// beyond a log line.
async fn disconnect_remote_now(name: &str, cx: DropCtx<'_>) -> Result<AfterDrop> {
    let state = cx.mgr.remote_state(name);
    if state != RemoteState::Connected && state != RemoteState::Connecting {
        log::warn!("disconnect '{name}': not connected ({state:?}); nothing to do");
        return Ok(AfterDrop::Continue);
    }
    log::info!("disconnecting remote '{name}' at the user's request");
    let id = ConnId::Remote(name.to_string());
    // Read the generation BEFORE the teardown: `disconnect_remote` does not
    // advance it (only installing a transport does), so this is the generation of
    // the connection being ended and the cleanup below is therefore current.
    let generation = cx.mgr.current_generation(&id);
    // Order matters: the state must read `Disconnected` BEFORE the cleanup runs,
    // so `mark_dropped` inside it -- and again when the ssh EOF arrives as an
    // `Incoming::Closed` -- leaves it alone instead of reporting a lost
    // connection the user caused on purpose.
    cx.mgr.disconnect_remote(name);
    handle_connection_drop(&id, generation, cx).await
}

/// What the caller must do after [`handle_connection_drop`] has run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AfterDrop {
    /// Carry on with the event loop.
    Continue,
    /// Nothing is left to render for: leave the client's main loop.
    ExitClient,
}

/// Everything a connection going away requires of the client, whether the far
/// end hung up (`Incoming::Closed`) or the user disconnected the remote from the
/// session manager.
///
/// Both paths must do the identical work (tell the panels, mark the view cells,
/// hand the foreground back to local), so they share one body rather than two
/// that drift. The user path calls
/// [`ConnectionManager::disconnect_remote`] FIRST and this second: every step
/// here is idempotent (the `!cell.disconnected` guard, a `set_foreground` to a
/// connection already in front), so the `Closed` that the ssh pipe's EOF
/// delivers a moment later runs it again harmlessly.
///
/// `generation` is the transport the drop belongs to. A stale one is discarded
/// whole: a disconnect followed immediately by a reconnect leaves the OLD
/// reader's EOF still in flight, and running this for it would tear down the
/// connection that just came up.
async fn handle_connection_drop(
    src: &ConnId,
    generation: u64,
    cx: DropCtx<'_>,
) -> Result<AfterDrop> {
    if !cx.mgr.is_current_generation(src, generation) {
        log::debug!(
            "srv: ignoring a Closed from a superseded transport for {src:?} \
             (generation {generation}, now {})",
            cx.mgr.current_generation(src)
        );
        return Ok(AfterDrop::Continue);
    }
    let DropCtx {
        mgr,
        renderer,
        chrome,
        views,
        active_view,
        input,
        whichkey,
        theme,
        compositor_theme,
        view_border_style,
        which_key_position,
        viewport_top,
        focused_pane_rect,
        last_local_session,
        attach_check,
        creating_session,
        live_sessions,
        move_follow,
        wants_session_tree,
        wants_agents,
    } = cx;
    log::debug!("srv: connection closed src={:?}", src);
    if matches!(src, ConnId::Remote(_)) {
        reassert_input_modes("a remote dropped");
    }
    live_sessions.remove(src);
    forget_pending_on(src, attach_check, creating_session);
    // An open agent switcher must not offer a jump to a machine that is gone.
    if let Some(sw) = input.agent_switch.as_mut() {
        sw.drop_conn(src);
    }
    move_follow.conn_dropped(src);
    // The tab picker names tabs of that one machine, so it has nothing left
    // to offer.
    if input.tab_picker.as_ref().is_some_and(|tp| tp.conn() == src) {
        input.tab_picker = None;
        input.mode = Mode::Normal;
        renderer.clear_overlay()?;
    }
    if input
        .layout_switch
        .as_ref()
        .is_some_and(|ls| ls.conn() == src)
    {
        input.layout_switch = None;
        input.mode = Mode::Normal;
        renderer.clear_overlay()?;
    }
    // Panels scope their state by connection: tell them
    // before anything else here can `continue` or return.
    if wants_session_tree || wants_agents || chrome.wants_quota() {
        chrome
            .broadcast(&crate::client::sidebar::PluginEvent::ConnectionLost { conn: src.clone() });
        // Repaint so the dropped server's rows go away.
        // Skipped over a live view: the cells below are
        // about to be marked disconnected, and painting
        // twice would show the stale half first.
        if active_view.is_none() {
            let (tc, tr) = renderer.size();
            chrome.paint(
                renderer,
                tc,
                tr,
                compositor_theme,
                focused_pane_rect.filter(|_| active_view.is_none()),
            )?;
            renderer.flush()?;
        }
    }
    // Mark every view cell (across ALL views) that aliases a
    // pane on the dropped connection as disconnected. Done at
    // the very top of the arm, before the several early
    // returns/continues below, so no drop path skips it. If
    // the active view was touched, repaint so the label shows.
    let mut active_view_touched = false;
    for (vi, view) in views.iter_mut().enumerate() {
        for cell in view.cells.iter_mut() {
            if cell.conn == *src && !cell.disconnected {
                cell.disconnected = true;
                if *active_view == Some(vi) {
                    active_view_touched = true;
                }
            }
        }
    }
    if active_view_touched {
        if let Some(av) = *active_view {
            paint_view(
                renderer,
                chrome,
                &views[av],
                input,
                whichkey,
                theme,
                compositor_theme,
                view_border_style,
                which_key_position,
                viewport_top,
                focused_pane_rect,
            )?;
        }
    }
    if mgr.is_foreground(src) {
        match src {
            // Local foreground drop: exit the client (unchanged).
            ConnId::Local => return Ok(AfterDrop::ExitClient),
            // Foreground remote drop: fall back to local; MUST
            // NOT exit the client.
            ConnId::Remote(name) => {
                log::warn!("foreground remote '{name}' dropped; falling back to local");
                mark_dropped(mgr, name);
                // The standalone `attach-remote` flow has no local
                // connection to fall back to — exit gracefully.
                if !mgr.connected_ids().contains(&ConnId::Local) {
                    log::warn!("no local connection to fall back to; exiting");
                    return Ok(AfterDrop::ExitClient);
                }
                mgr.set_foreground(ConnId::Local);
                let content = content_rect_now(chrome)?;
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::Resize {
                        cols: content.width,
                        rows: content.height,
                    },
                )
                .await?;
                if last_local_session.is_some() {
                    *attach_check = Some(AttachCheck::LocalFallback);
                    mgr.send(&ConnId::Local, ClientMessage::ListSessions)
                        .await?;
                } else {
                    // Nothing to fall back to: open the session manager.
                    input.mode = Mode::SessionManager;
                    input.session_manager = Some(input.new_session_manager());
                    if let Some(sm) = input.session_manager.as_mut() {
                        sm.set_foreground(mgr.foreground().clone());
                        sm.set_roster(mgr.server_roster());
                    }
                    for id in mgr.connected_ids() {
                        mgr.send(&id, ClientMessage::ListSessionTree).await?;
                    }
                    mgr.send(
                        &ConnId::Local,
                        ClientMessage::ModeChanged {
                            mode: "SESSION_MANAGER".to_string(),
                        },
                    )
                    .await?;
                }
                // If the session manager was open when the remote
                // dropped, refresh it so the node stops showing
                // Connected and reflects the new foreground.
                if let Some(sm) = input.session_manager.as_mut() {
                    sm.set_foreground(mgr.foreground().clone());
                    sm.set_roster(mgr.server_roster());
                    let (c, r) = crossterm::terminal::size()?;
                    renderer.clear_overlay()?;
                    let draw_cmds = sm.render(c, r, theme);
                    renderer.render_whichkey_overlay(&draw_cmds)?;
                    renderer.flush()?;
                }
            }
        }
    } else {
        // A background remote dropped: mark it Failed and, if the
        // session manager is open, refresh its roster/rows.
        if let ConnId::Remote(name) = src {
            mark_dropped(mgr, name);
        }
        if let Some(sm) = input.session_manager.as_mut() {
            sm.set_foreground(mgr.foreground().clone());
            sm.set_roster(mgr.server_roster());
            let (c, r) = crossterm::terminal::size()?;
            renderer.clear_overlay()?;
            let draw_cmds = sm.render(c, r, theme);
            renderer.render_whichkey_overlay(&draw_cmds)?;
            renderer.flush()?;
        }
    }
    Ok(AfterDrop::Continue)
}

/// Map the client's [`ConnId`] to the wire [`ConnDescriptor`] carried in a
/// view-management intent's cell list. This is the intent-side half of the
/// descriptor mapping; the reverse (`ConnDescriptor → ConnId`, used when a
/// `ViewInfo` is synced into the cache) is
/// [`conn_from_descriptor`](crate::client::view::conn_from_descriptor).
fn descriptor_of_conn(conn: &ConnId) -> ConnDescriptor {
    match conn {
        ConnId::Local => ConnDescriptor::Local,
        ConnId::Remote(name) => ConnDescriptor::Remote(name.clone()),
    }
}

/// Enter (start displaying) the view at cache index `target_idx`, mirroring the
/// steps every enter path shares: leave any *other* currently-active view
/// (unsubscribe its cells), record the active index + id, `Detach` the
/// foreground session so its panes don't self-count as session-visible (bug4,
/// commit 8af74aa), then subscribe the target's cells and paint it.
///
/// Phase 2: membership/layout/focus/zoom already live in `views[target_idx]`
/// (synced from the server's `ViewList`); this only wires up *display* +
/// subscriptions, which are per-terminal.
#[allow(clippy::too_many_arguments)]
async fn enter_view(
    mgr: &mut ConnectionManager,
    views: &mut [crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    chrome: &mut crate::client::chrome::Chrome,
    mouse_grab: &mut Option<MouseGrab>,
    target_idx: usize,
    current_attached: &Option<(ConnId, String)>,
    renderer: &mut Renderer,
    input: &InputHandler,
    whichkey: &WhichKeyPopup,
    theme: &crate::config::theme::Theme,
    compositor_theme: &crate::config::theme::CompositorTheme,
    border_style: &crate::config::BorderStyle,
    which_key_position: &crate::config::WhichKeyPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
) -> Result<()> {
    if let Some(av) = *active_view {
        if av != target_idx {
            // Bounds-guard: `active_view` is always re-resolved against the
            // current `views` before this runs, but never index blindly.
            if let Some(v) = views.get(av) {
                unsubscribe_view_cells(mgr, v).await?;
            }
        }
    }
    *active_view = Some(target_idx);
    *active_view_id = Some(views[target_idx].id);
    broadcast_views(chrome, views, *active_view_id);
    // A view OPENS on its cells: whatever the user was doing in a panel, the
    // thing they just asked for is the view, so the keyboard goes there. They
    // can step back into the sidebar with a directional key. `leave_sidebar`
    // mirrors `focused_panel` first, so that step returns to the same panel.
    chrome.leave_sidebar();
    // A grab set before entering belongs to a gesture this view ended. The
    // mouse loop trusts a `Panel` grab for every drag and release, so a grab
    // that survived would send the view's next drag or release to that panel.
    *mouse_grab = None;
    // bug4: detach the foreground session so a cell aliasing one of its
    // active-tab panes streams content instead of showing the "Active in
    // session" placeholder. Guarded on a known session so the leave-to-session
    // exit path can always re-attach.
    if current_attached.is_some() {
        mgr.send_foreground(ClientMessage::Detach).await?;
    }
    let (c, r) = crossterm::terminal::size()?;
    renderer.resize(c, r);
    // A View composites into the CONTENT rect and blits it with `render_full`,
    // so the renderer keeps pointing at the content rect exactly as it does for
    // server frames. `resize` reset the content size to the whole terminal but
    // deliberately left the origin alone; both are re-pointed together here
    // (see `sync_content_rect`).
    let content = chrome.content_rect(c, r);
    sync_content_rect(renderer, chrome, &content);
    subscribe_view_cells(mgr, chrome, renderer, &mut views[target_idx], border_style).await?;
    paint_view(
        renderer,
        chrome,
        &views[target_idx],
        input,
        whichkey,
        theme,
        compositor_theme,
        border_style,
        which_key_position,
        viewport_top,
        focused_pane_rect,
    )?;
    Ok(())
}

/// Arm mirror mode over `scope`. For a tab the server holds the pin, so the
/// request goes to the scope's connection; the flag is set as it is sent,
/// because the server handles this client's messages in order and the next
/// `Input` is therefore mirrored without waiting for the answer. A failed send
/// leaves mirror mode off rather than ending the client. A View scope is held
/// by this client alone, so arming it sends nothing.
async fn arm_mirror(
    scope: MirrorScope,
    expect_tab: Option<u64>,
    input: &mut InputHandler,
    mirror_scope: &mut Option<MirrorScope>,
    seqs: &mut MirrorSeqs,
    mgr: &mut ConnectionManager,
) {
    if let MirrorScope::Tab { conn } = &scope {
        let seq = seqs.next(conn);
        if let Err(e) = mgr
            .send(
                conn,
                ClientMessage::SetMirror {
                    on: true,
                    seq,
                    expect_tab,
                },
            )
            .await
        {
            log::warn!("mirror: could not arm {scope:?}: {e}");
            return;
        }
        log::info!("mirror: armed {scope:?} seq={seq}");
    } else {
        log::info!("mirror: armed {scope:?}");
    }
    *mirror_scope = Some(scope);
    input.mirror = true;
}

/// End mirror mode, for the reason `why`. A tab scope always tells its
/// connection, which is harmless when the server has already cleared the pin,
/// so a pin cannot outlive the client's flag. A failed send is logged and
/// ignored, because the connection it would reach is gone and its pin with it.
async fn end_mirror(
    why: &str,
    input: &mut InputHandler,
    mirror_scope: &mut Option<MirrorScope>,
    seqs: &mut MirrorSeqs,
    mgr: &mut ConnectionManager,
) {
    input.mirror = false;
    let Some(scope) = mirror_scope.take() else {
        return;
    };
    log::info!("mirror: ended {scope:?} ({why})");
    let MirrorScope::Tab { conn } = scope else {
        return;
    };
    let seq = seqs.next(&conn);
    if let Err(e) = mgr
        .send(
            &conn,
            ClientMessage::SetMirror {
                on: false,
                seq,
                expect_tab: None,
            },
        )
        .await
    {
        log::warn!("mirror: could not tell {conn:?} that mirror ended: {e}");
    }
}

/// Send `data` to every pane the cells of `view` alias, each on its own
/// connection: the fan-out of a View under mirror mode. With `paste`, each
/// pane gets a `PasteToPane`, which its own server wraps by the pane's live
/// 2004 flag; a snapshot's copy of that flag can be stale.
///
/// Crash-safe like [`send_to_focused_cell`]: a failed send marks the cells of
/// that pane disconnected and the loop goes on to the next pane. Returns
/// `true` when a cell changed, meaning the caller must repaint.
async fn send_to_view_cells(
    mgr: &mut ConnectionManager,
    view: &mut crate::client::view::ClientView,
    data: &[u8],
    paste: bool,
    label: &str,
) -> bool {
    let targets = view_mirror_targets(view);
    let mut changed = false;
    for target in &targets {
        let msg = if paste {
            ClientMessage::PasteToPane {
                pane_id: target.pane_id,
                data: data.to_vec(),
            }
        } else {
            ClientMessage::InputToPane {
                pane_id: target.pane_id,
                data: data.to_vec(),
            }
        };
        if let Err(e) = mgr.send(&target.conn, msg).await {
            log::warn!(
                "view: mirrored {label} to {:?} pane {} failed: {e}; marking its cells disconnected",
                target.conn,
                target.pane_id
            );
            for cell in view
                .cells
                .iter_mut()
                .filter(|c| c.conn == target.conn && c.pane_id == target.pane_id)
            {
                cell.disconnected = true;
            }
            changed = true;
        }
    }
    log::debug!(
        "view: mirrored {label} {} bytes -> {} panes of view {}",
        data.len(),
        targets.len(),
        view.id
    );
    changed
}

/// Route raw bytes to the focused cell of `view`, addressed by pane identity
/// (never to the foreground: a client showing a view is detached, so anything
/// sent to the foreground is dropped by the server).
///
/// Cells that have `exited`, are `disconnected`, are `pending`, or are
/// `is_session_visible()` take no input: the first two have no pane left to
/// write to, a pending cell's pane is not known to be the one saved, and the last
/// paints a placeholder while its real session drives the pane.
///
/// Crash-safe by contract: a failed send (a torn-down remote writer) is NOT
/// propagated -- an input event must never exit the client. The cell is marked
/// disconnected instead and `true` is returned, meaning "the view changed, the
/// caller must repaint". `label` names the input path in the warning it logs.
async fn send_to_focused_cell(
    mgr: &mut ConnectionManager,
    view: &mut crate::client::view::ClientView,
    data: Vec<u8>,
    label: &str,
) -> bool {
    send_to_focused_cell_with(mgr, view, label, |pane_id| ClientMessage::InputToPane {
        pane_id,
        data,
    })
    .await
}

/// [`send_to_focused_cell`] for any message addressed to the focused cell's
/// pane, under the same rules for which cells take it and what a failed send
/// does.
async fn send_to_focused_cell_with(
    mgr: &mut ConnectionManager,
    view: &mut crate::client::view::ClientView,
    label: &str,
    message: impl FnOnce(crate::protocol::PaneId) -> ClientMessage,
) -> bool {
    let focused = view.focused;
    let target = view
        .cells
        .get(focused)
        .filter(|c| !c.exited && !c.disconnected && c.pending.is_none() && !c.is_session_visible())
        .map(|c| (c.conn.clone(), c.pane_id));
    let (conn, pane_id) = match target {
        Some(t) => t,
        None => return false,
    };
    if let Err(e) = mgr.send(&conn, message(pane_id)).await {
        log::warn!(
            "view: {label} to {:?} pane {} failed: {e}; marking cell disconnected",
            conn,
            pane_id
        );
        if let Some(cell) = view.cells.get_mut(focused) {
            cell.disconnected = true;
        }
        return true;
    }
    false
}

/// Whether a right press with `modifiers` held is one the user aimed at remux
/// rather than at the pane's application. Other modifiers held as well do not
/// matter.
fn menu_forced(
    modifiers: crossterm::event::KeyModifiers,
    cfg: crate::config::MenuModifier,
) -> bool {
    use crate::config::MenuModifier;
    use crossterm::event::KeyModifiers;
    match cfg {
        MenuModifier::Alt => modifiers.contains(KeyModifiers::ALT),
        MenuModifier::Ctrl => modifiers.contains(KeyModifiers::CONTROL),
        MenuModifier::None => false,
    }
}

/// How long a View cell's right press waits for its server to say the press
/// is unclaimed before the menu would be a surprise.
const VIEW_RIGHT_WAIT: Duration = Duration::from_secs(2);

/// A View cell's right press sent to the pane's server, waiting for
/// `PaneRightUnclaimed`. `at` is the press on screen, where the menu opens.
#[derive(Debug, Clone)]
struct ViewRightAsk {
    conn: ConnId,
    pane_id: crate::protocol::PaneId,
    view: ViewId,
    cell_id: crate::protocol::CellId,
    content: (u16, u16),
    at: (u16, u16),
    asked: Instant,
}

/// What a `PaneRightUnclaimed` does with the right press this client asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unclaimed {
    /// No ask matches its connection, pane and content point.
    NotAsked,
    TooLate,
    /// The View on screen, or the cell, is not the one asked about.
    ViewChanged,
    /// Open the menu of cell index `cell` of the View on screen.
    Open {
        cell: usize,
    },
}

impl Unclaimed {
    fn why(self) -> &'static str {
        match self {
            Unclaimed::NotAsked => "nothing asked",
            Unclaimed::TooLate => "the answer came too late",
            Unclaimed::ViewChanged => "the view changed",
            Unclaimed::Open { .. } => "the menu opens",
        }
    }
}

/// The verdict on an answer from `src` that pane `pane_id` did not take the
/// press at content point `content`, given the ask in flight and `view`, the
/// View on screen.
fn unclaimed_target(
    ask: Option<&ViewRightAsk>,
    src: &ConnId,
    pane_id: crate::protocol::PaneId,
    content: (u16, u16),
    view: Option<&crate::client::view::ClientView>,
    now: Instant,
) -> Unclaimed {
    let Some(ask) = ask.filter(|a| a.conn == *src && a.pane_id == pane_id && a.content == content)
    else {
        return Unclaimed::NotAsked;
    };
    if now.saturating_duration_since(ask.asked) > VIEW_RIGHT_WAIT {
        return Unclaimed::TooLate;
    }
    let cell = view.filter(|v| v.id == ask.view).and_then(|v| {
        v.index_of_id(ask.cell_id)
            .filter(|&i| v.cells[i].conn == *src && v.cells[i].pane_id == pane_id)
    });
    match cell {
        Some(cell) => Unclaimed::Open { cell },
        None => Unclaimed::ViewChanged,
    }
}

/// Whether a menu may open over a View now: Normal mode, no overlay, and no
/// menu already open.
fn view_menu_gate(input: &InputHandler) -> bool {
    input.mode == Mode::Normal && !input.has_overlay() && input.context_menu.is_none()
}

fn blocked_notice(reason: &str) -> String {
    format!("{reason}: Go to tab and Close pane are unavailable")
}

/// Open the context menu of cell `idx` of `view` at `anchor`, in screen
/// coordinates on a `screen` of `(cols, rows)`, and put on the View's bar why
/// any row is disabled. The caller repaints the View.
fn open_view_cell_menu(
    input: &mut InputHandler,
    mgr: &ConnectionManager,
    view: &crate::client::view::ClientView,
    idx: usize,
    anchor: (u16, u16),
    screen: (u16, u16),
) {
    let Some(facts) = crate::client::view::cell_menu_facts(view, idx, |name| {
        mgr.remote_state(name) == RemoteState::Connected
    }) else {
        return;
    };
    let items =
        crate::client::context_menu::view_cell_items(&facts, &|action| input.binding_hint(action));
    input.context_menu = crate::client::context_menu::ContextMenu::open(items, anchor, screen);
    log::debug!(
        "view menu: opened for view {} cell {} at {anchor:?}",
        facts.view,
        facts.cell
    );
    if let Some(reason) = &facts.blocked {
        show_view_notice(input, Some(view), blocked_notice(reason));
    }
}

/// The notice for a click on a disabled row of the menu open over `view`:
/// the cell's reason, if the row is a View cell's and the cell is blocked.
fn refused_row_notice(
    input: &InputHandler,
    mgr: &ConnectionManager,
    view: Option<&crate::client::view::ClientView>,
    row: usize,
) -> Option<String> {
    use crate::client::context_menu::MenuAction;
    let view = view?;
    let item = input.context_menu.as_ref()?.items().get(row)?;
    let MenuAction::ViewCell { view: id, cell, .. } = item.action else {
        return None;
    };
    if id != view.id {
        return None;
    }
    let idx = view.index_of_id(cell)?;
    let facts = crate::client::view::cell_menu_facts(view, idx, |name| {
        mgr.remote_state(name) == RemoteState::Connected
    })?;
    facts.blocked.as_deref().map(blocked_notice)
}

/// Run a View cell menu row on `view`, the View on screen. A row whose View
/// was left or whose cell is gone does nothing. The caller repaints the View.
async fn run_view_cell_op(
    mgr: &mut ConnectionManager,
    input: &mut InputHandler,
    view: Option<&crate::client::view::ClientView>,
    view_id: ViewId,
    cell_id: crate::protocol::CellId,
    op: crate::client::context_menu::ViewCellOp,
    pending: &mut Option<PendingCellLookup>,
) -> Result<()> {
    use crate::client::context_menu::ViewCellOp;
    let Some(view) = view.filter(|v| v.id == view_id) else {
        log::warn!("view menu: {op:?} dropped, view {view_id} is not on screen");
        return Ok(());
    };
    let Some(idx) = view.index_of_id(cell_id) else {
        log::warn!("view menu: {op:?} dropped, view {view_id} has no cell {cell_id}");
        return Ok(());
    };
    log::debug!("view menu: {op:?} on view {view_id} cell {cell_id}");
    match op {
        ViewCellOp::Zoom(mode) => {
            if view.focused != idx {
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::ViewSetFocus {
                        id: view_id,
                        cell_id,
                    },
                )
                .await?;
            }
            mgr.send(
                &ConnId::Local,
                ClientMessage::ViewToggleZoom { id: view_id, mode },
            )
            .await?;
        }
        ViewCellOp::GotoTab => {
            // As the key does: a prefix may have left the server's bar in
            // COMMAND, and the jump lands on that bar.
            if let Err(e) = mgr
                .send_foreground(ClientMessage::ModeChanged {
                    mode: "NORMAL".to_string(),
                })
                .await
            {
                log::warn!("view menu: telling the server the mode failed: {e}");
            }
            begin_cell_lookup(mgr, input, view, idx, LookupPurpose::Goto, false, pending).await;
        }
        ViewCellOp::Remove => eject_view_cell(mgr, view_id, cell_id).await?,
        ViewCellOp::ClosePane => {
            begin_cell_lookup(mgr, input, view, idx, LookupPurpose::Close, false, pending).await;
        }
    }
    Ok(())
}

/// While a view is active, decide what a `RemuxCommand` does and apply it,
/// returning `true` when the command was consumed (the caller should `continue`
/// and forward nothing) or `false` when it must fall through to the normal path.
///
/// This is the single interception point used by both `InputAction::Execute`
/// and each command of `InputAction::ExecuteChain`. It fixes a crash: without
/// it, a structural command like `PaneClose` (`Prefix p x`) was forwarded to the
/// masked foreground server, which is not the pane the user sees.
///
/// Phase 2: view-management commands no longer mutate the local view. They send
/// an **intent** to the local server (which owns the shared-view registry); the
/// resulting `ViewList` broadcast drives the repaint on every terminal. The one
/// local decision made here is directional focus: which cell is the neighbor
/// depends on this terminal's geometry, so it is resolved locally (a clone probe
/// of `move_focus`) into a target `cell_id` and sent as `ViewSetFocus`.
///
/// - `PaneFocus{Left,Right,Up,Down}` -> resolve the neighbor cell locally, send
///   `ViewSetFocus { cell_id }`; with no neighbour that way, hand the key to
///   `chrome::intercept_focus` so a sidebar on that edge can take the keyboard
///   (and, from inside a panel, give it back). Still consumed either way --
///   see the directional branch for why a fall-through would reach the masked
///   server.
/// - `LayoutNext` -> `ViewCycleLayout`.
/// - `Resize{Left,Right,Up,Down}` -> `ViewResizeCell { dir, amount }` with focus
///   on the cells; with a PANEL focused, resize the SIDEBAR here instead and
///   re-subscribe the view's cells to the content rect that moved
///   (`handle_chrome_resize` cannot: it repaints with `chrome.paint`).
/// - `PaneMove{Left,Right,Up,Down}` -> `ViewMoveCell { dir }`.
/// - `PaneStackInto*` -> `ViewStackCell` with the cell beside the focused one,
///   picked here on this terminal's geometry; `PaneUnstack*` ->
///   `ViewUnstackCell`; `PaneStackNext` and `PaneStackPrev` -> `ViewSetFocus`
///   on the next or previous member of the stack. With nothing to do, and for
///   `PaneStackAdd`, a notice on the view's bar says why, and nothing is sent.
/// - `PaneToggleZoom`, `PaneToggleZoomFullscreen` and `PaneToggleZoomFloat` ->
///   `ViewToggleZoom`. `PaneToggleZoom` carries no mode: the server resolves it
///   from `[zoom]`, which a client never reads.
/// - `SetMaster` -> `ViewSetMaster` (Master layout + promote the focused cell).
/// - `PaneClose` -> eject the focused cell: `ViewRemoveCell { cell_id }` (the
///   real pane is untouched; the resync unsubscribes it).
/// - `ToggleStyle` -> repaint the view's cells in the (already flipped, see
///   `view_border_style`) border style. Client-local; nothing is forwarded.
/// - `SessionDetach` -> NOT consumed (returns `false`) so the caller's detach
///   path runs and the client exits.
/// - `SendKey(bytes)` -> route the raw bytes to the focused cell's pane by
///   identity (best-effort), never to the foreground (per-terminal, unchanged).
/// - `PaneClear` -> `^L` to the focused cell's pane as `InputToPane`, which
///   keeps the scrollback; `PaneClearScrollback` -> `ClearPaneScrollback` for
///   that pane. Both go to the cell's own connection, and both repaint the
///   whole screen.
/// - `PaneMenu` -> the focused cell's own menu, built by the client; nothing
///   is sent, because the foreground server's focused pane is not the cell.
/// - `Resize{Left,Right,Up,Down}` while a PANEL holds the keyboard -> swallowed.
///   `handle_chrome_resize` moves the content rect without re-subscribing the
///   view's cells, and it runs after this.
/// - every other structural / server command -> NO-OP: consumed, nothing sent.
#[allow(clippy::too_many_arguments)]
async fn handle_view_command(
    cmd: &RemuxCommand,
    mgr: &mut ConnectionManager,
    views: &mut [crate::client::view::ClientView],
    av: usize,
    renderer: &mut Renderer,
    chrome: &mut crate::client::chrome::Chrome,
    input: &mut InputHandler,
    mirror_scope: Option<&MirrorScope>,
    whichkey: &mut WhichKeyPopup,
    theme: &crate::config::theme::Theme,
    compositor_theme: &crate::config::theme::CompositorTheme,
    border_style: &crate::config::BorderStyle,
    which_key_position: &crate::config::WhichKeyPosition,
    status_bar: &crate::config::StatusBarPosition,
    viewport_top: usize,
    focused_pane_rect: Option<&crate::protocol::PaneRect>,
) -> Result<bool> {
    use crate::server::layout::FocusDirection;

    // Common "hide the which-key popup" step shared by the consuming branches.
    macro_rules! hide_whichkey {
        () => {
            if whichkey.visible {
                whichkey.hide();
                renderer.clear_overlay()?;
            }
        };
    }
    // Repaint the (still-stale) active view so hiding the popup leaves no
    // artifacts; the ensuing `ViewList` from the intent repaints authoritatively.
    macro_rules! repaint {
        () => {
            paint_view(
                renderer,
                chrome,
                &views[av],
                input,
                whichkey,
                theme,
                compositor_theme,
                border_style,
                which_key_position,
                viewport_top,
                focused_pane_rect,
            )?;
        };
    }

    let view_id = views[av].id;

    // A neighbour is resolved against the rect the view is PAINTED into, not the
    // raw terminal: with a sidebar open the two differ, and a neighbour computed
    // from the wrong width is the wrong cell.
    let (cols, rows) = renderer.size();
    let content = chrome.content_rect(cols, rows);
    let area = crate::server::layout::Rect {
        x: 0,
        y: 0,
        width: content.width,
        height: content.height,
    };
    let add_key = input.binding_hint("ViewAddPane");
    if let Some(step) =
        crate::client::view::stack_command(&views[av], area, cmd, add_key.as_deref())
    {
        hide_whichkey!();
        match step {
            Ok(msg) => mgr.send(&ConnId::Local, msg).await?,
            Err(why) => {
                log::info!("view {view_id}: {why}");
                show_view_notice(input, Some(&views[av]), why);
            }
        }
        repaint!();
        return Ok(true);
    }

    let dir = match cmd {
        RemuxCommand::PaneFocusLeft => Some(FocusDirection::Left),
        RemuxCommand::PaneFocusRight => Some(FocusDirection::Right),
        RemuxCommand::PaneFocusUp => Some(FocusDirection::Up),
        RemuxCommand::PaneFocusDown => Some(FocusDirection::Down),
        _ => None,
    };
    if let Some(dir) = dir {
        hide_whichkey!();
        // A panel already holds the keyboard: this is the way OUT, and the view
        // must not see the key at all. Running `move_focus` first would move a
        // CELL and leave the user stuck in the sidebar.
        let mut handled = matches!(
            chrome.focus,
            crate::client::chrome::ChromeFocus::Sidebar { .. }
        ) && crate::client::chrome::intercept_focus(
            chrome,
            dir.clone(),
            None,
            None,
            cols,
            rows,
            status_bar,
        );
        if !handled {
            // Resolve the neighbor cell with THIS terminal's geometry (a clone
            // probe so the cache isn't mutated), then intent the shared focus
            // change. The repaint arrives via the resulting `ViewList`.
            let cells = crate::client::view::cells_area(area);
            let mut probe = views[av].clone();
            if probe.move_focus(dir.clone(), cells) {
                let cell_id = probe.focused_id();
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::ViewSetFocus {
                        id: view_id,
                        cell_id,
                    },
                )
                .await?;
                handled = true;
            } else if views[av].floated().is_some() {
                // A tab ends a float on this key whether or not a neighbour
                // exists, so the key does not go on to a sidebar.
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::ViewReleaseFloat { id: view_id },
                )
                .await?;
                handled = true;
            }
        }
        if !handled {
            // At the view's edge. `focused_pane_rect` names a server pane that
            // is not on screen while a view is up, so the edge test runs against
            // the focused CELL -- inset to its INTERIOR, because that is the
            // shape `intercept_focus` expects (the server reports a pane's
            // interior) and it adds the border back itself.
            let rect = crate::client::view::cell_rects(&views[av], area)
                .get(views[av].focused)
                .copied()
                .flatten()
                .map(|r| {
                    let inner = crate::client::view::cell_content_rect(
                        &views[av],
                        views[av].focused,
                        r,
                        border_style,
                    );
                    crate::protocol::PaneRect {
                        x: inner.x,
                        y: inner.y,
                        width: inner.width,
                        height: inner.height,
                        // Reaching here means `move_focus` found no cell that way.
                        neighbors: crate::protocol::FocusNeighbors::default(),
                    }
                });
            crate::client::chrome::intercept_focus(
                chrome,
                dir,
                rect.as_ref(),
                None,
                cols,
                rows,
                status_bar,
            );
        }
        // Consumed even when nothing took it. The foreground server is MASKED
        // behind the view, so a fall-through would move focus in a session the
        // user is not looking at.
        repaint!();
        return Ok(true);
    }

    match cmd {
        RemuxCommand::LayoutNext => {
            hide_whichkey!();
            mgr.send(
                &ConnId::Local,
                ClientMessage::ViewCycleLayout { id: view_id },
            )
            .await?;
            repaint!();
            Ok(true)
        }
        RemuxCommand::ResizeLeft(amount)
        | RemuxCommand::ResizeRight(amount)
        | RemuxCommand::ResizeUp(amount)
        | RemuxCommand::ResizeDown(amount) => {
            hide_whichkey!();
            let dir = match cmd {
                RemuxCommand::ResizeLeft(_) => FocusDirection::Left,
                RemuxCommand::ResizeRight(_) => FocusDirection::Right,
                RemuxCommand::ResizeUp(_) => FocusDirection::Up,
                RemuxCommand::ResizeDown(_) => FocusDirection::Down,
                _ => unreachable!(),
            };
            // A panel holds the keyboard, so the resize is the SIDEBAR's. Done
            // here rather than by `handle_chrome_resize`, which repaints with
            // `chrome.paint` and never re-subscribes: moving the content rect
            // resizes the view's CELLS, and a cell still demanding its old size
            // shows a pane reflowed to a rect that is no longer on screen. This
            // is the sidebar-toggle path's pair (`subscribe_view_cells` +
            // `paint_view`) applied to the same geometry change.
            if matches!(
                chrome.focus,
                crate::client::chrome::ChromeFocus::Sidebar { .. }
            ) {
                // `Renderer::size`, not `terminal::size()`, because
                // `subscribe_view_cells` lays the cells out against the front
                // buffer and the two disagree inside the SIGWINCH window.
                let (tc, tr) = renderer.size();
                let before = chrome.content_rect(tc, tr);
                let persisted_before =
                    crate::client::sidebar_state::SidebarState::from_chrome(chrome);
                if crate::client::chrome::intercept_resize(chrome, dir, *amount, tc, tr) {
                    if crate::client::sidebar_state::SidebarState::from_chrome(chrome)
                        != persisted_before
                    {
                        crate::client::sidebar_state::save(chrome);
                    }
                    let content = chrome.content_rect(tc, tr);
                    if content != before {
                        sync_content_rect(renderer, chrome, &content);
                        mgr.send_foreground(ClientMessage::Resize {
                            cols: content.width,
                            rows: content.height,
                        })
                        .await?;
                        subscribe_view_cells(mgr, chrome, renderer, &mut views[av], border_style)
                            .await?;
                    }
                }
                repaint!();
                return Ok(true);
            }
            if !views[av].cells.is_empty() {
                let cell_id = views[av].focused_id();
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::ViewResizeCell {
                        id: view_id,
                        cell_id,
                        dir,
                        amount: *amount,
                    },
                )
                .await?;
            }
            repaint!();
            Ok(true)
        }
        RemuxCommand::PaneMoveLeft
        | RemuxCommand::PaneMoveRight
        | RemuxCommand::PaneMoveUp
        | RemuxCommand::PaneMoveDown => {
            hide_whichkey!();
            let dir = match cmd {
                RemuxCommand::PaneMoveLeft => FocusDirection::Left,
                RemuxCommand::PaneMoveRight => FocusDirection::Right,
                RemuxCommand::PaneMoveUp => FocusDirection::Up,
                RemuxCommand::PaneMoveDown => FocusDirection::Down,
                _ => unreachable!(),
            };
            if !views[av].cells.is_empty() {
                let cell_id = views[av].focused_id();
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::ViewMoveCell {
                        id: view_id,
                        cell_id,
                        dir,
                    },
                )
                .await?;
            }
            repaint!();
            Ok(true)
        }
        RemuxCommand::PaneToggleZoom
        | RemuxCommand::PaneToggleZoomFullscreen
        | RemuxCommand::PaneToggleZoomFloat => {
            hide_whichkey!();
            if !views[av].cells.is_empty() {
                let mode = match cmd {
                    RemuxCommand::PaneToggleZoomFloat => Some(crate::config::ZoomMode::Float),
                    RemuxCommand::PaneToggleZoomFullscreen => {
                        Some(crate::config::ZoomMode::Fullscreen)
                    }
                    _ => None,
                };
                mgr.send(
                    &ConnId::Local,
                    ClientMessage::ViewToggleZoom { id: view_id, mode },
                )
                .await?;
            }
            repaint!();
            Ok(true)
        }
        RemuxCommand::SetMaster => {
            // Both halves of the tab behaviour, server-side: switch the view to
            // the Master layout AND promote the focused cell into the master
            // slot. Sent to the LOCAL server, which owns the shared-view
            // registry even when the cells alias remote panes; the authoritative
            // repaint arrives with the resulting `ViewList`.
            hide_whichkey!();
            if !views[av].cells.is_empty() {
                mgr.send(&ConnId::Local, ClientMessage::ViewSetMaster { id: view_id })
                    .await?;
            }
            repaint!();
            Ok(true)
        }
        RemuxCommand::ToggleStyle => {
            // Border style is a display preference, not a structural change, so
            // it is NOT a no-op in a view: the caller has already flipped the
            // client-local `view_border_style` (so `border_style` here is the NEW
            // one and `repaint!` shows it) and the cells are simply redrawn in it.
            //
            // Deliberately NOT forwarded to the server. `Session::border_style`
            // is PER-SESSION state, and a view's cells alias panes across several
            // sessions and machines that each own their own style -- so there is
            // no single "the session" whose style a view could mirror. (A forward
            // would also be dead anyway: entering a view detaches the foreground
            // session, and the server drops any command from a client with no
            // attached session.) The view's frame is client-local, exactly as a
            // view's geometry already is.
            hide_whichkey!();
            // The interior a cell paints changed size (a border was gained or
            // lost on every edge), so re-demand the new content size.
            subscribe_view_cells(mgr, chrome, renderer, &mut views[av], border_style).await?;
            repaint!();
            Ok(true)
        }
        RemuxCommand::PaneClose => {
            // Eject the focused cell from the view -- do NOT close the real pane.
            // The resync (ViewList) removes the cell and unsubscribes it.
            hide_whichkey!();
            if !views[av].cells.is_empty() {
                let cell_id = views[av].focused_id();
                eject_view_cell(mgr, view_id, cell_id).await?;
            }
            repaint!();
            Ok(true)
        }
        // Let the caller's detach path run (it exits the client).
        RemuxCommand::SessionDetach => Ok(false),
        RemuxCommand::SendKey(bytes) => {
            // Route raw bytes to the focused cell by identity (never the
            // foreground). Best-effort, matching the crash-safe input path.
            // A session-visible cell shows a placeholder, not the pane's live
            // content, so raw input is suppressed (the pane is driven by its real
            // session); view-management shortcuts still act on the view because
            // they are separate commands handled above, not `SendKey`.
            let changed = if mirrors_view(mirror_scope, Some(views[av].id)) {
                send_to_view_cells(mgr, &mut views[av], bytes, false, "SendKey").await
            } else {
                send_to_focused_cell(mgr, &mut views[av], bytes.clone(), "SendKey").await
            };
            if changed {
                repaint!();
            }
            Ok(true)
        }
        // The focused cell's own menu, built here: the foreground server's
        // focused pane is not the cell on screen, so nothing is sent.
        RemuxCommand::PaneMenu => {
            hide_whichkey!();
            let idx = views[av].focused;
            if !view_menu_gate(input) {
                log::debug!("view menu: refused by key, not in Normal mode or an overlay is open");
            } else {
                let (tc, tr) = renderer.size();
                let content = chrome.content_rect(tc, tr);
                let area = crate::server::layout::Rect {
                    x: 0,
                    y: 0,
                    width: content.width,
                    height: content.height,
                };
                match crate::client::view::cell_menu_anchor(&views[av], area, idx, border_style) {
                    Some((x, y)) => open_view_cell_menu(
                        input,
                        mgr,
                        &views[av],
                        idx,
                        (content.x + x, content.y + y),
                        (tc, tr),
                    ),
                    None => log::debug!("view menu: the focused cell has no rect"),
                }
            }
            repaint!();
            Ok(true)
        }
        // Routed by the cell's own connection and pane id, so a cell aliasing
        // a remote pane clears that pane on its own server.
        RemuxCommand::PaneClear | RemuxCommand::PaneClearScrollback => {
            hide_whichkey!();
            if matches!(cmd, RemuxCommand::PaneClear) {
                send_to_focused_cell(mgr, &mut views[av], vec![0x0c], "PaneClear").await;
            } else {
                send_to_focused_cell_with(mgr, &mut views[av], "PaneClearScrollback", |pane_id| {
                    ClientMessage::ClearPaneScrollback { pane_id }
                })
                .await;
            }
            // `paint_view` alone is not a full repaint: with a sidebar up the
            // client owns the status bar, and `Chrome::paint_status_bar` skips
            // a row the front buffer already holds. The replay puts it back.
            crate::client::terminal::enable_terminal_modes()?;
            renderer.repaint_all()?;
            repaint!();
            Ok(true)
        }
        // Every other structural / server command is a NO-OP while in a view:
        // consume it, forward nothing. Hide the which-key popup (as the normal
        // path does) and repaint so the view is left clean.
        _ => {
            if whichkey.visible {
                whichkey.hide();
                renderer.clear_overlay()?;
                repaint!();
            }
            Ok(true)
        }
    }
}

/// Tear down the active view (if any) before switching the foreground
/// session/server. A live view's `paint_view` overrides the screen and masks
/// the switched-to session, so every switch entry point must leave the view
/// first: unsubscribe its cells and clear `active_view`. A no-op when no view is
/// active.
///
/// Unlike the `ViewClose` handler, this deliberately does NOT resize/re-render:
/// the switch that follows sends its own `Resize` (via `switch_to_server`) or
/// `Attach`, and the resulting server `FullRender` repaints the screen.
async fn leave_active_view(
    mgr: &mut ConnectionManager,
    views: &[crate::client::view::ClientView],
    active_view: &mut Option<usize>,
    active_view_id: &mut Option<ViewId>,
    chrome: &mut crate::client::chrome::Chrome,
    mouse_grab: &mut Option<MouseGrab>,
) -> Result<()> {
    if let Some(av) = *active_view {
        unsubscribe_view_cells(mgr, &views[av]).await?;
        *active_view = None;
        *active_view_id = None;
        broadcast_views(chrome, views, None);
        // Symmetric with `enter_view`: the screen goes back to the content, so
        // focus does too. This is a real transition now, not a tidy-up of an
        // unreachable state -- a panel CAN hold the keyboard inside a view --
        // and leaving on the panel would drop the user somewhere they did not
        // ask to be. A grab claimed by a gesture in the view must not survive
        // into the next gesture on the session either.
        chrome.leave_sidebar();
        *mouse_grab = None;
    }
    Ok(())
}

/// Tell the views panels which views exist and which one this client shows.
///
/// Called after every write of `active_view_id` as well as after every change
/// to the cache, because entering and leaving a view are client-side and no
/// `ViewList` arrives to carry the new mark.
fn broadcast_views(
    chrome: &mut crate::client::chrome::Chrome,
    views: &[crate::client::view::ClientView],
    active: Option<ViewId>,
) {
    let rows = views
        .iter()
        .map(|v| crate::client::sidebar::ViewRowInfo {
            id: v.id,
            name: v.name.clone(),
            cells: v.cells.len(),
            layout: v.layout_name().to_string(),
            zoomed: v.zoom.is_some(),
        })
        .collect();
    chrome.broadcast(&crate::client::sidebar::PluginEvent::Views {
        views: rows,
        active,
    });
}

/// The client's view cache in the session manager's plain shape: each view's
/// id, name, and cells as `(cell_id, conn, pane_id)` in cell order.
fn session_manager_views(
    views: &[crate::client::view::ClientView],
) -> Vec<crate::client::tree_model::ViewEntry> {
    views
        .iter()
        .map(|v| {
            let cells = v
                .cells
                .iter()
                .map(|c| (c.id, c.conn.clone(), c.pane_id))
                .collect();
            (v.id, v.name.clone(), cells)
        })
        .collect()
}

/// The inner client event loop.
async fn run_client_loop(
    mgr: &mut ConnectionManager,
    config: &Config,
    initial_local_session: Option<String>,
) -> Result<()> {
    use crossterm::event::EventStream;

    config.validate();

    let mut event_stream = EventStream::new();
    let keybindings = config.keybinding_tree();
    let leader_key = config.leader_key();
    log::debug!("run_client_loop: leader_key={:?}", leader_key);
    let shortcut_bindings = config.shortcut_bindings();
    let session_manager_bindings = config.session_manager_bindings();
    let mut input = InputHandler::new(
        keybindings,
        leader_key,
        shortcut_bindings,
        session_manager_bindings,
    );
    let mut renderer = {
        let (cols, rows) = crossterm::terminal::size()?;
        log::debug!("run_client_loop: terminal size={}x{}", cols, rows);
        Renderer::new(cols, rows)
    };
    let mut whichkey = WhichKeyPopup::new();
    let mut theme = config.theme();
    // `CompositorTheme` (CellColor) mirror of the client `Theme`, used to draw
    // the client-side view status bar with the same colors as the normal bar.
    let mut compositor_theme = config.compositor_theme();
    // Client-side sidebars. The server never learns they exist: the client
    // hands it a reduced content rect and paints the panels around the frames
    // it gets back. Rebuilt from scratch by the config hot-reload arm below --
    // that discards plugin state (the session tree's expansion and selection),
    // which is the accepted price of a `[[sidebar]]` block appearing without a
    // restart: the panel set can change shape entirely, so there is nothing to
    // carry across.
    let mut chrome = crate::client::chrome::Chrome::from_config(&config.sidebar);
    chrome.broadcast(&crate::client::sidebar::PluginEvent::PaneTitle {
        template: config.appearance.pane_title.clone(),
    });
    // The config supplies the defaults; anything the user changed at runtime
    // last time -- which sidebars are open, how wide, how the panels are
    // weighted -- is layered on top. Applied here, BEFORE the first
    // `content_rect`/`Resize` below, so the opening frame is already sized for
    // the sidebars the user will actually see. Never fails: a missing,
    // unreadable, or corrupt state file degrades to the config defaults.
    crate::client::sidebar_state::apply(&mut chrome, &crate::client::sidebar_state::load());
    // Every `[[sidebar]]` edge this session has seen, at its last-seen values.
    // The hot-reload arm diffs the incoming config against it field by field
    // (see `sidebar_state::apply_on_reload`), so it MUST advance on every
    // reload -- left at the startup value, the second edit of a field would
    // diff against a value two reloads old and the precedence rule would
    // invert. It advances by UPSERT (`merge_seen_config`), not replacement, so
    // an edge whose block is commented out is still remembered when it comes
    // back.
    let mut prev_sidebar_cfg = config.sidebar.clone();
    let mut which_key_position = config.appearance.which_key_position.clone();
    // Where the popup terminal sits, and how the user has resized it. The
    // client places the popup itself; the server only sizes its PTY to what is
    // announced with `PopupSize`.
    let mut popup = PopupState::from_config(config);
    // Whether the last frame the foreground session sent holds a float zoom.
    let mut float_zoom = false;
    // Border style used to frame a VIEW's cells. This is client-local, and has
    // to be: `Session::border_style` is PER-SESSION server state, while a view's
    // cells alias panes across several sessions and machines at once, so there
    // is no single session style a view could inherit or mirror. (A view's
    // *geometry* is already per-terminal for the same reason, and staying
    // client-local needs no `PROTOCOL_VERSION` bump.)
    //
    // Seeded from `appearance.border_style` -- the same value each session is
    // seeded with, so a view opens in the style the user configured -- and
    // flipped by `ToggleStyle` wherever it executes, in a view or in a normal
    // tab. That last part is why `Ctrl-a g` reads as one toggle: whichever
    // surface the user pressed it on, the next view they open shows the style
    // they last chose.
    let mut view_border_style = config.appearance.border_style.clone();
    // Re-read on a config reload. The server keeps the value it started with.
    let mut pane_title = config.appearance.pane_title.clone();
    // Resolved once per load, because an unknown name logs a warning.
    let mut menu_modifier = config.mouse.menu_modifier();
    // The sidebars are framed in the SAME style, so a sidebar sits beside the
    // panes looking like one of them. Seeded here rather than in
    // `Chrome::from_config` so there is exactly one expression of "the style
    // the client is currently drawing with", and re-applied at every site that
    // flips it below.
    chrome.set_border_style(view_border_style.clone());

    // Spawn the config-file watcher for live hot-reload. This is best-effort:
    // if it fails to start we log and continue without hot-reload rather than
    // failing the client. We keep a spare sender (`_cfg_keepalive`) alive for
    // the loop's duration so `cfg_rx.recv()` stays Pending (never returns
    // `None`) even if the watcher never starts or its handle is dropped —
    // otherwise the select! branch below would busy-spin. `_cfg_watch` is bound
    // so the watcher isn't dropped for the loop's lifetime.
    let (cfg_tx, mut cfg_rx) = tokio::sync::mpsc::unbounded_channel::<Config>();
    let _cfg_keepalive = cfg_tx.clone();
    let _cfg_watch = match crate::config::watcher::watch_config(cfg_tx) {
        Ok(handle) => Some(handle),
        Err(e) => {
            log::warn!("client: config watcher failed to start: {e:#}");
            None
        }
    };
    // The status bar the server last described. See `paint_server_status_bar`.
    // Every read follows an assignment by a server frame in the same arm.
    let mut server_status: Option<crate::server::compositor::StatusInfo>;
    // Last known focused pane rect from the server, and cursor position.
    let mut focused_pane_rect: Option<crate::protocol::PaneRect> = None;
    let mut last_cursor_x: u16 = 0;
    let mut last_cursor_y: u16 = 0;
    // Last known hardware cursor visibility from a server render frame. Used to
    // restore the real cursor when tearing down a visual/search overlay (the
    // overlay clear hides it and no server frame may follow to bring it back).
    let mut last_cursor_visible: bool = true;

    // Scroll offset for the focused pane (0 = live view, >0 = scrolled back).
    // Used by visual mode and search. Normal mode scrolling uses server-owned offset.
    let mut scroll_offset: usize = 0;
    // The true server-owned viewport top (absolute index of the first visible
    // scrollback line). Updated ONLY from server render frames, so it stays a
    // stable coordinate for drawing search-match highlights even when
    // `scroll_offset` is transiently repurposed by in-view visual moves.
    let mut viewport_top: usize = 0;
    // Whether the client is currently scrolled back (server owns the actual
    // offset). Read from the render frames' `scroll_offset`, NEVER from
    // `viewport_top`: the latter is an absolute line index, so at maximum scroll
    // (the first line of history on the top row) it is exactly 0 -- identical to
    // the live tail. Deriving this flag from it made the client believe it was
    // unscrolled at precisely the maximum, and every path that returns to the
    // live tail (typing, Escape to Normal, leaving Visual, cancelling Search) is
    // gated on this flag, so none of them fired and the session looked dead.
    let mut is_scrolled: bool = false;
    // Baseline for computing VisualScroll deltas, in VisualState's own units
    // (lines-from-bottom). Re-synced to `vs.scroll_offset` at every point the
    // visual view moves without a VisualScroll delta being emitted: every visual
    // entry (keybinding, palette command, search landing) and mouse-wheel scroll.
    // The delta sent to the server is the CHANGE in this value, so an in-view
    // cursor move (which leaves `vs.scroll_offset` unchanged) yields delta 0.
    let mut last_visual_scroll: usize = 0;

    // The last local session we attached to; the fallback target if a
    // foreground-remote connection drops. Seeded from the pre-loop attach.
    let mut last_local_session: Option<String> = initial_local_session;

    // Set while a `SessionList` is awaited to settle an attach. Consumed by the
    // `SessionList` handler, gated on the connection the check names.
    let mut attach_check: Option<AttachCheck> = None;

    // The session the client has just asked to create and attach to, until the
    // server answers. See `reconcile_session_names`.
    let mut creating_session: Option<(ConnId, String)> = None;

    // Set when a foreground *local* session was deleted while the session
    // manager is open. It arms a one-shot check: when the LOCAL server's tree
    // reply comes back (gated on `src == Local`), the client exits iff no local
    // sessions remain — mirroring the manager-closed "last session closed ->
    // exit" behavior. Only a genuine deletion arms it, so merely opening or
    // refreshing the manager (including with a remote connected) never exits.
    let mut pending_manager_exit_check = false;

    // Track the current and previously-attached (server, session) for the
    // "last session" toggle (Alt-o). Seeded with the initial local session as
    // `(ConnId::Local, name)` when known; `previous` starts empty so the first
    // Alt-o before any switch is a no-op.
    let mut current_attached: Option<(ConnId, String)> = last_local_session
        .as_ref()
        .map(|name| (ConnId::Local, name.clone()));
    let mut previous_attached: Option<(ConnId, String)> = None;
    // The attachable sessions of each connection, from its latest tree.
    let mut live_sessions: HashMap<ConnId, Vec<String>> = HashMap::new();
    let mut move_follow = MoveFollow::default();

    // Views: virtual tabs whose cells alias real panes and are composited from
    // streamed `PaneContent` snapshots. Phase 2: the shared-view registry is
    // SERVER-OWNED; `views` is a per-terminal CACHE rebuilt from every `ViewList`
    // broadcast (see the `ViewList` arm), and all view-management actions send
    // intents to the local server rather than mutating this list.
    //
    // `active_view` is the cache index this terminal is DISPLAYING (None = the
    // normal server-driven frame is shown); `active_view_id` is the same view's
    // stable [`ViewId`], used to re-resolve `active_view` after a `ViewList`
    // rebuild shuffles indices and to detect a displayed view being deleted.
    let mut views: Vec<crate::client::view::ClientView> = Vec::new();
    let mut active_view: Option<usize> = None;
    let mut active_view_id: Option<ViewId> = None;
    // `input.mirror` is true exactly when this is `Some`. Only `arm_mirror`
    // and `end_mirror` write either, outside tests.
    let mut mirror_scope: Option<MirrorScope> = None;
    let mut mirror_seqs = MirrorSeqs::default();
    // The active tab of the current session on each connection, from its
    // latest pushed tree, sent as `SetMirror::expect_tab`. Only a connection
    // whose tree this client subscribes to has a value fresh enough to send.
    let mut tree_active_tab: HashMap<ConnId, u64> = HashMap::new();
    let mut copy_mode_wait: Option<CopyModeWait> = None;
    let mut next_ping_nonce: u64 = 0;
    // Seed the cache from the startup `ViewList` the server pushed on connect
    // (captured during the handshake). Nothing is displayed yet, so this only
    // populates the cache — enough for the switcher to list pre-existing shared
    // views immediately.
    // The registry as the server last sent it, unfiltered: the verifier reads
    // the cells `views` hides (`view_verify::is_shown`).
    let mut raw_view_infos: Vec<crate::protocol::ViewInfo> = Vec::new();
    let mut verifier = crate::client::view_verify::Verifier::default();
    // Each remote's `state_id`, from its latest `SessionTree`, for the cells
    // this client adds to a view (`view_add_cells`).
    let mut remote_state_ids: HashMap<String, String> = HashMap::new();
    if let Some(infos) = mgr.take_initial_view_infos() {
        views = infos
            .iter()
            .filter(|info| crate::client::view_verify::is_shown(info))
            .map(|info| crate::client::view::ClientView::from_info(info, None))
            .collect();
        raw_view_infos = infos;
    }
    // The startup `ViewList` was captured during the handshake and never
    // reaches the loop's `ViewList` arm, so the panels are fed from the seed.
    broadcast_views(&mut chrome, &views, active_view_id);
    verify_view_cells(mgr, &mut verifier, &raw_view_infos).await?;
    // A view this terminal created (via `w n` / `w a`→new) and should enter as
    // soon as the resulting `ViewList` carries it. Set from the `ViewCreated`
    // ack (creator-only), consumed by the `ViewList` sync.
    let mut pending_enter_view: Option<ViewId> = None;
    // Cells to add to a just-created view once its `ViewCreated` ack arrives (the
    // `w a`/compose → new-view path: create, then add, then enter).
    let mut pending_add_cells: Option<Vec<(ConnDescriptor, crate::protocol::PaneId)>> = None;
    // Pending "add focused pane to a view" flow (see the `w a` handler): we ask
    // the foreground server for its session tree, resolve the focused pane into
    // `pending_panes` when the tree arrives, and complete the add once the user
    // picks a target view in the picker overlay.
    let mut pending_view_add = false;
    let mut pending_lookup: Option<PendingCellLookup> = None;
    // Panes waiting to be added to a view once the user picks a target in the
    // picker. The `w a` path resolves exactly one (the focused pane, via a tree
    // round-trip); the session-manager "add to view" path fills it directly with
    // the marked/highlighted panes.
    let mut pending_panes: Vec<(ConnId, crate::protocol::PaneId)> = Vec::new();

    // Mouse drag state for coalescing drag events (~60fps throttle).
    // `drag_start` is in CONTENT coordinates -- everything the foreground
    // session is told about the mouse is.
    let mut drag_start: Option<(u16, u16)> = None;
    // Which region the in-flight button gesture was pressed in. `None` between
    // gestures; see [`MouseGrab`].
    let mut mouse_grab: Option<MouseGrab> = None;
    let mut resize_drag: Option<ResizeDrag> = None;
    // An in-progress drag-selection inside a VIEW cell: the cell's id and
    // connection, its source pane, and the press point in that pane's own
    // content coordinates. The cell is found again by id, because two cells can
    // show one pane. Kept separate from `drag_start` because a client displaying
    // a view is detached: the gesture is routed by pane identity, and it stays
    // bound to the cell it started in even as the pointer leaves that cell.
    let mut view_drag: Option<(protocol::CellId, ConnId, protocol::PaneId, u16, u16)> = None;
    let mut last_drag_send: Instant = Instant::now();
    /// Minimum interval between drag event sends (~16ms = ~60fps).
    const DRAG_THROTTLE: Duration = Duration::from_millis(16);

    // Tell the server the size of the area it composites: the terminal minus
    // any visible sidebars, not the terminal itself.
    let content = content_rect_now(&chrome)?;
    sync_content_rect(&mut renderer, &chrome, &content);
    log::debug!(
        "run_client_loop: sending initial resize {}x{} at ({},{})",
        content.width,
        content.height,
        content.x,
        content.y
    );
    mgr.send_foreground(ClientMessage::Resize {
        cols: content.width,
        rows: content.height,
    })
    .await?;

    // Whether a configured panel needs the server's session-tree push.
    // Recomputed by the config hot-reload arm, which can add or remove the
    // panel that wants it.
    let mut wants_session_tree = chrome.wants_session_tree();
    // Connections already told to push their tree. Reconciled against
    // `connected_ids` at the top of every loop pass rather than at each connect
    // site: remotes are dialled from five different places (startup
    // auto-connect, the session manager, a lazy view-cell connect, a background
    // dial completing, a foreground handoff), and a subscription missed at any
    // one of them is a panel that silently stops updating for that server.
    let mut tree_subscribed: std::collections::HashSet<ConnId> = std::collections::HashSet::new();
    // The same, for the agents panel's push. A second set rather than a second
    // meaning for the first: the two subscriptions are independent on the wire,
    // and a client may configure either panel without the other.
    let mut wants_agents = chrome.wants_agents();
    let mut wants_views = chrome.wants_views();
    let mut agents_subscribed: std::collections::HashSet<ConnId> = std::collections::HashSet::new();
    // The one connection subscribed to the quota push, and the target the
    // panels were last told.
    let mut quota_subscribed: Option<ConnId> = None;
    let mut quota_target: Option<(ConnId, bool)> = None;
    // Every subscribed connection's latest agent list, so the switcher opens
    // with the list already on screen when a panel keeps it subscribed.
    let mut agent_roster = crate::client::sidebar::agents::AgentRoster::new();
    agent_roster.set_pane_title(pane_title.clone());
    // Desktop notifications, fed by the same agent lists. While enabled they
    // keep the push subscribed on every connection, panel or no panel.
    let mut notifier =
        crate::client::notify::AgentNotifier::new(config.notifications.clone(), pane_title.clone());
    // The pane the foreground server's session tree last named as focused.
    // Only updated while something subscribes to the tree, and dropped by
    // `current_tree_focus` once it no longer describes the screen.
    let mut tree_focus: Option<(ConnId, crate::protocol::PaneId)> = None;

    // `Some` while the right button is down on something that got the press,
    // so its release is forwarded and a release with no such press is not. It
    // holds the press's `force_menu`, which the release repeats so that the
    // wire carries one value per gesture. The server decides a release by the
    // press it remembered, not by this flag.
    let mut right_down: Option<bool> = None;
    // A View cell's right press waiting for its server's `PaneRightUnclaimed`.
    let mut view_right: Option<ViewRightAsk> = None;
    // A View cell's right press that went to its server, so the release goes
    // to the same pane. Kept apart from `view_right`, which an answer or the
    // wait ends while the button can still be down.
    let mut view_right_down: Option<ViewRightAsk> = None;
    // Repaint the View on screen, if any. A failed repaint is logged: the
    // callers are notice changes, which must never end the client.
    macro_rules! repaint_active_view {
        () => {
            if let Some(av) = active_view {
                if let Err(e) = paint_view(
                    &mut renderer,
                    &chrome,
                    &views[av],
                    &input,
                    &whichkey,
                    &theme,
                    &compositor_theme,
                    &view_border_style,
                    &which_key_position,
                    viewport_top,
                    focused_pane_rect.as_ref(),
                ) {
                    log::warn!("view: repainting the View failed: {e}");
                }
            }
        };
    }
    // Repaint the sidebars, with what lies over them, after a pushed event
    // changed a panel. Over a live view `paint_view` ends with `chrome.paint`,
    // so it is the one that has to run.
    macro_rules! repaint_panels {
        () => {{
            if let Some(av) = active_view {
                paint_view(
                    &mut renderer,
                    &chrome,
                    &views[av],
                    &input,
                    &whichkey,
                    &theme,
                    &compositor_theme,
                    &view_border_style,
                    &which_key_position,
                    viewport_top,
                    focused_pane_rect.as_ref(),
                )?;
            } else {
                let (tc, tr) = renderer.size();
                chrome.paint(
                    &mut renderer,
                    tc,
                    tr,
                    &compositor_theme,
                    focused_pane_rect.as_ref(),
                )?;
                relay_overlays(
                    &mut renderer,
                    &input,
                    &whichkey,
                    &theme,
                    &which_key_position,
                    viewport_top,
                    focused_pane_rect.as_ref(),
                )?;
            }
            renderer.flush()?;
        }};
    }
    // The loop's side of a mode change the input handler made: tell the
    // server, scope Visual mode to the focused pane, and repaint. A macro for
    // the same reason as `apply_menu_outcome`: it reads a dozen of the loop's
    // locals.
    macro_rules! apply_mode_change {
        ($mode:expr) => {{
            let mode: Mode = $mode;
            log::debug!("input: ModeChanged to {:?}", mode);
            // A panel keeps the keyboard only in Normal
            // mode: the sidebar key gate also requires it.
            // Leaving Normal (a chord into Visual/Search,
            // the palette, the session manager) therefore
            // routes every key past the panel while
            // `chrome.focus` still names it -- which kept
            // painting a focused header for a panel that no
            // longer had the keyboard. Drop the focus so
            // the rule holds in every mode, not just the
            // one it was written for. `leave_sidebar`
            // mirrors `focused_panel` first, so returning
            // re-enters the same panel.
            if mode != Mode::Normal
                && matches!(
                    chrome.focus,
                    crate::client::chrome::ChromeFocus::Sidebar { .. }
                )
            {
                log::debug!("sidebar: releasing panel focus on mode change to {mode:?}");
                chrome.leave_sidebar();
                let (tc, tr) = renderer.size();
                // Reachable inside a view now, and there the
                // content rect is the view's composite: only
                // `paint_view` puts its cursor back.
                if let Some(av) = active_view {
                    paint_view(
                        &mut renderer,
                        &chrome,
                        &views[av],
                        &input,
                        &whichkey,
                        &theme,
                        &compositor_theme,
                        &view_border_style,
                        &which_key_position,
                        viewport_top,
                        focused_pane_rect.as_ref(),
                    )?;
                } else {
                    chrome.paint(
                        &mut renderer,
                        tc,
                        tr,
                        &compositor_theme,
                        focused_pane_rect.as_ref(),
                    )?;
                }
            }
            let mode_str = match mode {
                Mode::Normal => "NORMAL",
                Mode::Command => "COMMAND",
                Mode::Visual => "VISUAL",
                Mode::CommandPalette => "PALETTE",
                Mode::Search => "SEARCH",
                Mode::SessionManager => "SESSION_MANAGER",
            };
            mgr.send_foreground(ClientMessage::ModeChanged {
                mode: mode_str.to_string(),
            })
            .await?;
            // Reset scroll offset when returning to normal mode.
            if mode == Mode::Normal && (scroll_offset > 0 || is_scrolled) {
                log::debug!(
                    "input: resetting scroll on mode change, old offset={}",
                    scroll_offset
                );
                scroll_offset = 0;
                is_scrolled = false;
                mgr.send_foreground(ClientMessage::ScrollReset).await?;
            }
            // Returning to Normal: erase any lingering
            // search-match highlight / visual overlay
            // (mirrors SearchCancel). Not gated on
            // scroll/whichkey — Escape at the bottom sends no
            // ScrollReset, so nothing else would repaint the
            // highlights away.
            if mode == Mode::Normal {
                renderer.clear_overlay()?;
            }
            // When entering Visual mode, scope to the
            // focused pane's bounds instead of the full
            // terminal dimensions.
            if mode == Mode::Visual {
                // A VIEW is scoped to its FOCUSED CELL, from
                // the view's own geometry. `focused_pane_rect`
                // describes the server's foreground session,
                // and entering a view detaches -- so in a view
                // it is a stale rect from a layout that is not
                // on screen, which is what put the cursor in
                // the wrong cell at a nonsensical offset.
                let view_scope = active_view.and_then(|av| {
                    // The scope is content-relative, which is
                    // exactly what the renderer expects: it
                    // adds its own origin to `pane_offset_*`.
                    // Measuring against the raw terminal would
                    // offset the visual cursor by the sidebar
                    // width on top of that.
                    let (c, r) = crossterm::terminal::size().ok()?;
                    let content = chrome.content_rect(c, r);
                    crate::client::view::focused_cell_visual_scope(
                        &views[av],
                        crate::server::layout::Rect {
                            x: 0,
                            y: 0,
                            width: content.width,
                            height: content.height,
                        },
                        &view_border_style,
                    )
                });
                if let (Some((ox, oy, vc, vr, cc, cr)), Some(vs)) =
                    (view_scope, input.visual_state.as_mut())
                {
                    vs.pane_offset_x = ox;
                    vs.pane_offset_y = oy;
                    vs.visible_cols = vc as usize;
                    vs.visible_rows = vr as usize;
                    vs.cursor_col = cc as usize;
                    vs.cursor_row = cr as usize;
                    // Pin the scrollback extent to what the cell
                    // paints. The client has no line count for a
                    // cell's source pane (`RequestScrollbackInfo`
                    // is session-scoped, hence dead while
                    // detached), so leaving `total_lines` larger
                    // would let `k` scroll the copy view into
                    // coordinates the extraction cannot address.
                    // Visual mode in a view therefore covers the
                    // cell's VISIBLE content; the mouse wheel
                    // still pages the cell through its history.
                    vs.scroll_offset = 0;
                    vs.total_lines = vs.visible_rows;
                } else if let Some(ref mut vs) = input.visual_state {
                    if let Some(pr) = focused_pane_rect {
                        vs.visible_rows = pr.height as usize;
                        vs.visible_cols = pr.width as usize;
                        vs.pane_offset_x = pr.x;
                        vs.pane_offset_y = pr.y;
                        // Place cursor at the pane's actual
                        // cursor position (relative to pane).
                        vs.cursor_row = (last_cursor_y.saturating_sub(pr.y)) as usize;
                        vs.cursor_col = (last_cursor_x.saturating_sub(pr.x)) as usize;
                        // Clamp to pane bounds.
                        if vs.cursor_row >= vs.visible_rows {
                            vs.cursor_row = vs.visible_rows.saturating_sub(1);
                        }
                        if vs.cursor_col >= vs.visible_cols {
                            vs.cursor_col = vs.visible_cols.saturating_sub(1);
                        }
                    } else {
                        // Fallback: the server reported no
                        // focused pane, so scope the visual
                        // state to the CONTENT rect. Using
                        // the raw terminal here would let
                        // the selection-highlight loop walk
                        // into a sidebar's columns.
                        let content = content_rect_now(&chrome)?;
                        vs.visible_rows = content.height as usize;
                        vs.visible_cols = content.width as usize;
                        vs.cursor_row = vs.visible_rows.saturating_sub(1);
                    }
                    // total_lines is at least visible_rows
                    // (the front buffer is all we have).
                    if vs.total_lines < vs.visible_rows {
                        vs.total_lines = vs.visible_rows;
                    }
                }
                // Baseline the VisualScroll delta tracker to this
                // fresh state (scroll_offset 0 at the bottom) so the
                // first cursor move measures from the right origin.
                if let Some(ref vs) = input.visual_state {
                    last_visual_scroll = vs.scroll_offset;
                }
                // Request scrollback info to get accurate
                // total_lines -- session-scoped, so skipped in a
                // view (nothing is attached to answer it, and the
                // reply would un-pin the cell's total_lines).
                if active_view.is_none() {
                    mgr.send_foreground(ClientMessage::RequestScrollbackInfo)
                        .await?;
                }
            }
            // When entering Search mode, render the prompt.
            if mode == Mode::Search {
                if let Some(ref ss) = input.search_state {
                    let (c, r) = crossterm::terminal::size()?;
                    renderer.render_search_prompt(&ss.query_buffer, ss.phase, None, c, r)?;
                }
            }
            // Hide which-key when mode changes
            if whichkey.visible {
                whichkey.hide();
                renderer.clear_overlay()?;
            }
            // Returning to Normal from a visual/search
            // overlay: clear_overlay above hid the hardware
            // cursor. Restore it to the terminal's real
            // position (Escape at the bottom sends no
            // server frame that would otherwise bring it
            // back).
            if mode == Mode::Normal {
                renderer.restore_cursor(last_cursor_x, last_cursor_y, last_cursor_visible)?;
            }
            // A view has to repaint itself. In a normal tab
            // the `ModeChanged` above makes the server send a
            // frame carrying the new mode, and painting that
            // frame is what redraws the status bar and lays
            // the visual overlay back on top. A client in a
            // view is detached, so no such frame ever comes:
            // without this, entering Visual left the status
            // bar reading [NORMAL] and drew no copy cursor at
            // all.
            if let Some(av) = active_view {
                paint_view(
                    &mut renderer,
                    &chrome,
                    &views[av],
                    &input,
                    &whichkey,
                    &theme,
                    &compositor_theme,
                    &view_border_style,
                    &which_key_position,
                    viewport_top,
                    focused_pane_rect.as_ref(),
                )?;
            }
            renderer.flush()?;
        }};
    }
    // What a key or a click did to the open context menu: repaint, close, or
    // close and run the chosen row. A macro because it reads a dozen of this
    // loop's locals, which a function would take as a dozen parameters.
    macro_rules! apply_menu_outcome {
        ($outcome:expr) => {{
            use crate::client::context_menu::MenuOutcome;
            let outcome: MenuOutcome = $outcome;
            // Over a View only `paint_view` places the View's cursor;
            // `repaint_overlays` would restore the masked session's.
            macro_rules! repaint_menu {
                () => {
                    if active_view.is_some() {
                        repaint_active_view!();
                    } else {
                        repaint_overlays(
                            &mut renderer,
                            &input,
                            &whichkey,
                            &theme,
                            &which_key_position,
                            viewport_top,
                            focused_pane_rect.as_ref(),
                            (last_cursor_x, last_cursor_y, last_cursor_visible),
                        )?;
                    }
                };
            }
            let chosen = match outcome {
                MenuOutcome::Ignored => None,
                MenuOutcome::Refused(row) => {
                    let view = active_view.map(|av| &views[av]);
                    if let Some(text) = refused_row_notice(&input, mgr, view, row) {
                        show_view_notice(&mut input, view, text);
                        repaint_menu!();
                    }
                    None
                }
                MenuOutcome::Redraw => {
                    repaint_menu!();
                    None
                }
                MenuOutcome::Close | MenuOutcome::Run(_) => {
                    input.context_menu = None;
                    repaint_menu!();
                    match outcome {
                        MenuOutcome::Run(action) => Some(action),
                        _ => None,
                    }
                }
            };
            if let Some(crate::client::context_menu::MenuAction::ViewCell { view, cell, op }) =
                chosen
            {
                let on_screen = active_view.map(|av| &views[av]);
                if let Err(e) = run_view_cell_op(
                    mgr,
                    &mut input,
                    on_screen,
                    view,
                    cell,
                    op,
                    &mut pending_lookup,
                )
                .await
                {
                    log::warn!("view menu: {op:?} failed: {e:#}");
                }
                repaint_active_view!();
            } else if let Some(crate::client::context_menu::MenuAction::DisconnectRemote(name)) =
                &chosen
            {
                // A disconnect needs the drop cleanup's whole `DropCtx`, which
                // `run_menu_action` does not hold.
                match disconnect_remote_now(
                    name,
                    DropCtx {
                        mgr,
                        renderer: &mut renderer,
                        chrome: &mut chrome,
                        views: &mut views,
                        active_view: &mut active_view,
                        input: &mut input,
                        whichkey: &whichkey,
                        theme: &theme,
                        compositor_theme: &compositor_theme,
                        view_border_style: &view_border_style,
                        which_key_position: &which_key_position,
                        viewport_top,
                        focused_pane_rect: focused_pane_rect.as_ref(),
                        last_local_session: &last_local_session,
                        attach_check: &mut attach_check,
                        creating_session: &mut creating_session,
                        live_sessions: &mut live_sessions,
                        move_follow: &mut move_follow,
                        wants_session_tree,
                        wants_agents,
                    },
                )
                .await
                {
                    Ok(AfterDrop::ExitClient) => return Ok(()),
                    Ok(AfterDrop::Continue) => {}
                    Err(e) => log::warn!("context menu: the disconnect failed: {e:#}"),
                }
            } else if let Some(crate::client::context_menu::MenuAction::CopyMode { pane_id }) =
                chosen
            {
                next_ping_nonce += 1;
                let conn = mgr.foreground().clone();
                let wait = CopyModeWait {
                    conn: conn.clone(),
                    pane_id,
                    nonce: next_ping_nonce,
                    focused: false,
                };
                let sent = async {
                    mgr.send(
                        &conn,
                        ClientMessage::Command(crate::client::context_menu::on_pane(
                            pane_id,
                            RemuxCommand::EnterNormal,
                        )),
                    )
                    .await?;
                    mgr.send(&conn, ClientMessage::ListSessionTree).await?;
                    mgr.send(&conn, ClientMessage::Ping { nonce: wait.nonce })
                        .await
                }
                .await;
                match sent {
                    Ok(()) => copy_mode_wait = Some(wait),
                    Err(e) => log::warn!("context menu: copy mode not started: {e:#}"),
                }
            } else if let Some(action) = chosen {
                let ran = run_menu_action(
                    action,
                    &mut input,
                    &mut chrome,
                    mgr,
                    &mut renderer,
                    &compositor_theme,
                    focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                    &mut views,
                    &mut active_view,
                    &mut active_view_id,
                    &mut mouse_grab,
                    &mut last_local_session,
                    &mut current_attached,
                    &mut previous_attached,
                    &mut move_follow,
                    &mut attach_check,
                    &live_sessions,
                    ViewPaint {
                        whichkey: &whichkey,
                        theme: &theme,
                        border_style: &view_border_style,
                        which_key_position: &which_key_position,
                        viewport_top,
                    },
                )
                .await;
                // A menu stays open across a connection drop, so its action can
                // name a server that is gone. That must not end the client.
                if let Err(e) = ran {
                    log::warn!("context menu: the action failed: {e:#}");
                }
            }
        }};
    }
    // The borrows a sidebar change repaints through.
    macro_rules! sidebar_apply {
        () => {
            SidebarApply {
                renderer: &mut renderer,
                chrome: &mut chrome,
                mgr: &mut *mgr,
                views: &mut views,
                active_view,
                input: &input,
                whichkey: &mut whichkey,
                theme: &theme,
                compositor_theme: &compositor_theme,
                view_border_style: &view_border_style,
                which_key_position: &which_key_position,
                viewport_top,
                focused_pane_rect: focused_pane_rect.as_ref(),
                cursor: (last_cursor_x, last_cursor_y, last_cursor_visible),
            }
        };
    }

    loop {
        if mgr.take_modes_reassert() {
            reassert_input_modes("a remote connected");
        }
        // Lay the panels out and act on what they ask for, before anything can
        // block in the `select!` below. This is the pass on which a `files`
        // panel that has just been given a rect asks for its first listing.
        {
            let (tc, tr) = renderer.size();
            let requests = chrome.pump(tc, tr);
            for (si, pi, req) in requests {
                dispatch_plugin_request(
                    si,
                    pi,
                    req,
                    mgr,
                    &mut renderer,
                    &mut chrome,
                    &views,
                    &mut active_view,
                    &mut active_view_id,
                    &mut mouse_grab,
                    &mut last_local_session,
                    &mut current_attached,
                    &mut previous_attached,
                    &live_sessions,
                )
                .await;
            }
        }
        // Announce the popup interior the foreground server should size its
        // popup PTYs to. Done here, once per pass, because everything that
        // moves the box -- an attach or a server switch, a terminal or sidebar
        // resize, a config reload, a runtime popup resize -- ends its handling
        // and comes back to this point, and an unchanged box sends nothing.
        send_popup_size(mgr, &mut popup, &chrome, &renderer, &current_attached).await?;
        reconcile_push_subscription(
            wants_session_tree,
            &mut tree_subscribed,
            mgr,
            ClientMessage::SubscribeSessionTree,
            "the session tree",
        )
        .await;
        // The agents panel, an open agent switcher and desktop notifications
        // each need the push; the server keeps ONE flag per client, so the
        // client decides for all three.
        let agent_push_wanted =
            wants_agents || input.agent_switch.is_some() || notifier.config().enabled;
        reconcile_push_subscription(
            agent_push_wanted,
            &mut agents_subscribed,
            mgr,
            ClientMessage::SubscribeAgents,
            "the agent list",
        )
        .await;
        if !agent_push_wanted && !agents_subscribed.is_empty() {
            // The switcher closed, and neither a panel nor notifications want
            // the list. Unsubscribing here, never at the close itself, is what
            // keeps the others' subscription alive: this runs only when none of
            // them wants it.
            for id in &agents_subscribed {
                log::debug!("agents: unsubscribing from the agent list on {id:?}");
                if let Err(e) = mgr.send(id, ClientMessage::UnsubscribeAgents).await {
                    log::warn!("agents: UnsubscribeAgents to {id:?} failed: {e:#}");
                }
            }
            agents_subscribed.clear();
        }
        // The held lists are only current while subscribed, so a connection
        // that is not must not seed the next switcher with a stale list.
        agent_roster.retain(|id| agents_subscribed.contains(id));
        // A connection that stopped pushing is forgotten without an `exited`
        // for each of its agents, and its next list is a fresh baseline.
        notifier.retain(|id| agents_subscribed.contains(id));
        tree_focus = current_tree_focus(tree_focus, &tree_subscribed, |id| mgr.is_foreground(id));
        // In a view the focused cell is what the user is looking at, and it is
        // not the focused pane of any session, so the server's flag cannot
        // know about it.
        notifier.set_local_focus(match active_view {
            Some(av) => views
                .get(av)
                .and_then(|v| v.cells.get(v.focused))
                .map(|c| (c.conn.clone(), c.pane_id)),
            None => tree_focus.clone(),
        });
        if chrome.wants_quota() {
            let conn = active_view
                .and_then(|av| views.get(av))
                .and_then(|v| v.cells.get(v.focused))
                .map_or_else(|| mgr.foreground().clone(), |c| c.conn.clone());
            let connected = mgr.connected_ids().contains(&conn);
            let (tc, tr) = renderer.size();
            let wanted = (connected && chrome.quota_placed(tc, tr)).then(|| conn.clone());
            reconcile_quota_subscription(wanted, &mut quota_subscribed, mgr).await;
            let target = Some((conn.clone(), connected));
            if quota_target != target {
                quota_target = target;
                chrome.broadcast(&crate::client::sidebar::PluginEvent::QuotaTarget {
                    conn,
                    connected,
                });
            }
        }
        if chrome.take_redraw() {
            repaint_panels!();
        }
        if mirror_scope
            .as_ref()
            .is_some_and(|scope| !mirror_scope_valid(scope, active_view_id, mgr.foreground()))
        {
            end_mirror(
                "scope left",
                &mut input,
                &mut mirror_scope,
                &mut mirror_seqs,
                mgr,
            )
            .await;
        }
        if pending_lookup
            .as_ref()
            .is_some_and(|p| Some(p.view) != active_view_id)
        {
            pending_lookup = None;
        }
        if view_right
            .as_ref()
            .is_some_and(|a| Some(a.view) != active_view_id)
        {
            view_right = None;
        }
        if input
            .view_notice
            .as_ref()
            .is_some_and(|n| Some(n.view) != active_view_id)
        {
            input.view_notice = None;
        }
        for n in notifier.tick(std::time::Instant::now()) {
            crate::client::notify::deliver(&n, notifier.config());
        }
        let notify_wait = notifier
            .next_deadline()
            .map(|due| due.saturating_duration_since(std::time::Instant::now()));
        // How long until some VISIBLE panel wants ticking, computed fresh each
        // pass. `None` -- no sidebar, none visible, or no panel that polls --
        // disables the timer branch below entirely, so a client with no such
        // panel never wakes on a schedule at all.
        //
        // Recomputing per pass is only safe because a panel answers from a
        // stored anchor rather than with a fresh interval: this loop wakes on
        // every keystroke and every server frame, and a re-armed interval would
        // be pushed past its deadline for ever by a busy pane. See
        // `SidebarPlugin::poll_after`.
        let panel_poll = {
            let (tc, tr) = renderer.size();
            chrome.next_poll(tc, tr)
        };
        // A prompt, an overlay or a menu now owns the screen, or the content
        // beside the sidebar now belongs to another server than the one the
        // drag has been resizing.
        if let Some(drag) =
            resize_drag.take_if(|d| d.interrupted(&input, mgr.foreground(), active_view_id))
        {
            mouse_grab = None;
            finish_resize_drag(sidebar_apply!(), drag, "interrupted").await?;
        }
        let drag_wait = resize_drag
            .as_ref()
            .and_then(|d| d.gesture.deadline())
            .map(|due| due.saturating_duration_since(Instant::now()));
        let verify_wait = verifier
            .next_deadline()
            .map(|due| due.saturating_duration_since(Instant::now()));
        let notice_wait = input
            .view_notice
            .as_ref()
            .map(|n| n.until.saturating_duration_since(Instant::now()));
        let goto_wait = pending_lookup
            .as_ref()
            .map(|p| (p.asked + GOTO_TREE_WAIT).saturating_duration_since(Instant::now()));
        tokio::select! {
            // A "go to tab" whose cell's server sent no tree in time. A tree
            // that arrives later finds nothing waiting.
            _ = tokio::time::sleep(goto_wait.unwrap_or_default()), if goto_wait.is_some() => {
                if let Some(p) = pending_lookup.take() {
                    log::warn!("{}: dropped, no answer in time", p.purpose.tag());
                    let text = format!(
                        "{}: no answer from {}",
                        p.purpose.verb(),
                        crate::client::view::conn_label(&p.conn)
                    );
                    if show_view_notice(&mut input, active_view.map(|av| &views[av]), text) {
                        repaint_active_view!();
                    }
                }
            }
            // A View notice that has lived its time. It must go without
            // waiting for any other event to repaint the bar.
            _ = tokio::time::sleep(notice_wait.unwrap_or_default()), if notice_wait.is_some() => {
                input.view_notice = None;
                repaint_active_view!();
            }
            // A remote that has not answered a tree request in time. The pass
            // asks it again, or drops it so that it is redialled.
            _ = tokio::time::sleep(verify_wait.unwrap_or_default()), if verify_wait.is_some() => {
                verify_view_cells(mgr, &mut verifier, &raw_view_infos).await?;
            }
            // A sidebar panel's timer. Nothing to do here: the work is
            // `chrome.pump` at the top of the loop, which this wake-up exists to
            // reach. Requests it produces are dispatched there, and their
            // answers repaint through the ordinary server-message arms.
            _ = tokio::time::sleep(panel_poll.unwrap_or_default()), if panel_poll.is_some() => {}
            // The trailing `Resize` of a sidebar drag whose pointer stopped
            // inside an interval.
            _ = tokio::time::sleep(drag_wait.unwrap_or_default()), if drag_wait.is_some() => {
                if let Some(drag) = resize_drag.as_mut() {
                    tick_resize_drag(sidebar_apply!(), drag).await?;
                }
            }
            // A notification waiting out its settle window. The tick at the
            // top of the loop fires it.
            _ = tokio::time::sleep(notify_wait.unwrap_or_default()), if notify_wait.is_some() => {}
            // Keyboard events
            event = event_stream.next() => {
                match event {
                    Some(Ok(crossterm::event::Event::Key(key)))
                        if key.kind == KeyEventKind::Press =>
                    {
                        if copy_mode_wait.take().is_some() {
                            log::debug!("copy mode: a key arrived before the focus step landed; not entered");
                        }
                        // Any key ends a notice before it is handled, so a key
                        // that refuses again shows a fresh one. A key an open
                        // menu takes does not: the menu may have put it there.
                        if input.context_menu.is_none() && input.view_notice.take().is_some() {
                            repaint_active_view!();
                        }
                        // An open context menu is modal and owns every key. It
                        // sits ahead of the sidebar key gate below, which would
                        // otherwise hand j/k/Enter/Esc to a focused panel.
                        if let Some(menu) = input.context_menu.as_mut() {
                            let outcome = menu.key(key);
                            apply_menu_outcome!(outcome);
                            continue;
                        }
                        // A focused sidebar owns the keyboard, except for the
                        // prefix (which keeps command mode reachable), directional
                        // focus (handled by `intercept_focus` on the way out), the
                        // sidebar commands themselves (a swallowed `SidebarCycle`
                        // would be unreachable from the one place it is most
                        // useful) and Escape (which returns to the content area).
                        // This sits BEFORE `handle_key` because it inspects the
                        // raw key.
                        //
                        // The guard is deliberately narrow. An open overlay or a
                        // half-typed prefix chord owns the keyboard FIRST -- the
                        // prefix is let through, so without the mode check the
                        // NEXT key of `Prefix x m` would be eaten by the plugin
                        // and command mode would be unreachable from a panel.
                        //
                        // A live view deliberately does NOT bar this gate, and
                        // adding `active_view.is_none()` back would strand the
                        // keyboard: `handle_view_command` hands a panel the
                        // focus on a directional key at the view's edge, and a
                        // panel holding focus that no key can reach is the bug
                        // that entry exists to fix. `enter_view` still drops
                        // panel focus, so a view always OPENS on its cells --
                        // only a deliberate step puts the keyboard in a panel.
                        //
                        // A `debug_assert!` stood here forbidding panel focus
                        // with a view live, and NOTHING replaces it, because
                        // that state is now legal rather than merely unreached.
                        // What the assertion protected is asserted where the
                        // damage would be done instead: `handle_chrome_resize`
                        // still refuses to see a live view, because a resize
                        // there would move the content rect without
                        // re-subscribing the view's cells.
                        //
                        // Panels are laid out against the front buffer, so the
                        // sizes come from `Renderer::size` -- see
                        // `Chrome::pointer_target` for the SIGWINCH window a
                        // fresh `terminal::size()` reopens.
                        if input.mode == Mode::Normal && !input.has_overlay() {
                            let (tc, tr) = renderer.size();
                            match chrome.focused_panel(tc, tr) {
                                Some((sidebar, panel)) => {
                                    if key.code == crossterm::event::KeyCode::Esc {
                                        chrome.leave_sidebar();
                                        // A view composites the content rect
                                        // itself, and only `paint_view` puts its
                                        // cursor back; `chrome.paint` would
                                        // leave it wherever the panel left it.
                                        if let Some(av) = active_view {
                                            paint_view(
                                                &mut renderer,
                                                &chrome,
                                                &views[av],
                                                &input,
                                                &whichkey,
                                                &theme,
                                                &compositor_theme,
                                                &view_border_style,
                                                &which_key_position,
                                                viewport_top,
                                                focused_pane_rect.as_ref(),
                                            )?;
                                        } else {
                                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref())?;
                                        }
                                        renderer.flush()?;
                                        continue;
                                    }
                                    let passes_through = input.is_prefix_key(&key)
                                        || input.resolves_to_pane_focus(&key)
                                        || input.resolves_to_resize(&key)
                                        || input.resolves_to_sidebar_action(&key);
                                    if !passes_through {
                                        let plugin_action = chrome.sidebars[sidebar].panels[panel]
                                            .plugin
                                            .on_key(key);
                                        use crate::client::sidebar::PluginAction;
                                        let plugin_action = match plugin_action {
                                            PluginAction::OpenMenu { mut items, row, confirm } => {
                                                use crate::client::context_menu::ContextMenu;
                                                let anchor = chrome
                                                    .panel_rects(tc, tr)
                                                    .into_iter()
                                                    .find(|(a, b, _)| *a == sidebar && *b == panel)
                                                    .map_or((0, 0), |(_, _, r)| (r.x + 1, r.y + row + 1));
                                                input.context_menu = match (confirm, items.pop()) {
                                                    (true, Some(item)) => ContextMenu::open_confirm(item, anchor, (tc, tr)),
                                                    (false, Some(last)) => {
                                                        items.push(last);
                                                        ContextMenu::open(items, anchor, (tc, tr))
                                                    }
                                                    (_, None) => None,
                                                };
                                                repaint_overlays(
                                                    &mut renderer,
                                                    &input,
                                                    &whichkey,
                                                    &theme,
                                                    &which_key_position,
                                                    viewport_top,
                                                    focused_pane_rect.as_ref(),
                                                    (last_cursor_x, last_cursor_y, last_cursor_visible),
                                                )?;
                                                continue;
                                            }
                                            PluginAction::RunMenuAction(action) => {
                                                apply_menu_outcome!(crate::client::context_menu::MenuOutcome::Run(action));
                                                continue;
                                            }
                                            other => other,
                                        };
                                        handle_plugin_action(
                                            plugin_action,
                                            &mut chrome,
                                            mgr,
                                            &mut renderer,
                                            &compositor_theme,
                                            focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                                            &mut views,
                                            &mut active_view,
                                            &mut active_view_id,
                                            &mut mouse_grab,
                                            &mut last_local_session,
                                            &mut current_attached,
                                            &mut previous_attached,
                                            &mut attach_check,
                                            &input,
                                            ViewPaint {
                                                whichkey: &whichkey,
                                                theme: &theme,
                                                border_style: &view_border_style,
                                                which_key_position: &which_key_position,
                                                viewport_top,
                                            },
                                        )
                                        .await?;
                                        continue;
                                    }
                                }
                                // Focus is plain indices, so a resize that
                                // force-hid the sidebar can strand it on a panel
                                // that is no longer laid out. Release it rather
                                // than swallowing keys into something invisible.
                                None => chrome.leave_sidebar(),
                            }
                        }
                        let was_renaming = input.rename_overlay.is_some();
                        let was_in_palette = input.command_palette.is_some();
                        // Inside a view, arrow/nav keys must be encoded with the
                        // FOCUSED cell's DECCKM (application-cursor-keys) state, not
                        // the foreground session's -- so arrows/Home/End work inside
                        // a mirrored interactive app. Override the field just around
                        // `handle_key` (which does the encoding), then restore the
                        // foreground value so leaving the view is unaffected.
                        let saved_ack = input.application_cursor_keys;
                        if let Some(av) = active_view {
                            let v = &views[av];
                            if let Some(ack) = v
                                .cells
                                .get(v.focused)
                                .and_then(|c| c.snapshot.as_ref())
                                .map(|s| s.application_cursor_keys)
                            {
                                input.application_cursor_keys = ack;
                            }
                        }
                        let action = input.handle_key(key);
                        input.application_cursor_keys = saved_ack;

                        // If rename popup was dismissed, clear overlay
                        if was_renaming && input.rename_overlay.is_none() && !matches!(action, InputAction::RenameUpdate(_)) {
                            renderer.clear_overlay()?;
                            renderer.flush()?;
                            // The popup told the server COMMAND when it opened, and
                            // several confirms (a new or renamed View, a context-menu
                            // rename) send no mode of their own. A View hides the
                            // server's bar, so a missed reset shows only when the
                            // View is left. A context-menu rename runs here too, and a
                            // failed send from one must not quit the client.
                            if let Err(e) = mgr
                                .send_foreground(ClientMessage::ModeChanged {
                                    mode: input.mode.wire_name().to_string(),
                                })
                                .await
                            {
                                log::warn!("rename prompt: mode reset failed: {e}");
                            }
                        }
                        // If the palette was dismissed by this key, tear its
                        // overlay down here -- once, for EVERY action arm.
                        // Confirming a palette entry runs the same action chain
                        // a keybinding does, so Enter can now land on any arm
                        // (a rename prompt, the pane picker, the switcher);
                        // clearing per-arm would leave the palette painted over
                        // whichever arm was forgotten.
                        if was_in_palette && input.command_palette.is_none() {
                            renderer.clear_command_palette_overlay()?;
                            renderer.flush()?;
                            // The palette told the server PALETTE when it opened.
                            // `CommandPaletteClose` sends the mode it leaves to, but
                            // a client-only action picked with Enter (`ViewClose`,
                            // `ViewLayoutNext`, ...) sends none.
                            if !matches!(action, InputAction::CommandPaletteClose) {
                                if let Err(e) = mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: input.mode.wire_name().to_string(),
                                    })
                                    .await
                                {
                                    log::warn!("command palette: mode reset failed: {e}");
                                }
                            }
                        }
                        match action {
                            InputAction::SendToPty(data) => {
                                log::debug!("input: SendToPty {} bytes", data.len());
                                if let Some(av) = active_view {
                                    // In view mode, route keystrokes to the focused
                                    // cell's pane by identity (independent of the
                                    // server's foreground focus) -- see
                                    // `send_to_focused_cell` for which cells accept
                                    // input and why a failed send is swallowed.
                                    let changed = if mirrors_view(mirror_scope.as_ref(), active_view_id) {
                                        send_to_view_cells(mgr, &mut views[av], &data, false, "key").await
                                    } else {
                                        send_to_focused_cell(mgr, &mut views[av], data, "key").await
                                    };
                                    if changed {
                                        paint_view(
                                            &mut renderer,
                                            &chrome,
                                            &views[av],
                                            &input,
                                            &whichkey,
                                            &theme,
                                            &compositor_theme,
                                            &view_border_style,
                                            &which_key_position,
                                            viewport_top,
                                            focused_pane_rect.as_ref(),
                                        )?;
                                    }
                                } else {
                                    // Reset scroll when user types (sends PTY input)
                                    if is_scrolled {
                                        scroll_offset = 0;
                                        is_scrolled = false;
                                        mgr.send_foreground(ClientMessage::ScrollReset).await?;
                                    }
                                    mgr.send_foreground(ClientMessage::Input { data }).await?;
                                }
                            }
                            InputAction::Execute(mut cmd) => {
                                log::debug!("input: Execute cmd={:?}", cmd);
                                // Border style is a display preference honored by
                                // BOTH renderers: flip the client-local view style
                                // here -- before the view interception, so the
                                // repaint below already uses it -- whether a view
                                // or a normal tab is on screen. Doing it in one
                                // place per action arm is what stops the two from
                                // drifting apart.
                                if matches!(cmd, RemuxCommand::ToggleStyle) {
                                    view_border_style = toggled_border_style(&view_border_style);
                                    // The sidebars are framed in the same style
                                    // as the panes, so one keystroke reframes
                                    // both. The repaint below then draws it.
                                    chrome.set_border_style(view_border_style.clone());
                                }
                                // (The palette overlay was already torn down
                                // above, before this arm and so before the view
                                // interception -- a command run from `:` while
                                // in a view is consumed by the interception and
                                // would otherwise leave the palette painted.)
                                // While a view is active, structural pane/tab
                                // commands are intercepted client-side (focus
                                // move, layout cycle, eject cell, or no-op) and
                                // NEVER forwarded to the (masked) foreground
                                // server -- forwarding e.g. PaneClose there would
                                // crash the client. `SessionDetach` is the one
                                // command allowed to fall through (to exit).
                                if let Some(av) = active_view {
                                    if handle_view_command(
                                        &cmd,
                                        mgr,
                                        &mut views,
                                        av,
                                        &mut renderer,
                                        &mut chrome,
                                        &mut input,
                                        mirror_scope.as_ref(),
                                        &mut whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        &config.appearance.status_bar_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )
                                    .await?
                                    {
                                        continue;
                                    }
                                }
                                // Hide which-key popup when executing a command
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                renderer.flush()?;
                                if matches!(cmd, RemuxCommand::SessionDetach) {
                                    return Ok(());
                                }
                                // Directional focus: a sidebar on that edge takes
                                // it instead of the server. `intercept_focus`
                                // returns false whenever there is nothing to enter,
                                // so with no sidebar configured this is a no-op and
                                // the command forwards exactly as before.
                                if let Some(dir) = focus_direction_of(&cmd) {
                                    let (tc, tr) = renderer.size();
                                    if crate::client::chrome::intercept_focus(
                                        &mut chrome,
                                        dir,
                                        // The popup layer owns the rect while it
                                        // is up, and it is not a pane's edge.
                                        focused_pane_rect.as_ref().filter(|_| renderer.popup_rect().is_none()),
                                        renderer.server_frame(),
                                        tc,
                                        tr,
                                        &config.appearance.status_bar_position,
                                    ) {
                                        chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                        renderer.flush()?;
                                        continue;
                                    }
                                }
                                // While the popup is up and the keyboard is in
                                // the content, `Resize*` resizes the popup, on
                                // the client; it never reaches the server.
                                if intercept_popup_resize(&cmd, &mut popup, &chrome, &renderer, &current_attached) {
                                    continue;
                                }
                                // A focused sidebar re-targets `Resize*` at
                                // itself: its own size across the edge, its
                                // focused panel's weight along it. With focus on
                                // the content this is a no-op and the command
                                // reaches the server exactly as before.
                                if handle_chrome_resize(
                                    &cmd,
                                    &mut chrome,
                                    active_view,
                                    focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                                    mgr,
                                    &mut renderer,
                                    &compositor_theme,
                                )
                                .await?
                                {
                                    continue;
                                }
                                let redraw = redraws_after(&cmd);
                                // Handle SendKey: forward raw bytes to PTY.
                                if let RemuxCommand::SendKey(ref bytes) = cmd {
                                    mgr.send_foreground(ClientMessage::Input { data: bytes.clone() }).await?;
                                } else if !prepare_popup_toggle(&mut cmd, mgr, &mut popup, &chrome, &renderer, &current_attached, active_view.is_some()).await? {
                                    mgr.send_foreground(ClientMessage::Command(cmd)).await?;
                                }
                                if redraw {
                                    redraw_screen(
                                        &mut renderer,
                                        &input,
                                        &mut whichkey,
                                        &theme,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                        (last_cursor_x, last_cursor_y, last_cursor_visible),
                                    )?;
                                }
                                // Notify server of current mode if it changed.
                                let mode_str = match input.mode {
                                    Mode::Normal => "NORMAL",
                                    Mode::Command => "COMMAND",
                                    Mode::Visual => "VISUAL",
                                    Mode::CommandPalette => "PALETTE",
                                    Mode::Search => "SEARCH",
                                    Mode::SessionManager => "SESSION_MANAGER",
                                };
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: mode_str.to_string(),
                                    })
                                    .await?;
                                // A palette command may have just entered Visual mode
                                // (e.g. `:visual`). Baseline the delta tracker to the
                                // fresh state so a stale value from a prior visual
                                // session can't produce a bogus first-move scroll.
                                if input.mode == Mode::Visual {
                                    if let Some(ref vs) = input.visual_state {
                                        last_visual_scroll = vs.scroll_offset;
                                    }
                                }
                            }
                            InputAction::ExecuteOn { conn, command } => {
                                log::debug!("input: ExecuteOn conn={conn:?} cmd={command:?}");
                                mgr.send(&conn, ClientMessage::Command(command)).await?;
                                mgr.send(&conn, ClientMessage::ListSessionTree).await?;
                            }
                            InputAction::ExecuteChain(cmds) => {
                                log::debug!("input: ExecuteChain count={} cmds={:?}", cmds.len(), cmds);
                                // Hide which-key popup when executing commands
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                    renderer.flush()?;
                                }
                                for mut cmd in cmds {
                                    if matches!(cmd, RemuxCommand::SessionDetach) {
                                        return Ok(());
                                    }
                                    // See the `Execute` arm: keep the client-local
                                    // view border style in step with the server's.
                                    // `Prefix g` arrives here (a chain of
                                    // `ToggleStyle` + `EnterNormal`).
                                    if matches!(cmd, RemuxCommand::ToggleStyle) {
                                        view_border_style =
                                            toggled_border_style(&view_border_style);
                                        chrome.set_border_style(view_border_style.clone());
                                    }
                                    // While a view is active, intercept structural
                                    // commands client-side (focus / layout / eject
                                    // / no-op); nothing structural is forwarded to
                                    // the masked foreground server. See the
                                    // single-command `Execute` path above.
                                    if let Some(av) = active_view {
                                        if handle_view_command(
                                            &cmd,
                                            mgr,
                                            &mut views,
                                            av,
                                            &mut renderer,
                                            &mut chrome,
                                            &mut input,
                                            mirror_scope.as_ref(),
                                            &mut whichkey,
                                            &theme,
                                            &compositor_theme,
                                            &view_border_style,
                                            &which_key_position,
                                            &config.appearance.status_bar_position,
                                            viewport_top,
                                            focused_pane_rect.as_ref(),
                                        )
                                        .await?
                                        {
                                            continue;
                                        }
                                    }
                                    // Directional focus is intercepted here too:
                                    // the default `Prefix h` is a CHAIN
                                    // (`PaneFocusLeft; EnterNormal`), not a single
                                    // `Execute`. `continue` skips only this command,
                                    // so `EnterNormal` still runs.
                                    if let Some(dir) = focus_direction_of(&cmd) {
                                        let (tc, tr) = renderer.size();
                                        if crate::client::chrome::intercept_focus(
                                            &mut chrome,
                                            dir,
                                            focused_pane_rect.as_ref().filter(|_| renderer.popup_rect().is_none()),
                                            renderer.server_frame(),
                                            tc,
                                            tr,
                                            &config.appearance.status_bar_position,
                                        ) {
                                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                            renderer.flush()?;
                                            continue;
                                        }
                                    }
                                    // Resizes the popup instead, exactly as in the
                                    // single-command arm.
                                    if intercept_popup_resize(&cmd, &mut popup, &chrome, &renderer, &current_attached) {
                                        continue;
                                    }
                                    // Re-targeted at the sidebar exactly as in
                                    // the single-command arm; `continue` skips
                                    // only this command, so the rest of the
                                    // chain still runs.
                                    if handle_chrome_resize(
                                        &cmd,
                                        &mut chrome,
                                        active_view,
                                        focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                                        mgr,
                                        &mut renderer,
                                        &compositor_theme,
                                    )
                                    .await?
                                    {
                                        continue;
                                    }
                                    let redraw = redraws_after(&cmd);
                                    if let RemuxCommand::SendKey(ref bytes) = cmd {
                                        mgr.send_foreground(ClientMessage::Input { data: bytes.clone() }).await?;
                                    } else if !prepare_popup_toggle(&mut cmd, mgr, &mut popup, &chrome, &renderer, &current_attached, active_view.is_some()).await? {
                                        mgr.send_foreground(ClientMessage::Command(cmd)).await?;
                                    }
                                    if redraw {
                                        redraw_screen(
                                            &mut renderer,
                                            &input,
                                            &mut whichkey,
                                            &theme,
                                            &which_key_position,
                                            viewport_top,
                                            focused_pane_rect.as_ref(),
                                            (last_cursor_x, last_cursor_y, last_cursor_visible),
                                        )?;
                                    }
                                }
                                // Notify server of current mode.
                                let mode_str = match input.mode {
                                    Mode::Normal => "NORMAL",
                                    Mode::Command => "COMMAND",
                                    Mode::Visual => "VISUAL",
                                    Mode::CommandPalette => "PALETTE",
                                    Mode::Search => "SEARCH",
                                    Mode::SessionManager => "SESSION_MANAGER",
                                };
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: mode_str.to_string(),
                                    })
                                    .await?;
                                // A chained command may have just entered Visual mode.
                                // Baseline the delta tracker to the fresh state (see the
                                // Execute arm above).
                                if input.mode == Mode::Visual {
                                    if let Some(ref vs) = input.visual_state {
                                        last_visual_scroll = vs.scroll_offset;
                                    }
                                }
                            }
                            InputAction::ModeChanged(mode) => {
                                apply_mode_change!(mode);
                            }
                            InputAction::ActivateRenameOverlay => {
                                // Hide which-key when rename overlay activates
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Show the rename popup with empty text
                                let target_str = match input.rename_overlay.as_ref().map(|o| &o.target) {
                                    Some(RenameTarget::Tab) => "Tab",
                                    Some(RenameTarget::Pane) => "Pane",
                                    Some(RenameTarget::Session) => "Session",
                                    Some(RenameTarget::Folder) => "Folder",
                                    Some(RenameTarget::NewSession) => "New Session",
                                    Some(RenameTarget::NewView) => "New View",
                                    Some(RenameTarget::ViewRename) => "Rename View",
                                    None => "Pane",
                                };
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.render_rename_popup("", target_str, c, r)?;
                                renderer.flush()?;
                                // Notify server we're in a rename state
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "COMMAND".to_string(),
                                    })
                                    .await?;
                            }
                            InputAction::ShowWhichKey {
                                label,
                                entries,
                                shortcuts,
                            } => {
                                whichkey.show(label, entries, shortcuts);
                                renderer.clear_overlay()?;
                                let (c, r) = renderer.size();
                                let commands = whichkey.render(c, r, &theme, which_key_position.clone());
                                renderer.render_whichkey_overlay(&commands)?;
                                renderer.flush()?;
                            }
                            InputAction::ExecuteAndShowWhichKey {
                                mut command,
                                label,
                                entries,
                                shortcuts,
                            } => {
                                log::debug!("input: ExecuteAndShowWhichKey cmd={:?}", command);
                                let redraw = redraws_after(&command);
                                // Sticky-group leaves (e.g. the `p R h/j/k/l`
                                // resize group) arrive here, NOT via `Execute`.
                                // While a view is active they must be intercepted
                                // client-side just like `Execute`/`ExecuteChain`
                                // -- otherwise a resize would be forwarded to the
                                // masked foreground server (resizing the wrong
                                // panes) instead of the view's cells.
                                // See the `Execute` arm: keep the client-local view
                                // border style in step with the server's.
                                if matches!(command, RemuxCommand::ToggleStyle) {
                                    view_border_style = toggled_border_style(&view_border_style);
                                    chrome.set_border_style(view_border_style.clone());
                                }
                                let mut consumed = false;
                                if let Some(av) = active_view {
                                    consumed = handle_view_command(
                                        &command,
                                        mgr,
                                        &mut views,
                                        av,
                                        &mut renderer,
                                        &mut chrome,
                                        &mut input,
                                        mirror_scope.as_ref(),
                                        &mut whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        &config.appearance.status_bar_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )
                                    .await?;
                                }
                                if !consumed {
                                    // Task 7's invariant is unqualified:
                                    // nothing inside a focused sidebar reaches
                                    // the server. Sticky-group leaves arrive
                                    // here and NOT at `Execute`, and a config
                                    // can put a `PaneFocus*` in a sticky group
                                    // -- a built-in group stays sticky when a
                                    // user adds leaves to it (see `merge_maps`)
                                    // -- so without this the invariant has a
                                    // config-shaped hole in it.
                                    if let Some(dir) = focus_direction_of(&command) {
                                        let (tc, tr) = renderer.size();
                                        if crate::client::chrome::intercept_focus(
                                            &mut chrome,
                                            dir,
                                            focused_pane_rect.as_ref().filter(|_| renderer.popup_rect().is_none()),
                                            renderer.server_frame(),
                                            tc,
                                            tr,
                                            &config.appearance.status_bar_position,
                                        ) {
                                            chrome.paint(
                                                &mut renderer,
                                                tc,
                                                tr,
                                                &compositor_theme,
                                                focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                                            )?;
                                            consumed = true;
                                        }
                                    }
                                }
                                if !consumed {
                                    // The popup resizes first, exactly as in
                                    // the `Execute` arm.
                                    consumed = intercept_popup_resize(&command, &mut popup, &chrome, &renderer, &current_attached);
                                }
                                if !consumed {
                                    // A focused sidebar re-targets `Resize*` at
                                    // itself. This arm is where the DEFAULT
                                    // resize keys land -- `p R h/j/k/l` is a
                                    // sticky group, so its leaves never reach
                                    // `Execute` -- which makes it the primary
                                    // path for the sidebar resize, not an
                                    // afterthought of it.
                                    consumed = handle_chrome_resize(
                                        &command,
                                        &mut chrome,
                                        active_view,
                                        focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                                        mgr,
                                        &mut renderer,
                                        &compositor_theme,
                                    )
                                    .await?;
                                }
                                if !consumed {
                                    // Not in a view: send to the foreground server.
                                    // These are never SessionDetach/SendKey and the
                                    // mode stays Command, so no ModeChanged is needed.
                                    if !prepare_popup_toggle(&mut command, mgr, &mut popup, &chrome, &renderer, &current_attached, active_view.is_some()).await? {
                                        mgr.send_foreground(ClientMessage::Command(command)).await?;
                                    }
                                }
                                // The `clear_overlay` below already replays the
                                // front buffer, which is the rest of what
                                // `redraw_screen` does; it is not called here
                                // because it closes the which-key popup.
                                if redraw {
                                    crate::client::terminal::enable_terminal_modes()?;
                                }
                                // Keep the which-key popup open so the user can
                                // keep resizing (re-shown over the repainted view
                                // when a view consumed the command).
                                whichkey.show(label, entries, shortcuts);
                                renderer.clear_overlay()?;
                                let (c, r) = renderer.size();
                                let commands = whichkey.render(c, r, &theme, which_key_position.clone());
                                renderer.render_whichkey_overlay(&commands)?;
                                renderer.flush()?;
                            }
                            InputAction::HideWhichKey => {
                                whichkey.hide();
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                            }
                            InputAction::EditInEditor => {
                                log::debug!("input: EditInEditor requested");
                                input.pending_editor_open = true;
                                mgr.send_foreground(ClientMessage::RequestScrollback).await?;
                            }
                            InputAction::RenameUpdate(ref text) => {
                                // Re-render the rename popup with updated text.
                                let target = input.rename_overlay.as_ref()
                                    .map(|o| o.target.clone())
                                    .unwrap_or(RenameTarget::Pane);
                                let target_str = match &target {
                                    RenameTarget::Tab => "Tab",
                                    RenameTarget::Pane => "Pane",
                                    RenameTarget::Session => "Session",
                                    RenameTarget::Folder => "Folder",
                                    RenameTarget::NewSession => "New Session",
                                    RenameTarget::NewView => "New View",
                                    RenameTarget::ViewRename => "Rename View",
                                };
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.render_rename_popup(text, target_str, c, r)?;
                                renderer.flush()?;
                                // Don't send intermediate updates to server -
                                // only the final rename command is sent on Enter.
                            }
                            InputAction::YankToClipboard(_) => {
                                log::debug!("input: YankToClipboard");
                                // Extract selected text from the front buffer
                                // using the visual state.
                                if let Some(ref vs) = input.visual_state {
                                    let text = renderer.extract_text(vs);
                                    if !text.is_empty() {
                                        if let Err(e) = copy_to_clipboard(&text) {
                                            log::error!("Failed to copy to clipboard: {}", e);
                                        }
                                    }
                                }
                                // Exit visual mode after yanking.
                                if let Some(vs) = input.visual_state.as_mut() {
                                    vs.reset();
                                }
                                input.visual_state = None;
                                // Clear any search state carried in from a
                                // search-to-visual transition so its match
                                // highlights / search status bar don't linger
                                // in Normal mode (mirrors the Escape path).
                                input.search_state = None;
                                input.mode = Mode::Normal;
                                if scroll_offset > 0 || is_scrolled {
                                    scroll_offset = 0;
                                    is_scrolled = false;
                                    mgr.send_foreground(ClientMessage::ScrollReset).await?;
                                }
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "NORMAL".to_string(),
                                    })
                                    .await?;
                                // Re-render to clear selection highlighting.
                                renderer.clear_overlay()?;
                                // clear_overlay hides the hardware cursor; no
                                // server frame necessarily follows the yank, so
                                // put the real cursor back at its last position.
                                renderer.restore_cursor(last_cursor_x, last_cursor_y, last_cursor_visible)?;
                                renderer.flush()?;
                            }
                            InputAction::VisualScroll { .. } => {
                                // Send scroll delta to server so compositor renders scrollback.
                                if let Some(ref vs) = input.visual_state {
                                    // Delta is the CHANGE in vs.scroll_offset (its own
                                    // lines-from-bottom units), measured against the
                                    // baseline set when the visual view last moved.
                                    // vs.scroll_offset increasing = scrolling up/back,
                                    // which matches ScrollDelta's positive = up/back.
                                    // An in-view cursor move leaves vs.scroll_offset
                                    // unchanged, so delta == 0 and nothing is sent.
                                    let delta = vs.scroll_offset as i32 - last_visual_scroll as i32;
                                    log::debug!("input: VisualScroll offset={} last={} delta={}", vs.scroll_offset, last_visual_scroll, delta);
                                    last_visual_scroll = vs.scroll_offset;
                                    if delta != 0 {
                                        mgr.send_foreground(ClientMessage::ScrollDelta { delta }).await?;
                                    }
                                }
                                // Always repaint the visual overlay so an in-view
                                // cursor/selection move (offset unchanged) shows up
                                // immediately. When the offset changed, the server
                                // frame triggered by the ScrollDelta above also
                                // repaints the overlay — this extra paint is harmless.
                                if let Some(ref vs) = input.visual_state {
                                    renderer.render_visual_overlay(vs)?;
                                    // The overlay repaints the pane from the front
                                    // buffer, which does not contain the search-match
                                    // highlights (they are drawn on top). Redraw them
                                    // so they survive an in-view cursor move.
                                    if let Some(ref ss) = input.search_state {
                                        paint_search_overlay(
                                            &renderer,
                                            ss,
                                            viewport_top,
                                            focused_pane_rect.as_ref(),
                                            &theme,
                                        )?;
                                    }
                                    renderer.flush()?;
                                }
                            }
                            InputAction::VisualMatchNav => {
                                // handle_visual_key already advanced the visual
                                // state's current_match. Move the cursor to that
                                // match and, if it is off-screen, scroll to it using
                                // a viewport_top-based delta (mirroring the search
                                // flow) rather than the VisualScroll delta path.
                                let pane_h = focused_pane_rect
                                    .map(|pr| pr.height as usize)
                                    .unwrap_or(24);
                                let target = input.visual_state.as_ref().and_then(|vs| {
                                    vs.search_matches.get(vs.current_match).copied()
                                });
                                if let Some((match_line, match_col)) = target {
                                    // Keep the search highlight's current match in
                                    // sync with the visual cursor.
                                    if let Some(ref mut ss) = input.search_state {
                                        let cur = input
                                            .visual_state
                                            .as_ref()
                                            .map(|vs| vs.current_match)
                                            .unwrap_or(0);
                                        ss.current_match =
                                            cur.min(ss.matches.len().saturating_sub(1));
                                        mgr.send_foreground(ClientMessage::SearchInfo {
                                            current: ss.current_match,
                                            total: ss.matches.len(),
                                        })
                                        .await?;
                                    }
                                    // scroll_offset holds viewport_top (absolute
                                    // scrollback line index of the first visible line).
                                    let visible_top = scroll_offset;
                                    let visible_bottom = scroll_offset + pane_h;
                                    let mut sent_scroll = false;
                                    if match_line < visible_top || match_line >= visible_bottom {
                                        let target_vt = match_line.saturating_sub(pane_h / 2);
                                        let delta = scroll_offset as i32 - target_vt as i32;
                                        scroll_offset = target_vt;
                                        // Entered only when the match is OUTSIDE the
                                        // visible window, so we are scrolling away
                                        // from the tail. Not `target_vt > 0`: a match
                                        // near the top of history centers at
                                        // viewport_top 0, which is maximum scroll, not
                                        // the live tail (see `is_scrolled`'s comment).
                                        is_scrolled = true;
                                        if delta != 0 {
                                            mgr.send_foreground(ClientMessage::ScrollDelta { delta })
                                                .await?;
                                            sent_scroll = true;
                                        }
                                    }
                                    // Cursor is pane-relative: row = line - viewport_top.
                                    if let Some(vs) = input.visual_state.as_mut() {
                                        vs.cursor_row = match_line
                                            .saturating_sub(scroll_offset)
                                            .min(vs.visible_rows.saturating_sub(1));
                                        vs.cursor_col =
                                            match_col.min(vs.visible_cols.saturating_sub(1));
                                    }
                                    // Repaint now for the on-screen case. When a
                                    // ScrollDelta was sent, the resulting server frame
                                    // repaints the overlay at the new position (and the
                                    // front buffer will then hold the scrolled content).
                                    if !sent_scroll {
                                        if let Some(ref vs) = input.visual_state {
                                            renderer.render_visual_overlay(vs)?;
                                            // Redraw the match highlights on top of the
                                            // pane repaint (see the VisualScroll arm).
                                            if let Some(ref ss) = input.search_state {
                                                paint_search_overlay(
                                                    &renderer,
                                                    ss,
                                                    viewport_top,
                                                    focused_pane_rect.as_ref(),
                                                    &theme,
                                                )?;
                                            }
                                            renderer.flush()?;
                                        }
                                    }
                                }
                            }
                            InputAction::CommandPaletteOpen => {
                                // Hide which-key when opening palette.
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Render the palette overlay.
                                if let Some(ref palette) = input.command_palette {
                                    let (c, r) = crossterm::terminal::size()?;
                                    let draw_cmds = palette.render(c, r, &theme);
                                    renderer.render_command_palette_overlay(&draw_cmds)?;
                                }
                                renderer.flush()?;
                                // Notify server of mode change.
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "PALETTE".to_string(),
                                    })
                                    .await?;
                            }
                            InputAction::CommandPaletteUpdate
                            | InputAction::CommandPaletteComplete => {
                                // Re-render the palette overlay with updated state.
                                if let Some(ref palette) = input.command_palette {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_command_palette_overlay()?;
                                    let draw_cmds = palette.render(c, r, &theme);
                                    renderer.render_command_palette_overlay(&draw_cmds)?;
                                }
                                renderer.flush()?;
                            }
                            InputAction::CommandPaletteExecute => {
                                // Already handled via Execute action path.
                            }
                            InputAction::CommandPaletteClose => {
                                renderer.clear_command_palette_overlay()?;
                                renderer.flush()?;
                                // Notify server of mode change.
                                let mode_str = match input.mode {
                                    Mode::Normal => "NORMAL",
                                    Mode::Command => "COMMAND",
                                    Mode::Visual => "VISUAL",
                                    Mode::CommandPalette => "PALETTE",
                                    Mode::Search => "SEARCH",
                                    Mode::SessionManager => "SESSION_MANAGER",
                                };
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: mode_str.to_string(),
                                    })
                                    .await?;
                            }
                            InputAction::SearchPrompt => {
                                log::debug!("input: SearchPrompt query={:?}", input.search_state.as_ref().map(|s| &s.query_buffer));
                                // Re-render the search prompt overlay.
                                if let Some(ref ss) = input.search_state {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.render_search_prompt(&ss.query_buffer, ss.phase, None, c, r)?;
                                }
                                renderer.flush()?;
                            }
                            InputAction::SearchConfirm(ref query) => {
                                log::debug!("input: SearchConfirm query={query:?}");
                                // Keep current scroll position — search starts from where user is.
                                // Request scrollback from server.
                                mgr.send_foreground(ClientMessage::RequestScrollback).await?;
                                // Re-render prompt with confirmed query.
                                if let Some(ref ss) = input.search_state {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.render_search_prompt(query, ss.phase, None, c, r)?;
                                }
                                renderer.flush()?;
                            }
                            InputAction::SearchCancel => {
                                log::debug!("input: SearchCancel");
                                // Clear search info on server.
                                mgr.send_foreground(ClientMessage::SearchInfo { current: 0, total: 0 }).await?;
                                // Send mode changed to NORMAL.
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                // Clear overlay.
                                renderer.clear_overlay()?;
                                // clear_overlay hides the hardware cursor. This
                                // search->Normal exit does not flow through the
                                // ModeChanged(Normal) handler and, when
                                // unscrolled, sends no follow-up frame, so
                                // restore the real cursor here too.
                                renderer.restore_cursor(last_cursor_x, last_cursor_y, last_cursor_visible)?;
                                // Reset scroll offset when exiting search mode.
                                if scroll_offset > 0 || is_scrolled {
                                    scroll_offset = 0;
                                    is_scrolled = false;
                                    mgr.send_foreground(ClientMessage::ScrollReset).await?;
                                }
                                renderer.flush()?;
                            }
                            InputAction::SearchNavigate => {
                                log::debug!("input: SearchNavigate current={} total={}",
                                    input.search_state.as_ref().map(|s| s.current_match).unwrap_or(0),
                                    input.search_state.as_ref().map(|s| s.matches.len()).unwrap_or(0));
                                // Update search info on server and re-render prompt.
                                if let Some(ref ss) = input.search_state {
                                    mgr.send_foreground(ClientMessage::SearchInfo {
                                        current: ss.current_match,
                                        total: ss.matches.len(),
                                    }).await?;
                                    paint_search_overlay(
                                        &renderer,
                                        ss,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                        &theme,
                                    )?;

                                    // Scroll to match if it's in scrollback (not visible).
                                    if !ss.matches.is_empty() {
                                        let (match_line, _match_col) = ss.matches[ss.current_match];
                                        let pane_height = focused_pane_rect
                                            .map(|pr| pr.height as usize)
                                            .unwrap_or(24);
                                        // Calculate the scroll offset needed to center the match
                                        let visible_top_line = scroll_offset;
                                        let visible_bottom_line = scroll_offset + pane_height;
                                        if match_line < visible_top_line || match_line >= visible_bottom_line {
                                            // Match is not visible, scroll to center it
                                            let target_vt = match_line.saturating_sub(pane_height / 2);
                                            let delta = scroll_offset as i32 - target_vt as i32;
                                            scroll_offset = target_vt;
                                            // Same as the visual match-nav arm: the
                                            // match was off-screen, so this leaves the
                                            // live tail even when it centers at
                                            // viewport_top 0.
                                            is_scrolled = true;
                                            if delta != 0 {
                                                mgr.send_foreground(ClientMessage::ScrollDelta { delta }).await?;
                                            }
                                        }
                                    }
                                }
                                renderer.flush()?;
                            }
                            InputAction::SessionManagerOpen => {
                                log::debug!("input: SessionManagerOpen");
                                // Hide which-key when opening session manager.
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Seed the freshly-opened manager with the server
                                // roster and current foreground.
                                if let Some(sm) = input.session_manager.as_mut() {
                                    sm.set_foreground(mgr.foreground().clone());
                                    sm.set_roster(mgr.server_roster());
                                    sm.set_views(session_manager_views(&views));
                                }
                                // Refresh every connected server's subtree.
                                for id in mgr.connected_ids() {
                                    mgr.send(&id, ClientMessage::ListSessionTree).await?;
                                }
                                // Notify the foreground server of the mode change.
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "SESSION_MANAGER".to_string(),
                                    })
                                    .await?;
                            }
                            InputAction::RemoteConnect(dest) => {
                                log::debug!("input: RemoteConnect dest={dest}");
                                // Hide which-key when opening the session manager.
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // (This command usually arrives from the palette;
                                // its overlay was torn down above.)
                                // Resolve the connection name. If the arg is not a
                                // configured remote, register an ad-hoc (session-only)
                                // entry using the arg as the SSH destination.
                                let name = dest.clone();
                                if !mgr.has_remote(&name) {
                                    mgr.add_remote(
                                        name.clone(),
                                        RemoteConfig {
                                            ssh: dest.clone(),
                                            ..Default::default()
                                        },
                                    );
                                }
                                // Seed the freshly-opened manager with the roster and
                                // foreground, then refresh every connected subtree.
                                if let Some(sm) = input.session_manager.as_mut() {
                                    sm.set_foreground(mgr.foreground().clone());
                                    sm.set_roster(mgr.server_roster());
                                    sm.set_views(session_manager_views(&views));
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = sm.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                                for id in mgr.connected_ids() {
                                    mgr.send(&id, ClientMessage::ListSessionTree).await?;
                                }
                                // Notify the foreground server of the mode change.
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "SESSION_MANAGER".to_string(),
                                    })
                                    .await?;
                                // Connect the remote. A failure must NOT exit the
                                // client -- it surfaces as a Failed node in the tree.
                                match mgr.connect_remote(&name).await {
                                    Ok(()) => {
                                        mgr.send(&ConnId::Remote(name.clone()), ClientMessage::ListSessionTree).await?;
                                    }
                                    Err(e) => {
                                        log::warn!("RemoteConnect '{name}' failed: {e}");
                                    }
                                }
                                // Refresh the roster/rows to reflect the new node's
                                // state (Connected or Failed) and redraw.
                                if let Some(sm) = input.session_manager.as_mut() {
                                    sm.set_roster(mgr.server_roster());
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = sm.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::RemoteDisconnect(name) => {
                                log::debug!("input: RemoteDisconnect name={name}");
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // The same body the session manager's `d y`
                                // reaches, so the command cannot drift from the
                                // gesture. A name that is not a connected remote
                                // warns and changes nothing.
                                if disconnect_remote_now(
                                    &name,
                                    DropCtx {
                                        mgr,
                                        renderer: &mut renderer,
                                        chrome: &mut chrome,
                                        views: &mut views,
                                        active_view: &mut active_view,
                                        input: &mut input,
                                        whichkey: &whichkey,
                                        theme: &theme,
                                        compositor_theme: &compositor_theme,
                                        view_border_style: &view_border_style,
                                        which_key_position: &which_key_position,
                                        viewport_top,
                                        focused_pane_rect: focused_pane_rect.as_ref(),
                                        last_local_session: &last_local_session,
                                        attach_check: &mut attach_check,
                                        creating_session: &mut creating_session,
                                        live_sessions: &mut live_sessions,
                                        move_follow: &mut move_follow,
                                        wants_session_tree,
                                        wants_agents,
                                    },
                                )
                                .await? == AfterDrop::ExitClient
                                {
                                    return Ok(());
                                }
                            }
                            InputAction::SessionManagerClose => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                // Notify server of mode change.
                                mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "NORMAL".to_string(),
                                    })
                                    .await?;
                            }
                            InputAction::SessionManagerUpdate => {
                                // Re-render the session manager overlay.
                                if let Some(ref sm) = input.session_manager {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = sm.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                }
                                renderer.flush()?;
                            }
                            InputAction::SessionManagerAction(ref sm_action) => {
                                log::debug!("input: SessionManagerAction {:?}", sm_action);
                                // Clone out of the borrow so we can mutate `input`/`mgr` freely.
                                let sm_action = sm_action.clone();
                                // The cell an `EnterViewCell` names, read before the
                                // match below moves the action.
                                let entered_cell = match &sm_action {
                                    SessionManagerAction::EnterViewCell { cell_id, .. } => Some(*cell_id),
                                    _ => None,
                                };
                                match sm_action {
                                    SessionManagerAction::ConnectRemote(name) => {
                                        // Lazily connect the remote server node, then
                                        // list its tree and refresh the roster/rows.
                                        match mgr.connect_remote(&name).await {
                                            Ok(()) => {
                                                mgr.send(&ConnId::Remote(name.clone()), ClientMessage::ListSessionTree).await?;
                                                // A live view's cells on this remote
                                                // are holding a `disconnected` label.
                                                // Nothing else re-subscribes them
                                                // until the next keystroke moves the
                                                // layout, so do it here: the
                                                // reconnect is the event that made
                                                // them reachable again.
                                                if let Some(av) = active_view {
                                                    subscribe_view_cells(mgr, &chrome, &renderer, &mut views[av], &view_border_style).await?;
                                                }
                                            }
                                            Err(e) => {
                                                log::warn!("connect remote '{name}' failed: {e:#}");
                                            }
                                        }
                                        // Reflect new state (Connected or Failed) on the node.
                                        if let Some(sm) = input.session_manager.as_mut() {
                                            sm.set_foreground(mgr.foreground().clone());
                                            sm.set_roster(mgr.server_roster());
                                            let (c, r) = crossterm::terminal::size()?;
                                            renderer.clear_overlay()?;
                                            let draw_cmds = sm.render(c, r, &theme);
                                            renderer.render_whichkey_overlay(&draw_cmds)?;
                                            renderer.flush()?;
                                        }
                                    }
                                    SessionManagerAction::DisconnectRemote(name) => {
                                        if disconnect_remote_now(
                                            &name,
                                            DropCtx {
                                                mgr,
                                                renderer: &mut renderer,
                                                chrome: &mut chrome,
                                                views: &mut views,
                                                active_view: &mut active_view,
                                                input: &mut input,
                                                whichkey: &whichkey,
                                                theme: &theme,
                                                compositor_theme: &compositor_theme,
                                                view_border_style: &view_border_style,
                                                which_key_position: &which_key_position,
                                                viewport_top,
                                                focused_pane_rect: focused_pane_rect.as_ref(),
                                                last_local_session: &last_local_session,
                                                attach_check: &mut attach_check,
                                                creating_session: &mut creating_session,
                                                live_sessions: &mut live_sessions,
                                                move_follow: &mut move_follow,
                                                wants_session_tree,
                                                wants_agents,
                                            },
                                        )
                                        .await? == AfterDrop::ExitClient
                                        {
                                            return Ok(());
                                        }
                                    }
                                    SessionManagerAction::SwitchSession { server, session } => {
                                        input.session_manager = None;
                                        input.mode = Mode::Normal;
                                        renderer.clear_overlay()?;
                                        renderer.flush()?;
                                        // Same jump path as the sidebar panel; see
                                        // `switch_to_target`.
                                        request_jump(
                                            mgr,
                                            &mut renderer,
                                            &mut chrome,
                                            &views,
                                            &mut active_view,
                                            &mut active_view_id,
                                            &mut mouse_grab,
                                            &mut last_local_session,
                                            &mut current_attached,
                                            &mut previous_attached,
                                            &mut attach_check,
                                            JumpTarget::Session { conn: server, session },
                                            None,
                                        ).await?;
                                    }
                                    SessionManagerAction::SwitchTab { server, session, tab_index } => {
                                        input.session_manager = None;
                                        input.mode = Mode::Normal;
                                        renderer.clear_overlay()?;
                                        renderer.flush()?;
                                        // Same jump path as the sidebar panel; see
                                        // `switch_to_target`.
                                        request_jump(
                                            mgr,
                                            &mut renderer,
                                            &mut chrome,
                                            &views,
                                            &mut active_view,
                                            &mut active_view_id,
                                            &mut mouse_grab,
                                            &mut last_local_session,
                                            &mut current_attached,
                                            &mut previous_attached,
                                            &mut attach_check,
                                            JumpTarget::Tab { conn: server, session, tab_index },
                                            None,
                                        ).await?;
                                    }
                                    SessionManagerAction::SwitchPane { server, session, tab_index, pane_id } => {
                                        input.session_manager = None;
                                        input.mode = Mode::Normal;
                                        renderer.clear_overlay()?;
                                        renderer.flush()?;
                                        // The jump itself is shared with the sidebar's
                                        // `PluginAction::JumpTo`; see `switch_to_target`.
                                        request_jump(
                                            mgr,
                                            &mut renderer,
                                            &mut chrome,
                                            &views,
                                            &mut active_view,
                                            &mut active_view_id,
                                            &mut mouse_grab,
                                            &mut last_local_session,
                                            &mut current_attached,
                                            &mut previous_attached,
                                            &mut attach_check,
                                            JumpTarget::Pane { conn: server, session, tab_index, pane_id, hide_popup: false },
                                            None,
                                        ).await?;
                                    }
                                    // Structural edits target the server carried by the
                                    // action (the selected node's connection), so the
                                    // session manager can edit folders/sessions/tabs on
                                    // any connected server, Local or remote.
                                    SessionManagerAction::CreateFolder { server, name } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::FolderNew(name.clone()))).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::CreateSession { server, name, folder } => {
                                        mgr.send(&server, ClientMessage::CreateSession {
                                            name: name.clone(),
                                            folder: folder.clone(),
                                        }).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::MoveSession { server, session, folder } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::FolderMoveSession {
                                            session: session.clone(),
                                            folder: folder.clone(),
                                        })).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::DeleteSession { server, name } => {
                                        mgr.send(&server, ClientMessage::KillSession { name: name.clone() }).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::OpenMenu(items) => {
                                        let (c, r) = crossterm::terminal::size()?;
                                        input.context_menu = crate::client::context_menu::ContextMenu::open(items, (c / 3, r / 3), (c, r));
                                        repaint_overlays(
                                            &mut renderer,
                                            &input,
                                            &whichkey,
                                            &theme,
                                            &which_key_position,
                                            viewport_top,
                                            focused_pane_rect.as_ref(),
                                            (last_cursor_x, last_cursor_y, last_cursor_visible),
                                        )?;
                                    }
                                    SessionManagerAction::DeleteFolder { server, name } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::FolderDelete(name.clone()))).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    // Resurrecting a dormant session is Local-only: it
                                    // materializes the saved session on the local server,
                                    // then refreshes the tree so it moves from Saved to live.
                                    SessionManagerAction::ResurrectSession(name) => {
                                        mgr.send(&ConnId::Local, ClientMessage::ResurrectSession { name: name.clone() }).await?;
                                        mgr.send(&ConnId::Local, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::CloseTab { server, session, tab_index } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::TabCloseByIndex {
                                            session: session.clone(),
                                            tab_index,
                                        })).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::TabNew { server, session } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::TabNewInSession {
                                            session: session.clone(),
                                        })).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::TabMove { server, session, tab_index, delta } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::TabMoveByIndex {
                                            session: session.clone(),
                                            tab_index,
                                            delta,
                                        })).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::PaneNew { server, session, tab_index } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::PaneNewInTab {
                                            session: session.clone(),
                                            tab_index,
                                        })).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::PaneClose { server, session, pane_id } => {
                                        mgr.send(&server, ClientMessage::Command(RemuxCommand::PaneCloseById {
                                            session: session.clone(),
                                            pane_id,
                                        })).await?;
                                        mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                    }
                                    SessionManagerAction::Rename { server, kind, new_name } => {
                                        use crate::client::session_manager::RenameKind;
                                        let cmd = match kind {
                                            RenameKind::Session { name } => Some(RemuxCommand::SessionRenameByName {
                                                old: name.clone(),
                                                new: new_name.clone(),
                                            }),
                                            RenameKind::Folder { name } => Some(RemuxCommand::FolderRename {
                                                old: name.clone(),
                                                new: new_name.clone(),
                                            }),
                                            RenameKind::Tab { session, tab_index } => Some(RemuxCommand::TabRenameByIndex {
                                                session: session.clone(),
                                                tab_index,
                                                name: new_name.clone(),
                                            }),
                                            RenameKind::Pane { session, pane_id } => Some(RemuxCommand::PaneRenameById {
                                                session: session.clone(),
                                                pane_id,
                                                name: new_name.clone(),
                                            }),
                                            // Views live on the LOCAL registry, whatever
                                            // `server` says. No tree refresh: the
                                            // `ViewList` broadcast is the refresh, and it
                                            // re-feeds this overlay (see the `ViewList` arm).
                                            RenameKind::View { id } => {
                                                mgr.send(
                                                    &ConnId::Local,
                                                    ClientMessage::ViewRename { id, name: new_name.clone() },
                                                )
                                                .await?;
                                                None
                                            }
                                        };
                                        if let Some(cmd) = cmd {
                                            mgr.send(&server, ClientMessage::Command(cmd)).await?;
                                            mgr.send(&server, ClientMessage::ListSessionTree).await?;
                                        }
                                    }
                                    // Removing or deleting the view on screen needs no
                                    // teardown here: the resulting local `ViewList`
                                    // unsubscribes a removed cell's pane (the pane-set
                                    // diff) and leaves a deleted view to the session.
                                    SessionManagerAction::RemoveViewCell { id, cell_id } => {
                                        mgr.send(&ConnId::Local, ClientMessage::ViewRemoveCell { id, cell_id }).await?;
                                    }
                                    SessionManagerAction::DeleteView { id } => {
                                        mgr.send(&ConnId::Local, ClientMessage::ViewDelete { id }).await?;
                                    }
                                    SessionManagerAction::EnterView { id }
                                    | SessionManagerAction::EnterViewCell { id, .. } => {
                                        // Closed exactly as a session jump closes it.
                                        input.session_manager = None;
                                        input.mode = Mode::Normal;
                                        renderer.clear_overlay()?;
                                        mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                        use crate::client::view::{resolve_view_entry, ViewEntry};
                                        let entry = resolve_view_entry(views.iter().map(|v| v.id), active_view, id);
                                        match entry {
                                            ViewEntry::Gone => {
                                                log::warn!("session manager: view {id} is gone; not entering it");
                                            }
                                            ViewEntry::OnScreen(_) => {
                                                // Already on screen: re-entering would
                                                // Detach and re-subscribe for nothing.
                                            }
                                            ViewEntry::Enter(idx) => {
                                                enter_view(
                                                    mgr,
                                                    &mut views,
                                                    &mut active_view,
                                                    &mut active_view_id,
                                                    &mut chrome,
                                                    &mut mouse_grab,
                                                    idx,
                                                    &current_attached,
                                                    &mut renderer,
                                                    &input,
                                                    &whichkey,
                                                    &theme,
                                                    &compositor_theme,
                                                    &view_border_style,
                                                    &which_key_position,
                                                    viewport_top,
                                                    focused_pane_rect.as_ref(),
                                                )
                                                .await?;
                                            }
                                        }
                                        // Whatever is displayed now is repainted without
                                        // the overlay (a view's composite is not in the
                                        // front buffer `clear_overlay` restores).
                                        if let Some(av) = active_view {
                                            paint_view(
                                                &mut renderer,
                                                &chrome,
                                                &views[av],
                                                &input,
                                                &whichkey,
                                                &theme,
                                                &compositor_theme,
                                                &view_border_style,
                                                &which_key_position,
                                                viewport_top,
                                                focused_pane_rect.as_ref(),
                                            )?;
                                        }
                                        if let (Some(cell_id), false) = (entered_cell, entry == ViewEntry::Gone) {
                                            // Focus is server-owned: the `ViewList` this
                                            // produces is what moves it on screen.
                                            mgr.send(&ConnId::Local, ClientMessage::ViewSetFocus { id, cell_id }).await?;
                                        }
                                        renderer.flush()?;
                                    }
                                    SessionManagerAction::RefreshTree => {
                                        for id in mgr.connected_ids() {
                                            mgr.send(&id, ClientMessage::ListSessionTree).await?;
                                        }
                                    }
                                    SessionManagerAction::AddToView { panes } => {
                                        // Close the manager and open the view picker
                                        // seeded with the marked/highlighted panes.
                                        // Explicitly clear `pending_view_add` so a
                                        // stale `w a` tree round-trip can't also push
                                        // into `pending_panes` behind our back.
                                        input.session_manager = None;
                                        pending_view_add = false;
                                        pending_panes = panes;
                                        // The manager told the server SESSION_MANAGER.
                                        // The picker that replaces it claims no server
                                        // mode, as it does when `Prefix w a` opens it.
                                        mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                        input.mode = Mode::Command;
                                        let names: Vec<String> = views.iter().map(|v| v.name.clone()).collect();
                                        input.view_picker = Some(crate::client::input::ViewPickerOverlay::new(names));
                                        if let Some(ref vp) = input.view_picker {
                                            let (c, r) = crossterm::terminal::size()?;
                                            renderer.clear_overlay()?;
                                            let draw_cmds = vp.render(c, r, &theme);
                                            renderer.render_whichkey_overlay(&draw_cmds)?;
                                            renderer.flush()?;
                                        }
                                    }
                                    SessionManagerAction::Close => {
                                        let has_sessions = input.session_manager.as_ref()
                                            .map(|sm| sm.model.rows.iter().any(|r| matches!(r.node_type, NodeType::Session { .. })))
                                            .unwrap_or(false);
                                        input.session_manager = None;
                                        input.mode = Mode::Normal;
                                        renderer.clear_overlay()?;
                                        renderer.flush()?;
                                        if !has_sessions {
                                            break;
                                        }
                                        mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                    }
                                    SessionManagerAction::None => {}
                                }
                            }
                            InputAction::FolderSelectOpen => {
                                // Hide which-key popup
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Request session tree to get folder list
                                mgr.send_foreground(ClientMessage::ListSessionTree).await?;
                                // Set mode to Command to block normal input
                                input.mode = Mode::Command;
                                // Initialize with a loading placeholder
                                input.folder_select = Some(FolderSelectOverlay {
                                    folders: vec!["Loading...".to_string()],
                                    selected: 0,
                                    session_name: String::new(),
                                });
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "COMMAND".to_string() }).await?;
                            }
                            InputAction::FolderSelectUpdate => {
                                if let Some(ref fs) = input.folder_select {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = fs.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                }
                                renderer.flush()?;
                            }
                            InputAction::FolderSelectConfirm { ref session, ref folder } => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                // Send the move command
                                mgr.send_foreground(ClientMessage::Command(RemuxCommand::FolderMoveSession {
                                    session: session.clone(),
                                    folder: folder.clone(),
                                })).await?;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::FolderSelectClose => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::SessionSwitchOpen => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Query every connected server (local + remotes)
                                // so the switcher aggregates all their sessions.
                                for id in mgr.connected_ids() {
                                    mgr.send(&id, ClientMessage::ListSessionTree).await?;
                                }
                                input.mode = Mode::Command;
                                // Fold the client-only views into the switcher:
                                // seed their names ONCE here (they are not
                                // populated asynchronously) so they occupy stable
                                // leading indices while session trees merge in.
                                let mut overlay = SessionSwitchOverlay::new();
                                overlay.set_views(views.iter().map(|v| v.name.clone()).collect());
                                input.session_switch = Some(overlay);
                                // Render immediately so the Views section is
                                // visible before any session tree arrives.
                                // View-aware: over a live view, composite it and
                                // re-lay the switcher on top via `paint_view`.
                                let (c, r) = crossterm::terminal::size()?;
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else if let Some(ref ss) = input.session_switch {
                                    renderer.clear_overlay()?;
                                    let draw_cmds = ss.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "COMMAND".to_string() }).await?;
                            }
                            InputAction::SessionSwitchUpdate => {
                                let (c, r) = crossterm::terminal::size()?;
                                // View-aware: over a live view, `paint_view` both
                                // composites the view and re-lays the switcher.
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else {
                                    if let Some(ref ss) = input.session_switch {
                                        renderer.clear_overlay()?;
                                        let draw_cmds = ss.render(c, r, &theme);
                                        renderer.render_whichkey_overlay(&draw_cmds)?;
                                    }
                                    renderer.flush()?;
                                }
                            }
                            InputAction::SessionSwitchConfirm { server, session } => {
                                input.session_switch = None;
                                input.mode = Mode::Normal;
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                // Hand off to the target server (no-op when it is
                                // already foreground) and attach. Re-attaching to
                                // the current session is harmless. Mirrors the
                                // session-manager SwitchSession path.
                                // A live view masks the switched-to session: tear it
                                // down first so the switch actually shows.
                                leave_active_view(
                                    mgr,
                                    &views,
                                    &mut active_view,
                                    &mut active_view_id,
                                    &mut chrome,
                                    &mut mouse_grab,
                                ).await?;
                                // Leaving the view hands the screen back to the content rect:
                                // re-point the renderer at it before the target server is told
                                // what size to composite.
                                let content = content_rect_now(&chrome)?;
                                sync_content_rect(&mut renderer, &chrome, &content);
                                switch_to_server(mgr, &mut renderer, &server, content).await?;
                                mgr.send(&server, ClientMessage::Attach { session_name: session.clone() }).await?;
                                mgr.send(&server, ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                if server == ConnId::Local {
                                    last_local_session = Some(session.clone());
                                }
                                record_switch(&mut current_attached, &mut previous_attached, server, session);
                            }
                            InputAction::SessionSwitchLast => {
                                // Toggle to the previously-attached session. Reset
                                // mode and tear down any which-key popup first so
                                // the leader `x o` path can't leave it lingering,
                                // then either switch (when a previous exists) or
                                // just re-sync the server's mode (no-op switch).
                                input.mode = Mode::Normal;
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                if attach_check.as_ref().is_some_and(AttachCheck::owes_attach) {
                                    log::debug!("Alt+o: dropped, an attach is still being settled");
                                } else if let Some((server, session)) = previous_attached.clone() {
                                    if mgr.is_foreground(&server) && active_view.is_none() {
                                        mgr.send(&server, ClientMessage::Attach { session_name: session.clone() }).await?;
                                        mgr.send(&server, ClientMessage::ListSessions).await?;
                                        if server == ConnId::Local {
                                            last_local_session = Some(session.clone());
                                        }
                                        attach_check = Some(AttachCheck::SwitchedLast { conn: server.clone(), session: session.clone() });
                                        record_switch(&mut current_attached, &mut previous_attached, server, session);
                                    } else {
                                        // A remote that dropped must be up to answer.
                                        if let ConnId::Remote(name) = &server {
                                            if mgr.remote_state(name) != RemoteState::Connected {
                                                mgr.connect_remote(name).await?;
                                            }
                                        }
                                        mgr.send(&server, ClientMessage::ListSessions).await?;
                                        attach_check = Some(AttachCheck::SwitchLast { conn: server, session });
                                    }
                                }
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::AgentSwitchOpen => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Seeded from the lists already held, which are
                                // current for every connection subscribed right
                                // now. The rest are subscribed on the next pass
                                // of the loop (see `agent_push_wanted`), and each
                                // answers at once.
                                input.agent_switch = Some(AgentSwitchOverlay::new(
                                    agent_roster.clone(),
                                    agent_roster.has_reports(),
                                    compositor_theme.clone(),
                                ));
                                // The pane the user is in comes from the
                                // foreground's tree, answered below in the
                                // `SessionTree` arm.
                                mgr.send_foreground(ClientMessage::ListSessionTree).await?;
                                let (c, r) = crossterm::terminal::size()?;
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else if let Some(ref sw) = input.agent_switch {
                                    renderer.clear_overlay()?;
                                    let draw_cmds = sw.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "COMMAND".to_string() }).await?;
                            }
                            InputAction::AgentSwitchUpdate => {
                                let (c, r) = crossterm::terminal::size()?;
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else if let Some(ref sw) = input.agent_switch {
                                    renderer.clear_overlay()?;
                                    let draw_cmds = sw.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::AgentSwitchConfirm(target) => {
                                input.agent_switch = None;
                                input.mode = Mode::Normal;
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                // The agents panel's jump, and the session
                                // manager's: see `switch_to_target`.
                                switch_to_target(
                                    mgr,
                                    &mut renderer,
                                    &mut chrome,
                                    &views,
                                    &mut active_view,
                                    &mut active_view_id,
                                    &mut mouse_grab,
                                    &mut last_local_session,
                                    &mut current_attached,
                                    &mut previous_attached,
                                    target,
                                ).await?;
                            }
                            InputAction::AgentSwitchClose => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                input.agent_switch = None;
                                input.mode = Mode::Normal;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::TabPickerOpen => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                if let Some(av) = active_view {
                                    // A view's cells alias panes of any session
                                    // on any machine, so there is no source tab
                                    // to move the focused cell's pane out of.
                                    log::debug!("tab picker: not opened, a view is displayed");
                                    input.mode = Mode::Normal;
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                    renderer.flush()?;
                                    mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                } else {
                                    // The foreground is where every other server
                                    // command goes, and it holds the session the
                                    // focused pane is in. The picker pins it, so
                                    // the tree it lists and the command it sends
                                    // name the same server.
                                    let conn = mgr.foreground().clone();
                                    open_tab_picker(conn, None, &mut input, mgr, &mut renderer, &mut move_follow, &theme).await?;
                                }
                            }
                            InputAction::TabPickerUpdate => {
                                if let Some(ref tp) = input.tab_picker {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    renderer.render_whichkey_overlay(&tp.render(c, r, &theme))?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::TabPickerConfirm { ref conn, ref session, tab_id, ref current, pane } => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                let target = RemuxCommand::PaneMoveToTabTarget {
                                    tab_id,
                                    session: Some(session.clone()),
                                };
                                let cmd = ClientMessage::Command(match pane {
                                    Some(pane_id) => crate::client::context_menu::on_pane(pane_id, target),
                                    None => target,
                                });
                                match mgr.send(conn, cmd).await {
                                    Err(e) => log::info!("tab picker: move not sent to {conn:?}: {e}"),
                                    Ok(()) => {
                                        if let Some(follow) = move_follow_for(conn, current, session) {
                                            // The server answers on this connection
                                            // in order, so the tree asked for here
                                            // shows whether the move was accepted.
                                            move_follow.arm(follow);
                                            if let Err(e) = mgr.send(conn, ClientMessage::ListSessionTree).await {
                                                log::info!("tab picker: tree not requested from {conn:?}: {e}");
                                            }
                                        }
                                    }
                                }
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::TabPickerClose => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::LayoutSwitchOpen => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Views live on the local server, whatever
                                // the foreground connection is.
                                let (conn, target) = match active_view {
                                    Some(av) => (ConnId::Local, LayoutTarget::View(views[av].id)),
                                    None => (mgr.foreground().clone(), LayoutTarget::Tab),
                                };
                                let request = input.open_layout_switch(conn.clone(), target);
                                mgr.send(&conn, request).await?;
                                if let Some(ref ls) = input.layout_switch {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    renderer.render_whichkey_overlay(&ls.render(c, r, &theme))?;
                                    renderer.flush()?;
                                }
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "COMMAND".to_string() }).await?;
                            }
                            InputAction::LayoutSwitchUpdate => {
                                if let Some(ref ls) = input.layout_switch {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    renderer.render_whichkey_overlay(&ls.render(c, r, &theme))?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::LayoutSwitchConfirm { ref conn, target, ref name } => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                if let Err(e) = mgr.send(conn, target.set_request(name.clone())).await {
                                    log::info!("layout switcher: {target:?} switch not sent to {conn:?}: {e}");
                                }
                                // The overlay sat on top of the view; the
                                // `ViewList` resync repaints the new layout.
                                if let (LayoutTarget::View(_), Some(av)) = (target, active_view) {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                }
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::LayoutSwitchClose => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::SessionSwitchClose => {
                                renderer.clear_overlay()?;
                                renderer.flush()?;
                                input.session_switch = None;
                                input.mode = Mode::Normal;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }
                            InputAction::NewSession(ref name) => {
                                // Create the session and then attach to it.
                                mgr.send_foreground(ClientMessage::CreateSession {
                                    name: name.clone(),
                                    folder: None,
                                }).await?;
                                mgr.send_foreground(ClientMessage::Attach { session_name: name.clone() }).await?;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                // Creating-and-attaching is a foreground switch too:
                                // record it so the Alt-o toggle baseline stays in
                                // sync with the actual foreground session.
                                let fg = mgr.foreground().clone();
                                creating_session = Some((fg.clone(), name.clone()));
                                record_switch(&mut current_attached, &mut previous_attached, fg, name.clone());
                            }
                            // -- Views --------------------------------------------------
                            InputAction::NewView(ref name) => {
                                // Create a new shared view on the local server.
                                // We enter it once its `ViewCreated` ack + the
                                // ensuing `ViewList` arrive (see `pending_enter_view`).
                                let name = if name.trim().is_empty() {
                                    format!("View {}", views.len() + 1)
                                } else {
                                    name.clone()
                                };
                                mgr.send(&ConnId::Local, ClientMessage::ViewCreate { name })
                                    .await?;
                            }
                            InputAction::ViewRename(ref name) => {
                                // Rename the active view for EVERY terminal: intent
                                // the local server; the `ViewList` broadcast applies
                                // it. Empty name = no-op (dismissed without typing).
                                let name = name.trim();
                                if let (Some(av), false) = (active_view, name.is_empty()) {
                                    let id = views[av].id;
                                    mgr.send(
                                        &ConnId::Local,
                                        ClientMessage::ViewRename {
                                            id,
                                            name: name.to_string(),
                                        },
                                    )
                                    .await?;
                                }
                            }
                            InputAction::ViewActivate { index } => {
                                // Selected from the switcher's Views section. The
                                // input handler already cleared the switcher overlay
                                // and reset mode to Normal. Resolve the switcher
                                // index against the (possibly-since-rebuilt) cache and
                                // enter that view by id.
                                //
                                // The switcher told the server COMMAND when it opened.
                                // A View hides the server's bar, so without this the
                                // stale COMMAND shows when the View is left.
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                if index < views.len() {
                                    enter_view(
                                        mgr,
                                        &mut views,
                                        &mut active_view,
                                        &mut active_view_id,
                                        &mut chrome,
                                        &mut mouse_grab,
                                        index,
                                        &current_attached,
                                        &mut renderer,
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )
                                    .await?;
                                } else {
                                    // Stale index (view removed under us): just
                                    // clear the switcher popup.
                                    renderer.clear_overlay()?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::ViewAddPaneOpen => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // Resolve the current focused pane asynchronously
                                // (the client doesn't track it): ask the foreground
                                // server for its tree, then open the picker. The
                                // tree round-trip beats the human pressing Enter, so
                                // `pending_panes` is resolved before ViewPickerConfirm.
                                pending_view_add = true;
                                pending_panes.clear();
                                mgr.send_foreground(ClientMessage::ListSessionTree).await?;
                                let names: Vec<String> = views.iter().map(|v| v.name.clone()).collect();
                                input.mode = Mode::Command;
                                input.view_picker = Some(crate::client::input::ViewPickerOverlay::new(names));
                                if let Some(ref vp) = input.view_picker {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = vp.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::ViewPickerUpdate => {
                                if let Some(ref vp) = input.view_picker {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = vp.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::ViewPickerClose => {
                                pending_view_add = false;
                                pending_panes.clear();
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else {
                                    renderer.clear_overlay()?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::ViewPickerConfirm { view } => {
                                pending_view_add = false;
                                let panes = std::mem::take(&mut pending_panes);
                                if panes.is_empty() {
                                    // Nothing resolved (no tree / no focused pane, or
                                    // an empty session-manager selection). Warn and
                                    // repaint whatever was underneath.
                                    log::warn!("view: add-pane confirmed but no panes resolved; ignoring");
                                    if let Some(av) = active_view {
                                        paint_view(
                                            &mut renderer,
                                            &chrome,
                                            &views[av],
                                            &input,
                                            &whichkey,
                                            &theme,
                                            &compositor_theme,
                                            &view_border_style,
                                            &which_key_position,
                                            viewport_top,
                                            focused_pane_rect.as_ref(),
                                        )?;
                                    } else {
                                        renderer.clear_overlay()?;
                                        renderer.flush()?;
                                    }
                                } else {
                                    // Map each marked pane's connection (Local or a
                                    // named remote) to its wire descriptor for the
                                    // cell list.
                                    let cells: Vec<(ConnDescriptor, crate::protocol::PaneId)> = panes
                                        .iter()
                                        .map(|(conn, pid)| (descriptor_of_conn(conn), *pid))
                                        .collect();
                                    match view {
                                        // Existing view: dedupe against its current
                                        // cells (by conn+pane), then intent an add.
                                        // The resync repaints if it is displayed.
                                        Some(i) if i < views.len() => {
                                            let id = views[i].id;
                                            let to_add: Vec<(ConnDescriptor, crate::protocol::PaneId)> =
                                                panes
                                                    .iter()
                                                    .filter(|(conn, pid)| {
                                                        !views[i].cells.iter().any(|cell| {
                                                            cell.conn == *conn && cell.pane_id == *pid
                                                        })
                                                    })
                                                    .map(|(conn, pid)| {
                                                        (descriptor_of_conn(conn), *pid)
                                                    })
                                                    .collect();
                                            if !to_add.is_empty() {
                                                mgr.send(
                                                    &ConnId::Local,
                                                    view_add_cells(id, to_add, &remote_state_ids),
                                                )
                                                .await?;
                                            }
                                            // Repaint underneath the (now dismissed)
                                            // picker; the ViewList resync follows.
                                            if let Some(av) = active_view {
                                                paint_view(
                                                    &mut renderer,
                                                    &chrome,
                                                    &views[av],
                                                    &input,
                                                    &whichkey,
                                                    &theme,
                                                    &compositor_theme,
                                                    &view_border_style,
                                                    &which_key_position,
                                                    viewport_top,
                                                    focused_pane_rect.as_ref(),
                                                )?;
                                            } else {
                                                renderer.clear_overlay()?;
                                                renderer.flush()?;
                                            }
                                        }
                                        // New view: create it, stash the cells to add
                                        // + enter once the `ViewCreated` ack arrives.
                                        _ => {
                                            let name = format!("View {}", views.len() + 1);
                                            pending_add_cells = Some(cells);
                                            mgr.send(
                                                &ConnId::Local,
                                                ClientMessage::ViewCreate { name },
                                            )
                                            .await?;
                                            renderer.clear_overlay()?;
                                            renderer.flush()?;
                                        }
                                    }
                                }
                            }
                            InputAction::ViewRemovePane => {
                                // `w x` ejects the focused cell -- the SAME
                                // crash-safe eject as `Prefix p x` in a view, so
                                // route it through the one helper (best-effort
                                // unsubscribe: a dead source must not exit the
                                // client).
                                if let Some(av) = active_view {
                                    handle_view_command(
                                        &RemuxCommand::PaneClose,
                                        mgr,
                                        &mut views,
                                        av,
                                        &mut renderer,
                                        &mut chrome,
                                        &mut input,
                                        mirror_scope.as_ref(),
                                        &mut whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        &config.appearance.status_bar_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )
                                    .await?;
                                }
                            }
                            InputAction::ViewGotoTab => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                // The prefix told the server COMMAND, and a View
                                // hides its bar until the View is left.
                                if let Err(e) = mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "NORMAL".to_string(),
                                    })
                                    .await
                                {
                                    log::warn!("view goto: telling the server the mode failed: {e}");
                                }
                                begin_view_goto(
                                    mgr,
                                    &mut input,
                                    active_view.map(|av| &views[av]),
                                    &mut pending_lookup,
                                )
                                .await;
                                repaint_active_view!();
                            }
                            InputAction::MirrorExit => {
                                end_mirror("esc", &mut input, &mut mirror_scope, &mut mirror_seqs, mgr).await;
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                }
                            }
                            InputAction::MirrorToggle => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                if mirror_scope.is_some() {
                                    end_mirror("toggle", &mut input, &mut mirror_scope, &mut mirror_seqs, mgr).await;
                                } else if let Some(id) = active_view_id {
                                    arm_mirror(MirrorScope::View { id }, None, &mut input, &mut mirror_scope, &mut mirror_seqs, mgr).await;
                                } else {
                                    let conn = mgr.foreground().clone();
                                    let expect_tab = tree_subscribed
                                        .contains(&conn)
                                        .then(|| tree_active_tab.get(&conn).copied())
                                        .flatten();
                                    arm_mirror(MirrorScope::Tab { conn }, expect_tab, &mut input, &mut mirror_scope, &mut mirror_seqs, mgr).await;
                                }
                                // A toggle must never end the client: a failed
                                // repaint or send is logged and the loop goes on.
                                if let Some(av) = active_view {
                                    if let Err(e) = paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    ) {
                                        log::warn!("mirror: repainting the View failed: {e}");
                                    }
                                }
                                if let Err(e) = mgr
                                    .send_foreground(ClientMessage::ModeChanged {
                                        mode: "NORMAL".to_string(),
                                    })
                                    .await
                                {
                                    log::warn!("mirror: telling the server the mode failed: {e}");
                                }
                            }
                            InputAction::Redraw => {
                                redraw_screen(
                                    &mut renderer,
                                    &input,
                                    &mut whichkey,
                                    &theme,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                    (last_cursor_x, last_cursor_y, last_cursor_visible),
                                )?;
                            }
                            InputAction::ViewLayoutNext => {
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                if let Some(av) = active_view {
                                    // Cycle the SHARED layout: intent the local server;
                                    // the `ViewList` resync repaints every terminal.
                                    let id = views[av].id;
                                    mgr.send(&ConnId::Local, ClientMessage::ViewCycleLayout { id })
                                        .await?;
                                    // Repaint the current (stale) view so hiding the
                                    // popup leaves no artifacts; the resync follows.
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                }
                            }
                            InputAction::ViewClose => {
                                // Leave-to-session for THIS terminal only (the shared
                                // view persists for other terminals — this is not a
                                // ViewDelete). Unsubscribe our cells and hand the
                                // screen back to the foreground session via Resize.
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                if let Some(av) = active_view {
                                    unsubscribe_view_cells(mgr, &views[av]).await?;
                                    active_view = None;
                                    active_view_id = None;
                                    broadcast_views(&mut chrome, &views, None);
                                    // The screen goes back to the content, so
                                    // focus and any mouse grab do too -- same
                                    // reset `leave_active_view` performs, which
                                    // this path deliberately does not go through
                                    // (it re-attaches and repaints itself).
                                    chrome.leave_sidebar();
                                    mouse_grab = None;
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.resize(c, r);
                                    // Back to the content rect: the view no longer
                                    // owns the terminal, so the sidebars do again.
                                    let content = chrome.content_rect(c, r);
                                    sync_content_rect(&mut renderer, &chrome, &content);
                                    // Entering the view detached the foreground session
                                    // (bug4 fix); re-attach it so the server resumes
                                    // rendering it. `handle_resize` is a no-op for an
                                    // unattached client, so without this re-attach the
                                    // screen would stay blank on view exit.
                                    reattach_after_view(mgr, &current_attached, &mut attach_check).await?;
                                    mgr.send_foreground(ClientMessage::Resize { cols: content.width, rows: content.height }).await?;
                                    chrome.paint(&mut renderer, c, r, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                    renderer.flush()?;
                                }
                            }
                            InputAction::ViewDelete => {
                                // Delete the active view for EVERYONE. We do NOT touch
                                // `active_view` locally: the resulting `ViewList`
                                // (view gone) drives this terminal's leave-to-session
                                // via the deleted-view branch, and every other terminal
                                // displaying it does the same.
                                if whichkey.visible {
                                    whichkey.hide();
                                    renderer.clear_overlay()?;
                                }
                                if let Some(av) = active_view {
                                    let id = views[av].id;
                                    mgr.send(&ConnId::Local, ClientMessage::ViewDelete { id })
                                        .await?;
                                }
                            }
                            InputAction::Sidebar(intent) => {
                                log::debug!("input: Sidebar {intent:?}");
                                apply_sidebar_intent(
                                    SidebarApply {
                                        renderer: &mut renderer,
                                        chrome: &mut chrome,
                                        mgr: &mut *mgr,
                                        views: &mut views,
                                        active_view,
                                        input: &input,
                                        whichkey: &mut whichkey,
                                        theme: &theme,
                                        compositor_theme: &compositor_theme,
                                        view_border_style: &view_border_style,
                                        which_key_position: &which_key_position,
                                        viewport_top,
                                        focused_pane_rect: focused_pane_rect.as_ref(),
                                        cursor: (last_cursor_x, last_cursor_y, last_cursor_visible),
                                    },
                                    intent,
                                )
                                .await?;
                            }
                            InputAction::None => {}
                        }
                    }
                    Some(Ok(crossterm::event::Event::Mouse(mouse))) => {
                        if matches!(mouse.kind, MouseEventKind::Down(_)) && copy_mode_wait.take().is_some() {
                            log::debug!("copy mode: a click arrived before the focus step landed; not entered");
                        }
                        let menu_was_open = input.context_menu.is_some();
                        // A sidebar drag owns every drag and release up to its
                        // own, wherever the pointer goes. A press means its
                        // release was lost.
                        if let Some(mut drag) = resize_drag.take() {
                            let at = (mouse.column, mouse.row);
                            match mouse.kind {
                                MouseEventKind::Drag(_) => {
                                    if move_resize_drag(sidebar_apply!(), &mut drag, at).await? {
                                        resize_drag = Some(drag);
                                    } else {
                                        mouse_grab = None;
                                        finish_resize_drag(sidebar_apply!(), drag, "target gone")
                                            .await?;
                                    }
                                    continue;
                                }
                                MouseEventKind::Up(_) => {
                                    let why = if move_resize_drag(sidebar_apply!(), &mut drag, at)
                                        .await?
                                    {
                                        "release"
                                    } else {
                                        "target gone"
                                    };
                                    mouse_grab = None;
                                    finish_resize_drag(sidebar_apply!(), drag, why).await?;
                                    continue;
                                }
                                MouseEventKind::Down(_) => {
                                    mouse_grab = None;
                                    finish_resize_drag(sidebar_apply!(), drag, "lost release")
                                        .await?;
                                }
                                // With any-motion tracking on, motion with no
                                // button down means the release was lost.
                                MouseEventKind::Moved => {
                                    mouse_grab = None;
                                    finish_resize_drag(sidebar_apply!(), drag, "lost release")
                                        .await?;
                                    continue;
                                }
                                _ => resize_drag = Some(drag),
                            }
                        }
                        if matches!(mouse.kind, MouseEventKind::Down(_))
                            && !input
                                .context_menu
                                .as_ref()
                                .is_some_and(|m| m.contains(mouse.column, mouse.row))
                            && input.view_notice.take().is_some()
                        {
                            repaint_active_view!();
                        }
                        // An open context menu is over everything, the popup
                        // included, so it is asked first. A press outside it
                        // closes it and then acts as if the menu had not been
                        // there, like a press outside the popup does; every
                        // other event over or after the menu is its own.
                        if let Some(menu) = input.context_menu.as_mut() {
                            use crate::client::context_menu::MenuOutcome;
                            match mouse.kind {
                                MouseEventKind::Moved => {
                                    let outcome = menu.hover(mouse.column, mouse.row);
                                    apply_menu_outcome!(outcome);
                                    continue;
                                }
                                MouseEventKind::Down(MouseButton::Left) => {
                                    let outcome = menu.click(mouse.column, mouse.row);
                                    let falls_through = outcome == MenuOutcome::Close;
                                    apply_menu_outcome!(outcome);
                                    if !falls_through {
                                        continue;
                                    }
                                }
                                MouseEventKind::Down(_) => {
                                    if menu.contains(mouse.column, mouse.row) {
                                        continue;
                                    }
                                    apply_menu_outcome!(MenuOutcome::Close);
                                }
                                _ => continue,
                            }
                        }
                        // The popup box is over every sidebar and pane, so it is
                        // asked before anything else. It is the renderer's box
                        // that counts: until the next frame replaces it, that is
                        // what is on screen.
                        let popup_pointer = if active_view.is_none() && renderer.popup_box().is_some() {
                            let wanted = popup_box_now(&popup, &chrome, &renderer, &current_attached);
                            popup_hit(renderer.popup_box(), &wanted, mouse_grab, &mouse)
                        } else {
                            None
                        };
                        // A left press the popup has no claim on closes it. The
                        // server does that itself for a press it is sent; the
                        // sites below that answer a press on the client call
                        // `dismiss_popup`.
                        let popup_dismiss = active_view.is_none()
                            && dismisses_popup(
                                &mut popup,
                                renderer.popup_box().is_some() || float_zoom,
                                popup_pointer,
                                &mouse,
                            );
                        // The frame swallows a press, the start of a drag and
                        // the wheel, like a sidebar's frame does. A press on it
                        // still takes the keyboard back from a sidebar.
                        if popup_pointer == Some(PopupPointer::Frame) {
                            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                                mouse_grab = None;
                                if let crate::client::chrome::ChromeFocus::Sidebar { sidebar, panel } = chrome.focus {
                                    chrome.sidebars[sidebar].focused_panel = panel;
                                    chrome.focus = crate::client::chrome::ChromeFocus::Content;
                                    let (tc, tr) = renderer.size();
                                    chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref())?;
                                    renderer.flush()?;
                                }
                            }
                            // A release swallowed while the box on screen is
                            // stale still ends the drag its press began.
                            if matches!(mouse.kind, MouseEventKind::Up(_)) {
                                mouse_grab = None;
                            }
                            continue;
                        }
                        // Interior-local coordinates, for an event the popup's
                        // terminal gets.
                        let popup_local = match popup_pointer {
                            Some(PopupPointer::Interior(x, y)) => Some((x, y)),
                            _ => None,
                        };
                        // The collapse chip and a collapsed strip answer a left
                        // press wherever the pointer is, a live view included:
                        // they are painted over the panes and the view alike, so
                        // this runs before either consumer is asked. The chip
                        // lies inside a panel's rect, which is why the panel
                        // lookup further down cannot be trusted to leave it
                        // alone.
                        {
                            let (tc, tr) = renderer.size();
                            if popup_local.is_none()
                                && matches!(
                                    mouse.kind,
                                    MouseEventKind::Down(crossterm::event::MouseButton::Left)
                                )
                            {
                                if let Some(edge) =
                                    chrome.collapse_press(tc, tr, mouse.column, mouse.row)
                                {
                                    mouse_grab = None;
                                    if popup_dismiss {
                                        dismiss_popup(mgr).await?;
                                    }
                                    apply_sidebar_intent(
                                        SidebarApply {
                                            renderer: &mut renderer,
                                            chrome: &mut chrome,
                                            mgr: &mut *mgr,
                                            views: &mut views,
                                            active_view,
                                            input: &input,
                                            whichkey: &mut whichkey,
                                            theme: &theme,
                                            compositor_theme: &compositor_theme,
                                            view_border_style: &view_border_style,
                                            which_key_position: &which_key_position,
                                            viewport_top,
                                            focused_pane_rect: focused_pane_rect.as_ref(),
                                            cursor: (
                                                last_cursor_x,
                                                last_cursor_y,
                                                last_cursor_visible,
                                            ),
                                        },
                                        SidebarIntent::Toggle(edge),
                                    )
                                    .await?;
                                    continue;
                                }
                            }
                        }
                        // A live view owns the screen: mouse events target its
                        // cells, not the (masked) foreground session. Everything
                        // here is routed by CELL GEOMETRY and PANE IDENTITY --
                        // never through the session-scoped `MouseClick`/
                        // `MouseDrag`/`MouseScroll` path below, whose server
                        // handlers resolve the target from the client's attached
                        // session. Entering a view detaches, so those would find
                        // no session and silently do nothing.
                        //
                        // A left-button gesture on a panel is the exception: it
                        // goes to the sidebar routing below, as it does with no
                        // view up. Swallowing it here made a click on an agents
                        // or sessions row do nothing inside a view, while the
                        // same row's Enter jumped. Every other event over a
                        // sidebar stays here: the wheel keeps its focused-cell
                        // fallback, and a right press there opens no menu.
                        // A left press on a sidebar's resize handle, when nothing
                        // else owns the screen.
                        let resize_handle = if popup_local.is_none()
                            && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                            && input.mode == Mode::Normal
                            && !input.has_overlay()
                            && !menu_was_open
                        {
                            let (tc, tr) = renderer.size();
                            match chrome.pointer_target(tc, tr, mouse.column, mouse.row) {
                                crate::client::chrome::PointerTarget::Frame(_) => {
                                    chrome.drag_handle(tc, tr, mouse.column, mouse.row)
                                }
                                _ => None,
                            }
                        } else {
                            None
                        };
                        let panel_gesture = active_view.is_some()
                            && match mouse.kind {
                                MouseEventKind::Down(MouseButton::Left) => {
                                    let (tc, tr) = renderer.size();
                                    resize_handle.is_some()
                                        || matches!(
                                            chrome.pointer_target(tc, tr, mouse.column, mouse.row),
                                            crate::client::chrome::PointerTarget::Panel { .. }
                                        )
                                }
                                MouseEventKind::Drag(_) | MouseEventKind::Up(_) => {
                                    matches!(mouse_grab, Some(MouseGrab::Panel { .. }))
                                }
                                _ => false,
                            };
                        // A panel press skips the view branch, which is what
                        // clears the anchor for every other press. A cell press
                        // whose release was lost would otherwise stay armed.
                        if panel_gesture
                            && matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left))
                        {
                            view_drag = None;
                            // A panel is always outside a float's box, and this
                            // press never reaches the view branch that ends one.
                            if let Some(view) = active_view
                                .and_then(|av| views.get(av))
                                .filter(|v| v.floated().is_some())
                            {
                                let id = view.id;
                                mgr.send(&ConnId::Local, ClientMessage::ViewReleaseFloat { id })
                                    .await?;
                            }
                        }
                        if let Some(av) = active_view.filter(|_| !panel_gesture) {
                            // The view is composited into the CONTENT rect, so
                            // every hit test below runs in content coordinates
                            // and against a content-sized area -- the same rect
                            // `paint_view` drew. Sizes come from
                            // `Renderer::size`, not a fresh `terminal::size()`:
                            // between a SIGWINCH and the `Resize` event the two
                            // disagree, and the cells actually on screen are the
                            // ones laid out against the front buffer.
                            let (tc, tr) = renderer.size();
                            let content = chrome.content_rect(tc, tr);
                            let area = crate::server::layout::Rect {
                                x: 0,
                                y: 0,
                                width: content.width,
                                height: content.height,
                            };
                            let inside = mouse.column >= content.x
                                && mouse.column < content.x + content.width
                                && mouse.row >= content.y
                                && mouse.row < content.y + content.height;
                            // Clamped translation, mirroring the content path
                            // below: a gesture that strayed over a sidebar stays
                            // on the content edge (which is what the server turns
                            // into an edge auto-scroll step) instead of
                            // underflowing to the far side of the view.
                            let mx = mouse
                                .column
                                .saturating_sub(content.x)
                                .min(content.width.saturating_sub(1));
                            let my = mouse
                                .row
                                .saturating_sub(content.y)
                                .min(content.height.saturating_sub(1));
                            // A left press outside a float ends it, a sidebar
                            // included, and then acts as it would have. The zoom
                            // is cleared here too, so that the hit tests below
                            // see the tiles and not the box. The `ViewList`
                            // answering the release says the same.
                            let ended_float = matches!(
                                mouse.kind,
                                MouseEventKind::Down(MouseButton::Left)
                            ) && crate::client::view::press_ends_float(
                                &views[av],
                                area,
                                inside.then_some((mx, my)),
                            );
                            if ended_float {
                                let id = views[av].id;
                                mgr.send(&ConnId::Local, ClientMessage::ViewReleaseFloat { id })
                                    .await?;
                                views[av].zoom = None;
                            }
                            if let MouseEventKind::Down(MouseButton::Left) = mouse.kind {
                                // Cleared BEFORE the out-of-content bail below:
                                // a press on a sidebar's frame must not leave the
                                // previous anchor armed for the next drag to
                                // extend. A `Panel` grab survives a lost release,
                                // and `panel_gesture` would then send this
                                // press's drag and release to that panel.
                                view_drag = None;
                                mouse_grab = None;
                                if !inside {
                                    // A press on a sidebar's frame, chip or
                                    // strip is not a view gesture. A press on
                                    // a panel never gets here: `panel_gesture`
                                    // sent it to the sidebar routing.
                                    continue;
                                }
                                // A press here takes the keyboard back from
                                // a panel, because a click can put it there.
                                if matches!(
                                    chrome.focus,
                                    crate::client::chrome::ChromeFocus::Sidebar { .. }
                                ) {
                                    chrome.leave_sidebar();
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                    renderer.flush()?;
                                }
                                // A stack's title can lie on the divider's band,
                                // and a click on one shows its cell.
                                let on_label = crate::client::view::stack_label_at(
                                    &views[av],
                                    area,
                                    mx,
                                    my,
                                    &view_border_style,
                                    &compositor_theme,
                                )
                                .is_some();
                                // The zoom this press ended is already cleared,
                                // so without `ended_float` the press would find
                                // a divider under the float it just ended.
                                let border = (!ended_float
                                    && !on_label
                                    && input.mode == Mode::Normal
                                    && !input.has_overlay()
                                    && !menu_was_open)
                                    .then(|| {
                                        crate::client::view::view_split_at(
                                            &views[av],
                                            area,
                                            &view_border_style,
                                            mx,
                                            my,
                                        )
                                    })
                                    .flatten();
                                let sides = border.as_ref().and_then(|split| {
                                    crate::client::view::view_split_sides(&views[av], &split.path)
                                });
                                if let (Some(split), Some(sides)) = (border, sides) {
                                    let grab = crate::server::layout::grab_offset(&split, mx, my);
                                    resize_drag = Some(ResizeDrag::view_split(
                                        views[av].id,
                                        split,
                                        sides,
                                        grab,
                                        (mouse.column, mouse.row),
                                    ));
                                    continue;
                                }
                                if let Some(idx) = crate::client::view::cell_at(
                                    &views[av],
                                    area,
                                    mx,
                                    my,
                                    &view_border_style,
                                    &compositor_theme,
                                ) {
                                    // Clicking a cell focuses it for EVERY terminal:
                                    // intent the shared focus change; the resync
                                    // repaints. (No local mutation.)
                                    if views[av].focused != idx {
                                        if let Some(cell_id) =
                                            views[av].cells.get(idx).map(|c| c.id)
                                        {
                                            let id = views[av].id;
                                            mgr.send(
                                                &ConnId::Local,
                                                ClientMessage::ViewSetFocus { id, cell_id },
                                            )
                                            .await?;
                                        }
                                    }
                                }
                                // A press on a cell's CONTENT (not its border or
                                // the Monocle strip) also anchors a drag-selection
                                // there. The click itself clears any previous
                                // selection on that pane, so a plain click
                                // dismisses a highlight exactly like it does in a
                                // normal pane.
                                if let Some((idx, cx, cy)) =
                                    crate::client::view::cell_content_at(
                                        &views[av],
                                        area,
                                        mx,
                                        my,
                                        &view_border_style,
                                    )
                                {
                                    if let Some(cell) = views[av].cells.get(idx) {
                                        view_drag =
                                            Some((cell.id, cell.conn.clone(), cell.pane_id, cx, cy));
                                        mgr.send(
                                            &cell.conn,
                                            ClientMessage::MouseClick {
                                                x: cx,
                                                y: cy,
                                                pane_id: Some(cell.pane_id),
                                                release: false,
                                                popup: false,
                                            },
                                        )
                                        .await?;
                                    }
                                }
                            } else if let MouseEventKind::Down(MouseButton::Right) = mouse.kind {
                                // Never a focus move: View focus is shared by
                                // every terminal showing it, and moving it would
                                // end a float. The menu names its cell instead.
                                view_right = None;
                                view_right_down = None;
                                if inside && view_menu_gate(&input) {
                                    let forced = menu_forced(mouse.modifiers, menu_modifier);
                                    match crate::client::view::view_right_press(
                                        &views[av],
                                        area,
                                        mx,
                                        my,
                                        &view_border_style,
                                        &compositor_theme,
                                        forced,
                                    ) {
                                        crate::client::view::ViewRightPress::Menu { cell } => {
                                            open_view_cell_menu(
                                                &mut input,
                                                mgr,
                                                &views[av],
                                                cell,
                                                (mouse.column, mouse.row),
                                                (tc, tr),
                                            );
                                            repaint_active_view!();
                                        }
                                        crate::client::view::ViewRightPress::Ask { cell, x, y } => {
                                            let c = &views[av].cells[cell];
                                            let (conn, pane_id, cell_id) = (c.conn.clone(), c.pane_id, c.id);
                                            let sent = mgr
                                                .send(
                                                    &conn,
                                                    ClientMessage::RightClick {
                                                        x,
                                                        y,
                                                        release: false,
                                                        popup: false,
                                                        force_menu: false,
                                                        pane_id: Some(pane_id),
                                                    },
                                                )
                                                .await;
                                            match sent {
                                                Ok(()) => {
                                                    let view = views[av].id;
                                                    let ask = ViewRightAsk {
                                                        conn,
                                                        pane_id,
                                                        view,
                                                        cell_id,
                                                        content: (x, y),
                                                        at: (mouse.column, mouse.row),
                                                        asked: Instant::now(),
                                                    };
                                                    view_right_down = Some(ask.clone());
                                                    view_right = Some(ask);
                                                }
                                                Err(e) => log::warn!("view menu: right press to {conn:?} failed: {e:#}"),
                                            }
                                        }
                                        crate::client::view::ViewRightPress::Nothing => {}
                                    }
                                }
                            } else if let MouseEventKind::Up(MouseButton::Right) = mouse.kind {
                                if let Some(ViewRightAsk { conn, pane_id, view, cell_id, content, .. }) =
                                    view_right_down.take()
                                {
                                    let at = (views[av].id == view)
                                        .then(|| views[av].index_of_id(cell_id))
                                        .flatten()
                                        .and_then(|i| {
                                            crate::client::view::cell_content_pos(
                                                &views[av],
                                                area,
                                                i,
                                                mx,
                                                my,
                                                &view_border_style,
                                            )
                                        })
                                        .unwrap_or(content);
                                    if let Err(e) = mgr
                                        .send(
                                            &conn,
                                            ClientMessage::RightClick {
                                                x: at.0,
                                                y: at.1,
                                                release: true,
                                                popup: false,
                                                force_menu: false,
                                                pane_id: Some(pane_id),
                                            },
                                        )
                                        .await
                                    {
                                        log::warn!("view menu: right release to {conn:?} failed: {e:#}");
                                    }
                                }
                            } else if let MouseEventKind::Up(MouseButton::Left) = mouse.kind {
                                // Release commits the gesture: the server yanks
                                // over the absolute selection range and honors
                                // `mouse_auto_yank`, replying with
                                // `CopyToClipboard` just as it does for a pane.
                                if let Some((cell_id, conn, pane_id, sx, sy)) = view_drag.take() {
                                    let idx = views[av].index_of_id(cell_id);
                                    if let Some((ex, ey)) = idx.and_then(|i| {
                                        crate::client::view::cell_content_pos(
                                            &views[av],
                                            area,
                                            i,
                                            mx,
                                            my,
                                            &view_border_style,
                                        )
                                    }) {
                                        if (ex, ey) != (sx, sy) {
                                            mgr.send(
                                                &conn,
                                                ClientMessage::MouseDrag {
                                                    start_x: sx,
                                                    start_y: sy,
                                                    end_x: ex,
                                                    end_y: ey,
                                                    is_final: true,
                                                    pane_id: Some(pane_id),
                                                    popup: false,
                                                },
                                            )
                                            .await?;
                                        } else {
                                            // Released where it began: a click,
                                            // not a selection -- so nothing is
                                            // yanked. Still tell the server, or a
                                            // gesture that wandered to a content
                                            // edge and came back would leave its
                                            // repeat timer armed and the cell
                                            // would keep scrolling after release.
                                            // `release` marks it as the button
                                            // coming UP, which is what a
                                            // mouse-tracking application needs to
                                            // see after the press it already got.
                                            mgr.send(
                                                &conn,
                                                ClientMessage::MouseClick {
                                                    x: ex,
                                                    y: ey,
                                                    pane_id: Some(pane_id),
                                                    release: true,
                                                    popup: false,
                                                },
                                            )
                                            .await?;
                                        }
                                    }
                                }
                            } else if let MouseEventKind::ScrollUp | MouseEventKind::ScrollDown =
                                mouse.kind
                            {
                                // The wheel scrolls the cell under the pointer (or the
                                // focused cell if the pointer is off any cell) through
                                // its source pane's scrollback, by identity -- NOT the
                                // masked foreground session. The server keeps a
                                // per-(client, pane) offset and streams a fresh
                                // `PaneContent` rendered at it.
                                //
                                // A wheel over a sidebar is NOT clamped into the
                                // view: it takes the same focused-cell fallback a
                                // pointer that is off every cell already takes,
                                // rather than resolving to whichever cell happens
                                // to touch the seam. So does one over a stack's
                                // title, whose cell may not be shown.
                                let on_label = inside
                                    && crate::client::view::stack_label_at(
                                        &views[av],
                                        area,
                                        mx,
                                        my,
                                        &view_border_style,
                                        &compositor_theme,
                                    )
                                    .is_some();
                                let target = if inside && !on_label {
                                    crate::client::view::cell_at(
                                        &views[av],
                                        area,
                                        mx,
                                        my,
                                        &view_border_style,
                                        &compositor_theme,
                                    )
                                    .unwrap_or(views[av].focused)
                                } else {
                                    views[av].focused
                                };
                                // A pending cell's pane is not known to be the
                                // one saved, so it is never scrolled.
                                if let Some(cell) =
                                    views[av].cells.get(target).filter(|c| c.pending.is_none())
                                {
                                    let up = matches!(mouse.kind, MouseEventKind::ScrollUp);
                                    // The wheel position in the cell's content
                                    // coordinates: the server needs it to build a
                                    // mouse report when the pane's application has
                                    // tracking on. A pointer that is off the cell
                                    // (the focused-cell fallback above) has no
                                    // position of its own, so it reports the
                                    // top-left content cell.
                                    let (wx, wy) = if inside {
                                        crate::client::view::cell_content_pos(
                                            &views[av],
                                            area,
                                            target,
                                            mx,
                                            my,
                                            &view_border_style,
                                        )
                                        .unwrap_or((0, 0))
                                    } else {
                                        (0, 0)
                                    };
                                    mgr.send(
                                        &cell.conn,
                                        ClientMessage::ScrollPane {
                                            pane_id: cell.pane_id,
                                            up,
                                            lines: 3,
                                            x: wx,
                                            y: wy,
                                        },
                                    )
                                    .await?;
                                }
                            } else if let MouseEventKind::Drag(MouseButton::Left) = mouse.kind {
                                // Extend the selection anchored by the press. The
                                // point is mapped into the ANCHOR cell's content
                                // coordinates and clamped there, so dragging out
                                // of the cell keeps growing that cell's selection
                                // instead of jumping to a neighbour -- and landing
                                // on its top/bottom content row is what the server
                                // turns into an edge auto-scroll step (which also
                                // extends the selection, since the anchor is held
                                // in eviction-stable absolute coordinates).
                                if let Some((cell_id, conn, pane_id, sx, sy)) = view_drag.clone() {
                                    let now = Instant::now();
                                    if now.duration_since(last_drag_send) >= DRAG_THROTTLE {
                                        let idx = views[av].index_of_id(cell_id);
                                        if let Some((ex, ey)) = idx.and_then(|i| {
                                            crate::client::view::cell_content_pos(
                                                &views[av],
                                                area,
                                                i,
                                                mx,
                                                my,
                                                &view_border_style,
                                            )
                                        }) {
                                            mgr.send(
                                                &conn,
                                                ClientMessage::MouseDrag {
                                                    start_x: sx,
                                                    start_y: sy,
                                                    end_x: ex,
                                                    end_y: ey,
                                                    is_final: false,
                                                    pane_id: Some(pane_id),
                                                    popup: false,
                                                },
                                            )
                                            .await?;
                                            last_drag_send = now;
                                        }
                                    }
                                }
                            }
                            continue;
                        }

                        // Sidebar routing, ahead of every arm below. An event
                        // that lands in a panel belongs to that panel and NEVER
                        // reaches the server; everything else is translated out
                        // of screen coordinates into the content rect the
                        // server composites for. Both are no-ops with no
                        // sidebar configured: `panel_rects` is empty and the
                        // content origin is (0, 0), so the translation is the
                        // identity.
                        //
                        // Panels are laid out against the front buffer, so the
                        // hit test, the rect lookup and the content rect all
                        // come from ONE size -- mixing `Renderer::size` with a
                        // fresh `terminal::size()` within a single event would
                        // reopen the SIGWINCH-to-`Resize` window the buffer size
                        // exists to close.
                        let (tc, tr) = renderer.size();
                        let target = chrome.pointer_target(tc, tr, mouse.column, mouse.row);
                        let at_pointer = match target {
                            crate::client::chrome::PointerTarget::Panel { sidebar, panel } => {
                                MouseGrab::Panel { sidebar, panel }
                            }
                            _ => MouseGrab::Content,
                        };
                        // The sidebar's FRAME is inside the sidebar and inside
                        // no panel: `panel_rects` returns interiors. An event
                        // there is swallowed, never translated into the content
                        // rect -- clamping a click on a border into the content
                        // would land it on a pane the user did not click, one
                        // cell away from where they pressed. The collapse chip
                        // and a collapsed strip count as frame: the chip lies
                        // inside a panel's rect, but `pointer_target` resolves
                        // it first, so no panel ever sees it.
                        //
                        // Only routes derived from POSITION consult this. A
                        // gesture already grabbed by the content keeps its grab
                        // when the pointer crosses the frame, exactly as it does
                        // when it crosses a panel.
                        let over_frame = matches!(
                            target,
                            crate::client::chrome::PointerTarget::Frame(_)
                                | crate::client::chrome::PointerTarget::Button(_)
                                | crate::client::chrome::PointerTarget::Strip(_)
                        );
                        let route = if popup_local.is_some() {
                            // The popup's terminal claims the gesture, however
                            // many sidebars lie beneath the box.
                            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                                mouse_grab = Some(MouseGrab::Popup);
                            }
                            MouseGrab::Popup
                        } else { match mouse.kind {
                            // A press claims the region for the whole gesture.
                            MouseEventKind::Down(_) => {
                                if over_frame {
                                    mouse_grab = None;
                                    if popup_dismiss {
                                        dismiss_popup(mgr).await?;
                                    }
                                    if let Some(handle) = resize_handle {
                                        resize_drag = ResizeDrag::press(
                                            &mut chrome,
                                            ResizeTarget::of_handle(handle),
                                            (mouse.column, mouse.row),
                                            (tc, tr),
                                            mgr.foreground().clone(),
                                        );
                                        continue;
                                    }
                                    // The collapse chip and a collapsed strip were
                                    // answered before any routing; what is left of
                                    // the frame is swallowed.
                                    continue;
                                }
                                mouse_grab = Some(at_pointer);
                                at_pointer
                            }
                            // Motion and release follow the press, wherever the
                            // pointer has since wandered. A stray one with no
                            // press behind it falls back to position.
                            MouseEventKind::Drag(_) | MouseEventKind::Up(_) => {
                                match mouse_grab {
                                    // The popup went away mid-gesture. What is
                                    // left of the drag means nothing to the
                                    // content, and the server never saw its head.
                                    Some(MouseGrab::Popup) => {
                                        mouse_grab = None;
                                        drag_start = None;
                                        continue;
                                    }
                                    Some(g) => g,
                                    None if over_frame => continue,
                                    None => at_pointer,
                                }
                            }
                            // The wheel is not part of a button gesture: it acts
                            // on whatever is under the pointer.
                            _ if over_frame => continue,
                            _ => at_pointer,
                        } };
                        if matches!(mouse.kind, MouseEventKind::Up(_)) {
                            mouse_grab = None;
                        }
                        if let MouseGrab::Panel { sidebar, panel } = route {
                            let rect = chrome
                                .panel_rects(tc, tr)
                                .into_iter()
                                .find(|(a, b, _)| *a == sidebar && *b == panel)
                                .map(|(_, _, r)| r);
                            let Some(rect) = rect else {
                                // The panel stopped being laid out (a resize
                                // shrank it away) mid-gesture. Drop the event
                                // rather than re-routing it at the content,
                                // which would hand the server the tail of a
                                // drag it never saw the head of.
                                mouse_grab = None;
                                continue;
                            };
                            // Clamp into the rect before subtracting: a drag
                            // anchored here may have left the panel, and the
                            // plugin takes unsigned panel-local coordinates.
                            let px = mouse
                                .column
                                .clamp(rect.x, rect.x + rect.width.saturating_sub(1))
                                - rect.x;
                            let py = mouse
                                .row
                                .clamp(rect.y, rect.y + rect.height.saturating_sub(1))
                                - rect.y;
                            if popup_dismiss {
                                dismiss_popup(mgr).await?;
                            }
                            // A right press opens the row's context menu
                            // instead of reaching the plugin's `on_mouse`. It
                            // takes the focus, as any press on a panel does.
                            if matches!(mouse.kind, MouseEventKind::Down(MouseButton::Right)) {
                                // A prompt, the session manager or a pending key
                                // chord owns the screen; a menu opened over it
                                // could not be answered.
                                if input.mode != Mode::Normal || input.has_overlay() {
                                    continue;
                                }
                                chrome.focus =
                                    crate::client::chrome::ChromeFocus::Sidebar { sidebar, panel };
                                let items = chrome.sidebars[sidebar].panels[panel]
                                    .plugin
                                    .context_menu(px, py);
                                chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                input.context_menu = crate::client::context_menu::ContextMenu::open(
                                    items,
                                    (mouse.column, mouse.row),
                                    (tc, tr),
                                );
                                repaint_overlays(
                                    &mut renderer,
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                    (last_cursor_x, last_cursor_y, last_cursor_visible),
                                )?;
                                continue;
                            }
                            let focus_before = chrome.focus;
                            // Only a press moves focus: the wheel and a drag
                            // that merely crosses a panel must not steal it.
                            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                                chrome.focus =
                                    crate::client::chrome::ChromeFocus::Sidebar { sidebar, panel };
                            }
                            let action = chrome.sidebars[sidebar].panels[panel]
                                .plugin
                                .on_mouse(px, py, mouse.kind);
                            // A focus change repaints even when the plugin asks
                            // for nothing -- the panel renders its header
                            // differently focused.
                            let repaint_for_focus = chrome.focus != focus_before
                                && !matches!(action, crate::client::sidebar::PluginAction::Redraw);
                            handle_plugin_action(
                                action,
                                &mut chrome,
                                mgr,
                                &mut renderer,
                                &compositor_theme,
                                focused_pane_rect.as_ref().filter(|_| active_view.is_none()),
                                &mut views,
                                &mut active_view,
                                &mut active_view_id,
                                &mut mouse_grab,
                                &mut last_local_session,
                                &mut current_attached,
                                &mut previous_attached,
                                &mut attach_check,
                                &input,
                                ViewPaint {
                                    whichkey: &whichkey,
                                    theme: &theme,
                                    border_style: &view_border_style,
                                    which_key_position: &which_key_position,
                                    viewport_top,
                                },
                            )
                            .await?;
                            if repaint_for_focus {
                                chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                renderer.flush()?;
                            }
                            continue;
                        }
                        // A press in the content area returns focus there.
                        // Without this, the panel-press focus above is a one-way
                        // door: keys stay in the panel after clicking the terminal.
                        // Mirroring `focused_panel` before leaving is what lets a
                        // later `focus_edge` return to the panel the user was last
                        // on rather than resetting to the first.
                        if matches!(mouse.kind, MouseEventKind::Down(_))
                            && !matches!(chrome.focus, crate::client::chrome::ChromeFocus::Content)
                        {
                            if let crate::client::chrome::ChromeFocus::Sidebar { sidebar, panel } =
                                chrome.focus
                            {
                                chrome.sidebars[sidebar].focused_panel = panel;
                            }
                            chrome.focus = crate::client::chrome::ChromeFocus::Content;
                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                            renderer.flush()?;
                        }
                        // Content-bound: screen -> content coordinates. See
                        // `content_point` for the clamp and for a click on the
                        // client-drawn status bar.
                        let content = chrome.content_rect(tc, tr);
                        let (cx, cy) = popup_local.unwrap_or_else(|| {
                            crate::client::chrome::content_point(
                                content,
                                renderer.server_frame(),
                                tc,
                                tr,
                                mouse.column,
                                mouse.row,
                            )
                        });
                        // Every message below says whose coordinates they are.
                        let popup_flag = popup_local.is_some();
                        match mouse.kind {
                            MouseEventKind::Down(MouseButton::Left)
                                if popup_local.is_none()
                                    && crate::client::chrome::past_the_server_bar(
                                    content,
                                    renderer.server_frame(),
                                    tc,
                                    tr,
                                    mouse.column,
                                    mouse.row,
                                ) =>
                            {
                                // Nothing on the server's bar answers here, and
                                // the clamp would land the press on its last
                                // column, inside the last tab when tabs fill it.
                                // No press also means the release sends nothing.
                                drag_start = None;
                                if popup_dismiss {
                                    dismiss_popup(mgr).await?;
                                }
                            }
                            MouseEventKind::Down(MouseButton::Left) => {
                                log::debug!("mouse: click at ({}, {})", cx, cy);
                                drag_start = Some((cx, cy));
                                // Send click immediately.
                                mgr
                                    .send_foreground(ClientMessage::MouseClick {
                                        x: cx,
                                        y: cy,
                                        pane_id: None,
                                        release: false,
                                        popup: popup_flag,
                                    })
                                    .await?;
                            }
                            MouseEventKind::Drag(MouseButton::Left) => {
                                // Throttle drag events to ~60fps.
                                let now = Instant::now();
                                if now.duration_since(last_drag_send) >= DRAG_THROTTLE {
                                    if let Some((sx, sy)) = drag_start {
                                        mgr
                                            .send_foreground(ClientMessage::MouseDrag {
                                                start_x: sx,
                                                start_y: sy,
                                                end_x: cx,
                                                end_y: cy,
                                                is_final: false,
                                                pane_id: None,
                                                popup: popup_flag,
                                            })
                                            .await?;
                                        last_drag_send = now;
                                    }
                                }
                            }
                            MouseEventKind::Up(MouseButton::Left) => {
                                // Send final drag on release.
                                if let Some((sx, sy)) = drag_start.take() {
                                    if sx != cx || sy != cy {
                                        mgr
                                            .send_foreground(ClientMessage::MouseDrag {
                                                start_x: sx,
                                                start_y: sy,
                                                end_x: cx,
                                                end_y: cy,
                                                is_final: true,
                                                pane_id: None,
                                                popup: popup_flag,
                                            })
                                            .await?;
                                    } else {
                                        // Released where it began: no drag to
                                        // finalize, but a mouse-tracking
                                        // application still needs the button-up
                                        // that follows the press it already got,
                                        // or it latches the button down. (Mirrors
                                        // the view path's release-click.)
                                        mgr
                                            .send_foreground(ClientMessage::MouseClick {
                                                x: cx,
                                                y: cy,
                                                pane_id: None,
                                                release: true,
                                                popup: popup_flag,
                                            })
                                            .await?;
                                    }
                                }
                            }
                            MouseEventKind::ScrollUp => {
                                log::debug!("mouse: scroll up, is_scrolled={}", is_scrolled);
                                if input.mode == Mode::Visual {
                                    // Visual mode is remux's copy-mode: wheel scrolls the
                                    // local copy view and is never forwarded to the app.
                                    if let Some(ref mut vs) = input.visual_state {
                                        vs.scroll_up(3);
                                        scroll_offset = vs.scroll_offset;
                                        // Keep the VisualScroll delta baseline in sync so
                                        // a following cursor-move key doesn't re-send this
                                        // wheel scroll as a bogus delta.
                                        last_visual_scroll = vs.scroll_offset;
                                    }
                                } else {
                                    // Server decides: forward to the app (mouse/alt screen)
                                    // or scroll remux scrollback. It replies with a render
                                    // that re-syncs scroll_offset/is_scrolled.
                                    mgr.send_foreground(ClientMessage::MouseScroll {
                                        x: cx,
                                        y: cy,
                                        up: true,
                                        popup: popup_flag,
                                    })
                                    .await?;
                                }
                            }
                            MouseEventKind::ScrollDown => {
                                log::debug!("mouse: scroll down, is_scrolled={}", is_scrolled);
                                if input.mode == Mode::Visual {
                                    // Visual mode is remux's copy-mode: wheel scrolls the
                                    // local copy view and is never forwarded to the app.
                                    if let Some(ref mut vs) = input.visual_state {
                                        vs.scroll_down(3);
                                        scroll_offset = vs.scroll_offset;
                                        // Keep the VisualScroll delta baseline in sync so
                                        // a following cursor-move key doesn't re-send this
                                        // wheel scroll as a bogus delta.
                                        last_visual_scroll = vs.scroll_offset;
                                    }
                                } else {
                                    // Server decides: forward to the app (mouse/alt screen)
                                    // or scroll remux scrollback. It replies with a render
                                    // that re-syncs scroll_offset/is_scrolled.
                                    mgr.send_foreground(ClientMessage::MouseScroll {
                                        x: cx,
                                        y: cy,
                                        up: false,
                                        popup: popup_flag,
                                    })
                                    .await?;
                                }
                            }
                            MouseEventKind::Down(MouseButton::Right)
                                if popup_local.is_some()
                                    || !crate::client::chrome::past_the_server_bar(
                                        content,
                                        renderer.server_frame(),
                                        tc,
                                        tr,
                                        mouse.column,
                                        mouse.row,
                                    ) =>
                            {
                                let force_menu = menu_forced(mouse.modifiers, menu_modifier);
                                log::debug!(
                                    "mouse: right press at ({cx}, {cy}) modifiers={:?} force_menu={force_menu}",
                                    mouse.modifiers
                                );
                                right_down = Some(force_menu);
                                mgr.send_foreground(ClientMessage::RightClick {
                                    x: cx,
                                    y: cy,
                                    release: false,
                                    popup: popup_flag,
                                    force_menu,
                                    pane_id: None,
                                })
                                .await?;
                            }
                            MouseEventKind::Up(MouseButton::Right) if right_down.is_some() => {
                                let force_menu = right_down.take().unwrap_or(false);
                                mgr.send_foreground(ClientMessage::RightClick {
                                    x: cx,
                                    y: cy,
                                    release: true,
                                    popup: popup_flag,
                                    force_menu,
                                    pane_id: None,
                                })
                                .await?;
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(crossterm::event::Event::Resize(new_cols, new_rows))) => {
                        log::debug!("resize: {}x{}", new_cols, new_rows);
                        if let Some(drag) = resize_drag.take() {
                            mouse_grab = None;
                            finish_resize_drag(sidebar_apply!(), drag, "terminal resize").await?;
                        }
                        // The menu was placed for the old size, and the repaint
                        // below would leave it half drawn.
                        input.context_menu = None;
                        renderer.resize(new_cols, new_rows);
                        // `resize` reallocated the front buffer and reset the
                        // content size to the whole terminal, but deliberately
                        // left the origin alone: re-point BOTH at the new
                        // content rect before anything paints.
                        let content = chrome.content_rect(new_cols, new_rows);
                        sync_content_rect(&mut renderer, &chrome, &content);
                        mgr.send_foreground(ClientMessage::Resize { cols: content.width, rows: content.height }).await?;
                        // The panels have to be re-laid for the new terminal;
                        // the server frame that answers the Resize repaints only
                        // the content columns. A live view repaints them itself
                        // (`paint_view` ends with `chrome.paint`), so painting
                        // here would just be the same work twice.
                        if active_view.is_none() {
                            chrome.paint(&mut renderer, new_cols, new_rows, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                            renderer.flush()?;
                        }
                        // A live view owns the screen; recomposite it at the new
                        // size so it doesn't stay blank until the next snapshot.
                        // Every cell's rect changed with the terminal, so re-demand
                        // first: the cells' panes must follow the new cell sizes
                        // (the other geometry changes -- layout/resize/move/zoom --
                        // arrive as `ViewList` and re-subscribe there).
                        if let Some(av) = active_view {
                            subscribe_view_cells(mgr, &chrome, &renderer, &mut views[av], &view_border_style).await?;
                            paint_view(
                                &mut renderer,
                                &chrome,
                                &views[av],
                                &input,
                                &whichkey,
                                &theme,
                                &compositor_theme,
                                &view_border_style,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                        }
                    }
                    Some(Ok(crossterm::event::Event::Paste(text))) => {
                        // An open menu is modal: a paste is not for the pane
                        // behind it.
                        if input.context_menu.is_some() {
                            continue;
                        }
                        // Bracketed paste is a SEPARATE crossterm event, so it never
                        // passes the key routing above: without this guard a focused
                        // sidebar would have Ctrl-Shift-V typed into the shell behind
                        // it, which is the one path by which input reaches the server
                        // while a panel owns the keyboard. Dropped rather than routed
                        // -- a plugin paste hook belongs to the plugin tasks.
                        let (tc, tr) = renderer.size();
                        if chrome.focused_panel(tc, tr).is_some() {
                            log::debug!(
                                "sidebar: dropping a {}-byte paste -- a panel has focus",
                                text.len()
                            );
                            continue;
                        }
                        // Mirrored on a tab, the text goes out unwrapped: each
                        // receiving pane has its own 2004 flag, so the server
                        // wraps it once per pane.
                        // Only in Normal mode with no overlay up: otherwise a
                        // paste belongs to that mode or the focused pane, as
                        // with mirror off.
                        let mirror_paste = input.mirror_reaches_panes();
                        if active_view.is_none() && mirror_paste {
                            if let Some(MirrorScope::Tab { conn }) = &mirror_scope {
                                // Logged and dropped like `end_mirror`'s send: a
                                // paste must never end the client.
                                if let Err(e) = mgr.send(conn, ClientMessage::Paste { data: text.into_bytes() }).await {
                                    log::warn!("mirror: paste to {conn:?} failed: {e}");
                                }
                                continue;
                            }
                        }
                        // Mirrored in a View, every cell's pane gets the text as
                        // a `PasteToPane`, wrapped by the server that owns it.
                        if let Some(av) = active_view.filter(|_| mirror_paste && mirrors_view(mirror_scope.as_ref(), active_view_id)) {
                            if send_to_view_cells(mgr, &mut views[av], text.as_bytes(), true, "paste").await {
                                paint_view(
                                    &mut renderer,
                                    &chrome,
                                    &views[av],
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &compositor_theme,
                                    &view_border_style,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            }
                            continue;
                        }
                        // Bracketed paste is a HANDSHAKE: the markers go out only
                        // to a pane that asked for them with `CSI ? 2004 h`. remux
                        // used to wrap unconditionally, so a raw-mode reader that
                        // never asked got 12 bytes of garbage around the text --
                        // vim read the leading `ESC` as Escape and ran `[200~` as
                        // normal-mode commands.
                        //
                        // WHICH pane's flag decides depends on where the bytes are
                        // about to go, exactly as DECCKM does for a keystroke: a
                        // live view routes to the focused CELL by identity
                        // (`send_to_focused_cell` below), so that cell's pane
                        // answers; otherwise the foreground pane does. A cell with
                        // no snapshot yet has told us nothing, so it falls back to
                        // wrapping -- "unknown" means "behave as remux did before"
                        // everywhere in this feature, here as on the wire.
                        let wrap = match active_view.map(|av| &views[av]) {
                            Some(v) => v
                                .cells
                                .get(v.focused)
                                .and_then(|c| c.snapshot.as_ref())
                                .map(|s| s.bracketed_paste)
                                .unwrap_or(true),
                            None => input.bracketed_paste,
                        };
                        let data = crate::protocol::bracketed_paste(text.as_bytes(), wrap);
                        if let Some(av) = active_view {
                            // A client showing a view is DETACHED, so a paste sent
                            // to the foreground would be dropped by the server.
                            // Route it to the focused cell's pane by identity,
                            // exactly as a keystroke is.
                            if send_to_focused_cell(mgr, &mut views[av], data, "paste")
                                .await
                            {
                                paint_view(
                                    &mut renderer,
                                    &chrome,
                                    &views[av],
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &compositor_theme,
                                    &view_border_style,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            }
                        } else {
                            mgr.send_foreground(ClientMessage::Input { data }).await?;
                        }
                    }
                    Some(Err(e)) => {
                        log::error!("Event error: {}", e);
                    }
                    None => break,
                    _ => {}
                }
            }
            // Server messages
            maybe_incoming = mgr.recv() => {
                // Decode the routed message and its source connection. A `Closed`
                // is handled here (foreground-drop fallback / background cleanup);
                // otherwise we get the source id and an owned `ServerMessage`.
                let incoming = match maybe_incoming {
                    Some(i) => i,
                    // Every connection (including local) is gone — nothing left to
                    // drive the loop.
                    None => return Ok(()),
                };
                let (src, msg) = match incoming {
                    Incoming::Message(src, m) => (src, Some(m)),
                    // A lazy dial started for a view cell on a remote this
                    // terminal had not connected (see `subscribe_view_cells`)
                    // finished. Adopt or fail it, then re-subscribe the displayed
                    // view so the cell starts streaming (or shows the honest
                    // `not connected` label the failed state now yields).
                    Incoming::RemoteDialed(name, result) => {
                        let connected = mgr.finish_remote_dial(&name, result);
                        log::debug!("srv: RemoteDialed '{name}' connected={connected}");
                        verify_view_cells(mgr, &mut verifier, &raw_view_infos).await?;
                        if let Some(av) = active_view {
                            subscribe_view_cells(mgr, &chrome, &renderer, &mut views[av], &view_border_style).await?;
                            paint_view(
                                &mut renderer,
                                &chrome,
                                &views[av],
                                &input,
                                &whichkey,
                                &theme,
                                &compositor_theme,
                                &view_border_style,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                        }
                        continue;
                    }
                    Incoming::Closed(src, generation) => {
                        // Read before the drop handling, which moves the
                        // generation on. A superseded transport's `Closed` says
                        // nothing about the remote's current connection.
                        let current = mgr.is_current_generation(&src, generation);
                        if current {
                            if let Some(p) = pending_lookup.take_if(|p| p.conn == src) {
                                log::warn!("{}: dropped, {:?} closed", p.purpose.tag(), p.conn);
                                if show_view_notice(&mut input, active_view.map(|av| &views[av]), not_connected_notice(p.purpose, &p.conn)) {
                                    repaint_active_view!();
                                }
                            }
                        }
                        if current
                            && matches!(&mirror_scope, Some(MirrorScope::Tab { conn }) if *conn == src)
                        {
                            end_mirror("connection closed", &mut input, &mut mirror_scope, &mut mirror_seqs, mgr).await;
                        }
                        match handle_connection_drop(
                            &src,
                            generation,
                            DropCtx {
                                mgr,
                                renderer: &mut renderer,
                                chrome: &mut chrome,
                                views: &mut views,
                                active_view: &mut active_view,
                                input: &mut input,
                                whichkey: &whichkey,
                                theme: &theme,
                                compositor_theme: &compositor_theme,
                                view_border_style: &view_border_style,
                                which_key_position: &which_key_position,
                                viewport_top,
                                focused_pane_rect: focused_pane_rect.as_ref(),
                                last_local_session: &last_local_session,
                                attach_check: &mut attach_check,
                                creating_session: &mut creating_session,
                                live_sessions: &mut live_sessions,
                                move_follow: &mut move_follow,
                                wants_session_tree,
                                wants_agents,
                            },
                        )
                        .await?
                        {
                            AfterDrop::ExitClient => return Ok(()),
                            AfterDrop::Continue => {
                                if let (ConnId::Remote(remote), true) = (&src, current) {
                                    verifier.connection_closed(remote);
                                    verify_view_cells(mgr, &mut verifier, &raw_view_infos).await?;
                                }
                                continue;
                            }
                        }
                    }
                };
                // Background connections' renders are dropped: only the foreground
                // streams to the screen. This preserves the tuned render hot path.
                if matches!(
                    msg,
                    Some(ServerMessage::FullRender { .. })
                        | Some(ServerMessage::RenderDiff { .. })
                        | Some(ServerMessage::ScrollRender { .. })
                ) && !mgr.is_foreground(&src)
                {
                    continue;
                }
                match msg {
                    Some(ServerMessage::FullRender { cells, cursor_x, cursor_y, cursor_visible, cursor_style, focused_pane_rect: fpr, application_cursor_keys: ack, bracketed_paste: bp, viewport_top: so, scroll_offset: srv_so, status, popup: popup_layer, live_popups, float_zoom: frame_float_zoom }) => {
                        float_zoom = frame_float_zoom;
                        log::debug!("srv: FullRender rows={} cols={} cursor=({},{}) visible={} viewport_top={} scroll_offset={}",
                            cells.len(), if cells.is_empty() { 0 } else { cells[0].len() }, cursor_x, cursor_y, cursor_visible, so, srv_so);
                        // The popup layer first, so the frame below skips the
                        // cells the box covers. A View owns the screen, so it
                        // shows no box.
                        let frame_session = frame_attached(&current_attached, status.as_ref());
                        popup.prune(&popup_key(&frame_session), &live_popups);
                        let popup_frame = if active_view.is_none() {
                            sync_popup(popup_layer, &mut popup, &chrome, &mut renderer, &frame_session, &compositor_theme)?
                        } else {
                            renderer.clear_popup();
                            None
                        };
                        // While the layer is up it owns the focused pane rect
                        // and the cursor: the server reports neither.
                        focused_pane_rect = popup_frame.as_ref().map(|f| f.focused_pane_rect).or(fpr);
                        input.application_cursor_keys = ack;
                        input.bracketed_paste = bp;
                        scroll_offset = so;
                        // Server render is authoritative for the viewport top;
                        // keep the dedicated highlight coordinate in sync.
                        viewport_top = so;
                        is_scrolled = srv_so > 0;
                        let (cursor_x, cursor_y, cursor_visible, cursor_style) =
                            popup_frame.as_ref().map_or((cursor_x, cursor_y, cursor_visible, cursor_style), |f| f.cursor);
                        last_cursor_x = cursor_x;
                        last_cursor_y = cursor_y;
                        last_cursor_visible = cursor_visible;
                        server_status = status;
                        // A View owns the screen while active: keep all the
                        // bookkeeping, the frame's size included, so state is
                        // fresh when the view closes, but skip painting the
                        // server's frame.
                        renderer.note_server_frame(&cells);
                        if active_view.is_none() {
                            renderer.render_full(&cells, cursor_x, cursor_y, cursor_visible, cursor_style)?;
                            // Panels write INTO the front buffer, so this
                            // is idempotent and cheap next to a frame. It is
                            // needed because a server frame repaints only the
                            // content columns, while a `resize` reallocates
                            // the whole buffer. Laid out against the size the
                            // front buffer was allocated for -- a fresh
                            // `terminal::size()` disagrees with it between a
                            // SIGWINCH and the `Resize` event.
                            let (tc, tr) = renderer.size();
                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                            paint_server_status_bar(&mut renderer, &chrome, server_status.as_ref(), &compositor_theme)?;
                            relay_overlays(
                                &mut renderer,
                                &input,
                                &whichkey,
                                &theme,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                            renderer.flush()?;
                        }
                    }
                    Some(ServerMessage::RenderDiff { changes, cursor_x, cursor_y, cursor_visible, cursor_style, focused_pane_rect: fpr, application_cursor_keys: ack, bracketed_paste: bp, viewport_top: so, scroll_offset: srv_so, status, popup: popup_layer, live_popups, float_zoom: frame_float_zoom }) => {
                        float_zoom = frame_float_zoom;
                        log::debug!("srv: RenderDiff changes={} cursor=({},{}) viewport_top={} scroll_offset={}", changes.len(), cursor_x, cursor_y, so, srv_so);
                        // See the FullRender arm: the popup layer goes first.
                        let frame_session = frame_attached(&current_attached, status.as_ref());
                        popup.prune(&popup_key(&frame_session), &live_popups);
                        let popup_frame = if active_view.is_none() {
                            sync_popup(popup_layer, &mut popup, &chrome, &mut renderer, &frame_session, &compositor_theme)?
                        } else {
                            renderer.clear_popup();
                            None
                        };
                        focused_pane_rect = popup_frame.as_ref().map(|f| f.focused_pane_rect).or(fpr);
                        input.application_cursor_keys = ack;
                        input.bracketed_paste = bp;
                        scroll_offset = so;
                        // Server render is authoritative for the viewport top;
                        // keep the dedicated highlight coordinate in sync.
                        viewport_top = so;
                        is_scrolled = srv_so > 0;
                        let (cursor_x, cursor_y, cursor_visible, cursor_style) =
                            popup_frame.as_ref().map_or((cursor_x, cursor_y, cursor_visible, cursor_style), |f| f.cursor);
                        last_cursor_x = cursor_x;
                        last_cursor_y = cursor_y;
                        last_cursor_visible = cursor_visible;
                        server_status = status;
                        // See the FullRender arm: a View suppresses the paint.
                        if active_view.is_none() {
                            renderer.render_diff(&changes, cursor_x, cursor_y, cursor_visible, cursor_style)?;
                            // Panels write INTO the front buffer, so this
                            // is idempotent and cheap next to a frame. It is
                            // needed because a server frame repaints only the
                            // content columns, while a `resize` reallocates
                            // the whole buffer. Laid out against the size the
                            // front buffer was allocated for -- a fresh
                            // `terminal::size()` disagrees with it between a
                            // SIGWINCH and the `Resize` event.
                            let (tc, tr) = renderer.size();
                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                            paint_server_status_bar(&mut renderer, &chrome, server_status.as_ref(), &compositor_theme)?;
                            relay_overlays(
                                &mut renderer,
                                &input,
                                &whichkey,
                                &theme,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                            renderer.flush()?;
                        }
                    }
                    Some(ServerMessage::ScrollRender { pane_x, pane_y, pane_width, pane_height, delta, new_rows, cursor_x, cursor_y, cursor_visible, cursor_style, focused_pane_rect: fpr, application_cursor_keys: ack, bracketed_paste: bp, viewport_top: so, scroll_offset: srv_so }) => {
                        log::debug!("srv: ScrollRender delta={} pane=({},{} {}x{}) viewport_top={} scroll_offset={}", delta, pane_x, pane_y, pane_width, pane_height, so, srv_so);
                        focused_pane_rect = fpr;
                        input.application_cursor_keys = ack;
                        input.bracketed_paste = bp;
                        scroll_offset = so;
                        // Server render is authoritative for the viewport top;
                        // keep the dedicated highlight coordinate in sync.
                        viewport_top = so;
                        is_scrolled = srv_so > 0;
                        last_cursor_x = cursor_x;
                        last_cursor_y = cursor_y;
                        last_cursor_visible = cursor_visible;
                        // See the FullRender arm: a View suppresses the paint.
                        if active_view.is_none() {
                            renderer.render_scroll(pane_x, pane_y, pane_width, pane_height, delta, &new_rows, cursor_x, cursor_y, cursor_visible, cursor_style)?;
                            // Panels write INTO the front buffer, so this
                            // is idempotent and cheap next to a frame. It is
                            // needed because a server frame repaints only the
                            // content columns, while a `resize` reallocates
                            // the whole buffer. Laid out against the size the
                            // front buffer was allocated for -- a fresh
                            // `terminal::size()` disagrees with it between a
                            // SIGWINCH and the `Resize` event.
                            let (tc, tr) = renderer.size();
                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                            relay_overlays(
                                &mut renderer,
                                &input,
                                &whichkey,
                                &theme,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                            renderer.flush()?;
                        }
                    }
                    Some(ServerMessage::SessionList { sessions }) => {
                        log::debug!("received session list with {} sessions", sessions.len());
                        let live: Vec<String> = sessions.into_iter().map(|s| s.name).collect();
                        reconcile_session_names(
                            &src,
                            &live,
                            None,
                            creating_session.as_ref(),
                            &mut current_attached,
                            &mut previous_attached,
                            &mut last_local_session,
                        );
                        match attach_check.take_if(|check| *check.conn() == src) {
                            Some(AttachCheck::LocalFallback) => {
                                // A dropped remote can leave the manager open, and
                                // it is the one place a user can reconnect from, so
                                // it stays, over a local session if there is one.
                                let manager_open = input.session_manager.is_some();
                                if live.is_empty() && !manager_open {
                                    // No local sessions to fall back to -- exit.
                                    break;
                                }
                                // Prefer the last local session we were on if it still
                                // exists; otherwise take the first available one.
                                let target = last_local_session
                                    .as_ref()
                                    .filter(|name| live.contains(name))
                                    .or(live.first())
                                    .cloned();
                                if let Some(target) = target {
                                    if !manager_open {
                                        input.mode = Mode::Normal;
                                        renderer.clear_overlay()?;
                                        renderer.flush()?;
                                    }
                                    // Standard switch dance (mirrors the session-manager
                                    // SwitchSession path) targeting the local server.
                                    let content = content_rect_now(&chrome)?;
                                    switch_to_server(mgr, &mut renderer, &ConnId::Local, content).await?;
                                    mgr.send(&ConnId::Local, ClientMessage::Attach {
                                        session_name: target.clone(),
                                    }).await?;
                                    if !manager_open {
                                        mgr.send(&ConnId::Local, ClientMessage::ModeChanged {
                                            mode: "NORMAL".to_string(),
                                        }).await?;
                                    }
                                    last_local_session = Some(target.clone());
                                    record_switch(&mut current_attached, &mut previous_attached, ConnId::Local, target);
                                }
                            }
                            // A view entered, or a switch made, since the exit has
                            // settled what is on screen.
                            Some(AttachCheck::ViewExit { .. })
                                if active_view.is_none()
                                    && mgr.is_foreground(&src)
                                    && current_attached
                                        .as_ref()
                                        .is_some_and(|(conn, session)| *conn == src && !live.contains(session)) =>
                            {
                                if let Some(target) = live.first().cloned() {
                                    reconcile_session_names(
                                        &src,
                                        &live,
                                        Some(&target),
                                        creating_session.as_ref(),
                                        &mut current_attached,
                                        &mut previous_attached,
                                        &mut last_local_session,
                                    );
                                    mgr.send(&src, ClientMessage::Attach { session_name: target }).await?;
                                    let content = content_rect_now(&chrome)?;
                                    mgr.send(&src, ClientMessage::Resize {
                                        cols: content.width,
                                        rows: content.height,
                                    }).await?;
                                } else if src != ConnId::Local && mgr.connected_ids().contains(&ConnId::Local) {
                                    attach_check = Some(AttachCheck::LocalFallback);
                                    mgr.send(&ConnId::Local, ClientMessage::ListSessions).await?;
                                } else {
                                    // Nothing is left to show, as when the last
                                    // session of the foreground server goes.
                                    break;
                                }
                            }
                            // Reconciling above cleared a target that is gone, and
                            // a switch made since replaced it.
                            Some(AttachCheck::SwitchLast { conn, session })
                                if previous_attached
                                    .as_ref()
                                    .is_some_and(|(c, s)| *c == conn && *s == session) =>
                            {
                                switch_to_target(
                                    mgr,
                                    &mut renderer,
                                    &mut chrome,
                                    &views,
                                    &mut active_view,
                                    &mut active_view_id,
                                    &mut mouse_grab,
                                    &mut last_local_session,
                                    &mut current_attached,
                                    &mut previous_attached,
                                    JumpTarget::Session { conn, session },
                                )
                                .await?;
                            }
                            Some(AttachCheck::SwitchedLast { conn, session }) => {
                                let stayed = stayed_after_refused_switch(
                                    &conn,
                                    &session,
                                    &live,
                                    &current_attached,
                                    &previous_attached,
                                );
                                if let Some(stayed) = stayed {
                                    reconcile_session_names(
                                        &conn,
                                        &live,
                                        Some(&stayed),
                                        creating_session.as_ref(),
                                        &mut current_attached,
                                        &mut previous_attached,
                                        &mut last_local_session,
                                    );
                                }
                            }
                            Some(AttachCheck::Jump { target, then, origin_view }) => match settle_jump(target.session(), origin_view, active_view_id, &live) {
                                JumpSettle::ViewChanged => {
                                    log::info!("jump to {target:?}: dropped, the view changed");
                                }
                                JumpSettle::Switch => {
                                    let conn = target.conn().clone();
                                    chrome.leave_sidebar();
                                    switch_to_target(
                                        mgr,
                                        &mut renderer,
                                        &mut chrome,
                                        &views,
                                        &mut active_view,
                                        &mut active_view_id,
                                        &mut mouse_grab,
                                        &mut last_local_session,
                                        &mut current_attached,
                                        &mut previous_attached,
                                        target,
                                    )
                                    .await?;
                                    if let Some(cmd) = then {
                                        mgr.send(&conn, ClientMessage::Command(cmd)).await?;
                                    }
                                }
                                JumpSettle::SessionGone => {
                                    log::info!("jump to {target:?}: dropped, the session is gone");
                                    let text = format!("jump: session {} is gone", target.session());
                                    if show_view_notice(&mut input, active_view.map(|av| &views[av]), text) {
                                        repaint_active_view!();
                                    }
                                }
                            },
                            Some(AttachCheck::Jumped { conn, session, before }) => {
                                let refused = !live.contains(&session)
                                    && current_attached
                                        .as_ref()
                                        .is_some_and(|(c, s)| *c == conn && *s == session);
                                if refused {
                                    log::info!("jump to {session:?} on {conn:?} was refused; names restored");
                                    let SessionNames { current, previous, last_local } = *before;
                                    current_attached = current;
                                    previous_attached = previous;
                                    last_local_session = last_local;
                                    reconcile_session_names(
                                        &conn,
                                        &live,
                                        None,
                                        creating_session.as_ref(),
                                        &mut current_attached,
                                        &mut previous_attached,
                                        &mut last_local_session,
                                    );
                                }
                            }
                            Some(AttachCheck::ViewExit { .. } | AttachCheck::SwitchLast { .. }) | None => {}
                        }
                    }
                    Some(ServerMessage::Error { message, .. }) => {
                        log::error!("Server error: {}", message);
                        if creating_session.as_ref().is_some_and(|c| refuses_creation(c, &src, &message)) {
                            creating_session = None;
                        }
                    }
                    Some(ServerMessage::ContextMenu { x, y, target }) => {
                        // A modal prompt, a view or an open session manager owns
                        // the screen; a menu opened over it could not be
                        // answered.
                        if active_view.is_none() && input.mode == Mode::Normal && !input.has_overlay() {
                            let items = crate::client::context_menu::items_for(&target, &|action| {
                                input.binding_hint(action)
                            });
                            let (tc, tr) = renderer.size();
                            let content = chrome.content_rect(tc, tr);
                            let anchor = (content.x.saturating_add(x), content.y.saturating_add(y));
                            input.context_menu =
                                crate::client::context_menu::ContextMenu::open(items, anchor, (tc, tr));
                            repaint_overlays(
                                &mut renderer,
                                &input,
                                &whichkey,
                                &theme,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                                (last_cursor_x, last_cursor_y, last_cursor_visible),
                            )?;
                        }
                    }
                    // The cell's server says its application did not take the
                    // press. The menu opens only for the press this client
                    // asked about, on the View and cell still on screen.
                    Some(ServerMessage::PaneRightUnclaimed { pane_id, x, y }) => {
                        let on_screen = active_view.map(|av| &views[av]);
                        let verdict = unclaimed_target(view_right.as_ref(), &src, pane_id, (x, y), on_screen, Instant::now());
                        let asked = if verdict == Unclaimed::NotAsked { None } else { view_right.take() };
                        match (verdict, asked, active_view) {
                            (Unclaimed::Open { cell }, Some(a), Some(av)) if view_menu_gate(&input) => {
                                let (tc, tr) = renderer.size();
                                open_view_cell_menu(&mut input, mgr, &views[av], cell, a.at, (tc, tr));
                                repaint_active_view!();
                            }
                            (Unclaimed::Open { .. }, _, _) => {
                                log::debug!("view menu: unclaimed right press on pane {pane_id} dropped, a mode or an overlay owns the screen");
                            }
                            (other, _, _) => {
                                log::debug!("view menu: unclaimed right press on pane {pane_id} from {src:?} dropped, {}", other.why());
                            }
                        }
                    }
                    Some(ServerMessage::CopyToClipboard { data }) => {
                        if let Err(e) = copy_to_clipboard(&data) {
                            log::error!("Failed to copy to clipboard: {}", e);
                        }
                    }
                    Some(ServerMessage::ScrollbackContent { lines }) => {
                        log::debug!("srv: ScrollbackContent line_count={}", lines.len());
                        // Data captured for a Search -> Visual transition once the
                        // search-state borrow below is released.
                        let mut enter_visual_at_match: Option<SearchToVisual> = None;
                        if input.pending_editor_open {
                            input.pending_editor_open = false;
                            let content = lines.join("\n");
                            // Temporarily restore terminal for editor
                            restore_terminal()?;
                            if let Err(e) = crate::client::editor::open_in_editor(&content) {
                                log::error!("Failed to open editor: {}", e);
                            }
                            setup_terminal()?;
                            // Re-send resize in case terminal changed
                            let (cols, rows) = crossterm::terminal::size()?;
                            renderer.resize(cols, rows);
                            // See the resize arm: origin and content size move
                            // together, and `resize` only moves one of them.
                            // A live view goes through the content rect like
                            // everything else -- see `content_rect_now`. This is
                            // not reachable with a view up today (`enter_view`
                            // detaches, and the server answers `RequestScrollback`
                            // only for an attached client), but the rect must not
                            // be the one place that still disagrees.
                            let content = chrome.content_rect(cols, rows);
                            sync_content_rect(&mut renderer, &chrome, &content);
                            mgr.send_foreground(ClientMessage::Resize { cols: content.width, rows: content.height }).await?;
                            if active_view.is_none() {
                                chrome.paint(&mut renderer, cols, rows, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                renderer.flush()?;
                            }
                        } else if let Some(ref mut ss) = input.search_state {
                            if let Some(ref query) = ss.confirmed_query {
                                let pane_height = focused_pane_rect
                                    .map(|pr| pr.height as usize)
                                    .unwrap_or(24);

                                ss.scrollback_line_count = lines.len();
                                ss.matches = crate::client::input::SearchState::compute_matches(&lines, query);

                                // Search behaves like scrollback: land on the
                                // bottom-most (most recent) match. From there,
                                // 'n' moves up (older) and 'p' moves down (newer).
                                ss.current_match = ss.matches.len().saturating_sub(1);

                                // Send search info to server.
                                mgr.send_foreground(ClientMessage::SearchInfo {
                                    current: ss.current_match,
                                    total: ss.matches.len(),
                                }).await?;

                                // Scroll to the current match if it's not in the visible area.
                                if !ss.matches.is_empty() {
                                    let (match_line, _) = ss.matches[ss.current_match];
                                    let visible_top = scroll_offset;
                                    let visible_bottom = scroll_offset + pane_height;

                                    if match_line < visible_top || match_line >= visible_bottom {
                                        // Scroll to center the match
                                        let target_vt = match_line.saturating_sub(pane_height / 2);
                                        let delta = scroll_offset as i32 - target_vt as i32;
                                        scroll_offset = target_vt;
                                        is_scrolled = true;
                                        if delta != 0 {
                                            mgr.send_foreground(ClientMessage::ScrollDelta { delta }).await?;
                                        }
                                    }
                                }

                                // If we found a match, capture the data needed to
                                // switch into Visual mode at the match (applied
                                // below, after the search-state borrow is dropped).
                                if !ss.matches.is_empty() {
                                    let (match_line, match_col) = ss.matches[ss.current_match];
                                    enter_visual_at_match = Some(SearchToVisual {
                                        matches: ss.matches.clone(),
                                        current_match: ss.current_match,
                                        total_lines: ss.scrollback_line_count,
                                        match_line,
                                        match_col,
                                    });
                                }

                                // Render highlights at current display offset (0 if at bottom,
                                // or wherever the server has scrolled to).
                                // NOTE: Don't render highlights here — the server will send a
                                // render response (FullRender/ScrollRender) which triggers the
                                // overlay re-render with correct positions. Just render the prompt.
                                let match_info = if ss.matches.is_empty() {
                                    None
                                } else {
                                    Some((ss.current_match, ss.matches.len()))
                                };
                                let q = query.clone();
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.render_search_prompt(&q, ss.phase, match_info, c, r)?;
                                renderer.flush()?;
                            }
                        }

                        // Search found a match: leave the user in Visual mode at
                        // the match so they can hjkl-move and select around it.
                        // search_state is kept alongside so the all-match highlight
                        // and prompt keep rendering; n/p/N keep both indices in sync.
                        if let Some(SearchToVisual {
                            matches,
                            current_match,
                            total_lines,
                            match_line,
                            match_col,
                        }) = enter_visual_at_match
                        {
                            let match_total = matches.len();
                            let mut vs = crate::client::input::VisualState::new(
                                focused_pane_rect.map(|pr| pr.height as usize).unwrap_or(24),
                                total_lines,
                            );
                            if let Some(pr) = focused_pane_rect {
                                vs.visible_rows = pr.height as usize;
                                vs.visible_cols = pr.width as usize;
                                vs.pane_offset_x = pr.x;
                                vs.pane_offset_y = pr.y;
                            }
                            vs.total_lines = total_lines.max(vs.visible_rows);
                            vs.search_matches = matches;
                            vs.current_match = current_match;
                            // vs.scroll_offset is lines-from-bottom (used by its own
                            // selection math); scroll_offset here is viewport_top.
                            vs.scroll_offset = vs
                                .total_lines
                                .saturating_sub(vs.visible_rows + scroll_offset);
                            // Cursor is pane-relative: row = line - viewport_top.
                            vs.cursor_row = match_line
                                .saturating_sub(scroll_offset)
                                .min(vs.visible_rows.saturating_sub(1));
                            vs.cursor_col = match_col.min(vs.visible_cols.saturating_sub(1));
                            input.visual_state = Some(vs);
                            // Baseline the VisualScroll delta tracker to the landing
                            // position so the first cursor move (in view) yields delta 0
                            // instead of a bogus jump. This is the off-screen-match fix.
                            if let Some(ref vs) = input.visual_state {
                                last_visual_scroll = vs.scroll_offset;
                            }
                            input.mode = Mode::Visual;
                            // Notify the server (also triggers a fresh frame that
                            // repaints the visual overlay at the match).
                            mgr.send_foreground(ClientMessage::ModeChanged {
                                mode: "VISUAL".to_string(),
                            })
                            .await?;
                            // Re-assert the match count (ModeChanged clears the
                            // server-side search info for non-SEARCH modes).
                            mgr.send_foreground(ClientMessage::SearchInfo {
                                current: current_match,
                                total: match_total,
                            })
                            .await?;
                        }
                    }
                    Some(ServerMessage::AgentList { agents, detection_supported }) => {
                        log::debug!(
                            "srv: AgentList src={:?} agents={} supported={}",
                            src, agents.len(), detection_supported
                        );
                        agent_roster.apply(&src, &agents, detection_supported);
                        for n in notifier.observe(&src, &agents, std::time::Instant::now()) {
                            crate::client::notify::deliver(&n, notifier.config());
                        }
                        let switcher_open = input.agent_switch.is_some();
                        if let Some(sw) = input.agent_switch.as_mut() {
                            sw.apply_agents(&src, &agents, detection_supported);
                        }
                        if wants_agents {
                            chrome.broadcast(&crate::client::sidebar::PluginEvent::Agents {
                                conn: src.clone(),
                                agents,
                                supported: detection_supported,
                            });
                        }
                        if wants_agents || switcher_open {
                            // Repaint exactly as the session tree's arm does:
                            // over a live view `paint_view` ends with
                            // `chrome.paint`, so it is the one that has to run.
                            if let Some(av) = active_view {
                                paint_view(
                                    &mut renderer,
                                    &chrome,
                                    &views[av],
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &compositor_theme,
                                    &view_border_style,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            } else {
                                let (tc, tr) = renderer.size();
                                // The switcher is an overlay, outside the front
                                // buffer: a shorter list would leave the old
                                // popup's last rows on screen.
                                if switcher_open {
                                    renderer.clear_overlay()?;
                                }
                                chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref())?;
                                relay_overlays(
                                    &mut renderer,
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            }
                            renderer.flush()?;
                        }
                    }
                    Some(ServerMessage::QuotaReport { providers }) => {
                        log::debug!(
                            "srv: QuotaReport src={:?} providers={}",
                            src,
                            providers.len()
                        );
                        if let Some(event) = quota_event(&src, providers, &mgr.connected_ids()) {
                            chrome.broadcast(&event);
                            repaint_panels!();
                        }
                    }
                    Some(ServerMessage::DirectoryListing { path, entries, error, truncated, home }) => {
                        log::debug!(
                            "srv: DirectoryListing src={:?} path={:?} entries={} error={:?} truncated={}",
                            src, path, entries.len(), error, truncated
                        );
                        // Unguarded by any `wants_*` flag: a listing arrives
                        // only in answer to a request, and only a `files` panel
                        // makes one. Broadcast rather than addressed -- the
                        // panel claims it by `(conn, path)`; see
                        // `PluginEvent::DirectoryListing`.
                        chrome.broadcast(&crate::client::sidebar::PluginEvent::DirectoryListing {
                            conn: src.clone(),
                            path,
                            entries,
                            error,
                            truncated,
                            home,
                        });
                        // Repainted exactly as the agent-list and session-tree
                        // arms do: over a live view `paint_view` ends with
                        // `chrome.paint`, so it is the one that has to run.
                        if let Some(av) = active_view {
                            paint_view(
                                &mut renderer,
                                &chrome,
                                &views[av],
                                &input,
                                &whichkey,
                                &theme,
                                &compositor_theme,
                                &view_border_style,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                        } else {
                            let (tc, tr) = renderer.size();
                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref())?;
                            relay_overlays(
                                &mut renderer,
                                &input,
                                &whichkey,
                                &theme,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                        }
                        renderer.flush()?;
                    }
                    Some(ServerMessage::SessionTree { folders, unfiled, dormant, dormant_panes, state_id }) => {
                        log::debug!("srv: SessionTree src={:?} folders={} unfiled={} dormant={}", src, folders.len(), unfiled.len(), dormant.len());
                        if let ConnId::Remote(remote) = &src {
                            match &state_id {
                                Some(id) => remote_state_ids.insert(remote.clone(), id.clone()),
                                None => remote_state_ids.remove(remote),
                            };
                            let tree = crate::client::view_verify::RemoteTree::from_tree(&folders, &unfiled, &dormant_panes, state_id);
                            verify_view_cells_from_tree(mgr, &mut verifier, &raw_view_infos, remote, &tree).await?;
                        }
                        live_sessions.insert(
                            src.clone(),
                            folders
                                .iter()
                                .flat_map(|f| f.sessions.iter())
                                .chain(unfiled.iter())
                                .map(|s| s.name.clone())
                                .collect(),
                        );
                        let current_entry = folders
                            .iter()
                            .flat_map(|f| f.sessions.iter())
                            .chain(unfiled.iter())
                            .find(|s| s.is_current);
                        if let Some(wait) = copy_mode_wait.as_mut().filter(|w| w.conn == src) {
                            wait.focused = current_entry
                                .and_then(|s| s.tabs.iter().find(|t| t.is_active))
                                .is_some_and(|t| t.panes.iter().any(|p| p.id == wait.pane_id && p.is_focused));
                        }
                        match current_entry.and_then(|s| s.tabs.iter().find(|t| t.is_active)) {
                            Some(tab) => tree_active_tab.insert(src.clone(), tab.id),
                            None => tree_active_tab.remove(&src),
                        };
                        let current = current_entry.map(|s| s.name.as_str());
                        if let Some((conn, session)) =
                            move_follow.settle(&src, mgr.foreground(), current)
                        {
                            log::debug!("tab picker: followed the pane into session={session:?} on {conn:?}");
                            if conn == ConnId::Local {
                                last_local_session = Some(session.clone());
                            }
                            record_switch(&mut current_attached, &mut previous_attached, conn, session);
                        }
                        // After the follow above, which can record a session that
                        // a pane move has just emptied as the previous one.
                        reconcile_session_names(
                            &src,
                            live_sessions.get(&src).map_or(&[], Vec::as_slice),
                            current.filter(|_| mgr.is_foreground(&src)),
                            creating_session.as_ref(),
                            &mut current_attached,
                            &mut previous_attached,
                            &mut last_local_session,
                        );
                        // Hand every panel the tree BEFORE the overlay branches
                        // below move it. Unconditional: a tree arrives whether
                        // it was asked for (`ListSessionTree`) or pushed
                        // (`SubscribeSessionTree`), and the panel wants both.
                        if wants_session_tree {
                            chrome.broadcast(&crate::client::sidebar::PluginEvent::SessionTree {
                                conn: src.clone(),
                                folders: folders.clone(),
                                unfiled: unfiled.clone(),
                                dormant: dormant.clone(),
                            });
                            // The focused pane's directory, resolved HERE rather
                            // than in a panel: it takes knowing which connection
                            // is in the foreground, which is the client's
                            // knowledge.
                            //
                            // Announced on every foreground tree, unchanged or
                            // not. Filtering here as well would put the "has the
                            // directory changed?" decision in two places, and the
                            // panel's is the one that counts -- it compares
                            // against what it actually SPAWNED, which is not
                            // always the last thing announced. A dedup here also
                            // silently defeated the end-to-end test of the
                            // panel's own: no event, no respawn, whatever the
                            // panel decided.
                            if mgr.is_foreground(&src) {
                                // ONE walk feeding both events -- see
                                // `focused_pane`. The `files` panel follows this
                                // pane's directory and the `agents` panel marks
                                // its row, and they must be talking about the
                                // same pane.
                                let focused = focused_pane(&folders, &unfiled);
                                tree_focus = focused.map(|p| (src.clone(), p.id));
                                chrome.broadcast(
                                    &crate::client::sidebar::PluginEvent::FocusedCwd {
                                        conn: src.clone(),
                                        cwd: focused.and_then(|p| p.cwd.clone()),
                                    },
                                );
                                // Announced on every foreground tree too, and
                                // deliberately not deduplicated here either, for
                                // the reason given just above: the panel's own
                                // comparison is the one that counts, and a dedup
                                // at this site would put the decision in two
                                // places and silently defeat the end-to-end test
                                // of the panel's.
                                chrome.broadcast(
                                    &crate::client::sidebar::PluginEvent::FocusedPane {
                                        conn: src.clone(),
                                        pane_id: focused.map(|p| p.id),
                                    },
                                );
                            }
                            // Repaint the panels. Over a live view `paint_view`
                            // ends with `chrome.paint`, so it is the one that
                            // has to run; otherwise panels are painted straight
                            // into the front buffer and the overlays re-laid on
                            // top, exactly as a server frame does it.
                            if let Some(av) = active_view {
                                paint_view(
                                    &mut renderer,
                                    &chrome,
                                    &views[av],
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &compositor_theme,
                                    &view_border_style,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            } else {
                                let (tc, tr) = renderer.size();
                                chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                relay_overlays(
                                    &mut renderer,
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            }
                        }
                        // Resolve a pending "add focused pane to a view" request
                        // BEFORE `folders`/`unfiled` are moved into the session
                        // manager below. `view_add_target` picks the session's
                        // ACTIVE tab's focused pane (`is_focused` alone is per-tab).
                        // The attached session's NAME is only meaningful on its own
                        // connection: a same-named session on another machine must
                        // not match, so on any other `src` we fall back to
                        // `is_current`.
                        if pending_view_add && mgr.is_foreground(&src) {
                            let want = current_attached
                                .as_ref()
                                .filter(|(conn, _)| *conn == src)
                                .map(|(_, s)| s.as_str());
                            if let Some(pid) = view_add_target(&folders, &unfiled, want) {
                                pending_panes.push((src.clone(), pid));
                            }
                            // Consumed: don't let a later tree re-resolve it.
                            pending_view_add = false;
                        }
                        // Any tree from the cell's own connection answers a
                        // waiting "go to tab", a push as much as the reply.
                        if let Some(p) = pending_lookup.take_if(|p| p.conn == src) {
                            let (verb, tag) = (p.purpose.verb(), p.purpose.tag());
                            let applies = lookup_applies(&p, active_view.map(|av| &views[av]));
                            match resolve_cell_lookup(&p, applies, &folders, &unfiled) {
                                LookupResolve::ViewChanged => {
                                    log::warn!("{tag}: dropped, the view changed");
                                }
                                LookupResolve::NotInTab => {
                                    log::warn!("{tag}: dropped, pane {} is in no tab", p.pane_id);
                                    if show_view_notice(&mut input, active_view.map(|av| &views[av]), format!("{verb}: pane is not in a tab")) {
                                        repaint_active_view!();
                                    }
                                }
                                LookupResolve::Found(JumpTarget::Pane { session, .. }) if p.purpose == LookupPurpose::Close => {
                                    let refusal = active_view.map(|av| &views[av]).and_then(|v| {
                                        let idx = v.index_of_id(p.cell)?;
                                        crate::client::view::goto_cell_target_at(v, idx, |name| {
                                            mgr.remote_state(name) == RemoteState::Connected
                                        })
                                        .err()
                                    });
                                    if let Some(refusal) = refusal {
                                        log::warn!("{tag}: dropped, cell {} is no longer live", p.cell);
                                        if show_view_notice(&mut input, active_view.map(|av| &views[av]), format!("{verb}: {}", refusal.reason())) {
                                            repaint_active_view!();
                                        }
                                    } else {
                                        log::info!("{tag}: closing pane {} of session={session:?} on {src:?}", p.pane_id);
                                        let sent = mgr
                                            .send(&src, ClientMessage::Command(RemuxCommand::PaneCloseById { session, pane_id: p.pane_id }))
                                            .await;
                                        match sent {
                                            Ok(()) => {
                                                // Every cell aliasing the closed pane goes, since
                                                // each could only ever read `pane closed`.
                                                let aliases: Vec<_> = active_view
                                                    .map(|av| &views[av])
                                                    .filter(|v| v.id == p.view)
                                                    .map(|v| {
                                                        v.cells
                                                            .iter()
                                                            .filter(|c| c.conn == src && c.pane_id == p.pane_id)
                                                            .map(|c| c.id)
                                                            .collect()
                                                    })
                                                    .unwrap_or_else(|| vec![p.cell]);
                                                for cell in aliases {
                                                    if let Err(e) = eject_view_cell(mgr, p.view, cell).await {
                                                        log::warn!("{tag}: removing cell {cell} failed: {e:#}");
                                                    }
                                                }
                                            }
                                            Err(e) => {
                                                log::warn!("{tag}: the close failed: {e:#}");
                                                if show_view_notice(&mut input, active_view.map(|av| &views[av]), not_connected_notice(p.purpose, &src)) {
                                                    repaint_active_view!();
                                                }
                                            }
                                        }
                                    }
                                }
                                LookupResolve::Found(target) => {
                                    if let JumpTarget::Pane { session, tab_index, .. } = &target {
                                        log::debug!(
                                            "{tag}: pane {} is in session={session:?} tab_index={tab_index} on {src:?}",
                                            p.pane_id
                                        );
                                    }
                                    if attach_check.as_ref().is_some_and(AttachCheck::owes_attach) {
                                        log::debug!("jump to {target:?}: dropped, an attach is still being settled");
                                        if show_view_notice(&mut input, active_view.map(|av| &views[av]), format!("{verb}: busy, try again")) {
                                            repaint_active_view!();
                                        }
                                    } else if let Err(e) = request_jump(
                                        mgr,
                                        &mut renderer,
                                        &mut chrome,
                                        &views,
                                        &mut active_view,
                                        &mut active_view_id,
                                        &mut mouse_grab,
                                        &mut last_local_session,
                                        &mut current_attached,
                                        &mut previous_attached,
                                        &mut attach_check,
                                        target,
                                        None,
                                    )
                                    .await
                                    {
                                        log::warn!("{tag}: the jump failed: {e:#}");
                                        if show_view_notice(&mut input, active_view.map(|av| &views[av]), not_connected_notice(p.purpose, &src)) {
                                            repaint_active_view!();
                                        }
                                    }
                                }
                            }
                        }
                        // The agent switcher marks the pane the user is in, by
                        // the same walk that feeds the agents panel's mark.
                        if mgr.is_foreground(&src) {
                            if let Some(sw) = input.agent_switch.as_mut() {
                                let current =
                                    focused_pane(&folders, &unfiled).map(|p| (src.clone(), p.id));
                                sw.set_current(current);
                                if active_view.is_none() {
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.clear_overlay()?;
                                    let draw_cmds = sw.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                            }
                        }
                        if let Some(picker) = input.tab_picker.as_mut() {
                            if let Some(verdict) = picker.apply_tree_from(&src, &folders, &unfiled) {
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.clear_overlay()?;
                                match verdict {
                                    TabPickerTree::Offer => {
                                        renderer.render_whichkey_overlay(&picker.render(c, r, &theme))?;
                                    }
                                    TabPickerTree::Nothing => {
                                        log::debug!("tab picker: closed, no other tab, no other session, and no pane to break out");
                                        input.tab_picker = None;
                                        input.mode = Mode::Normal;
                                        mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                                    }
                                }
                                renderer.flush()?;
                            }
                        }
                        // The session-switch popup aggregates every connected
                        // server's tree, so it accepts trees from ANY source
                        // (not just the foreground) and tags each with `src`,
                        // including the current session (marked, not filtered).
                        if input.session_switch.is_some() {
                            let mut sessions: Vec<(String, bool, Option<String>)> = Vec::new();
                            for f in &folders {
                                for s in &f.sessions {
                                    sessions.push((
                                        s.name.clone(),
                                        s.is_current,
                                        Some(f.name.clone()),
                                    ));
                                }
                            }
                            for s in &unfiled {
                                sessions.push((s.name.clone(), s.is_current, None));
                            }
                            // Replace this server's rows (a re-received tree for
                            // the same `src` overwrites rather than duplicates).
                            input.merge_session_switch(src.clone(), sessions);
                            // Render the popup. View-aware: over a live view,
                            // `paint_view` composites the view AND re-lays the
                            // switcher overlay (via `relay_overlays`), so the
                            // popup draws on top of the composite, not a stale
                            // server frame.
                            if let Some(av) = active_view {
                                paint_view(
                                    &mut renderer,
                                    &chrome,
                                    &views[av],
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &compositor_theme,
                                    &view_border_style,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            } else if let Some(ref ss) = input.session_switch {
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.clear_overlay()?;
                                let draw_cmds = ss.render(c, r, &theme);
                                renderer.render_whichkey_overlay(&draw_cmds)?;
                            }
                        }
                        // If folder select overlay is active, populate it
                        else if mgr.is_foreground(&src) && input.folder_select.is_some() {
                            let folder_names: Vec<String> = folders.iter().map(|f| f.name.clone()).collect();
                            // Find current session name and folder from the tree
                            let mut current_session_name = String::new();
                            let mut current_folder: Option<String> = None;
                            for f in &folders {
                                for s in &f.sessions {
                                    if s.is_current {
                                        current_session_name = s.name.clone();
                                        current_folder = Some(f.name.clone());
                                    }
                                }
                            }
                            if current_session_name.is_empty() {
                                for s in &unfiled {
                                    if s.is_current {
                                        current_session_name = s.name.clone();
                                    }
                                }
                            }
                            input.update_folder_list(folder_names, current_folder, current_session_name);
                            // Render the popup
                            if let Some(ref fs) = input.folder_select {
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.clear_overlay()?;
                                let draw_cmds = fs.render(c, r, &theme);
                                renderer.render_whichkey_overlay(&draw_cmds)?;
                            }
                        }
                        // Otherwise route the tree into the session manager,
                        // updating the source server's subtree.
                        else if let Some(sm) = input.session_manager.as_mut() {
                            sm.set_foreground(mgr.foreground().clone());
                            sm.set_roster(mgr.server_roster());
                            // Whether this is the LOCAL server's reply, and whether
                            // it reports zero sessions. Computed from the just-
                            // received tree (before it is moved into `update_tree`)
                            // and scoped to the local server, so a remote's (possibly
                            // collapsed/empty) subtree never counts. Dormant sessions
                            // are intentionally ignored — they never kept the client
                            // alive before either.
                            let is_local = matches!(src, ConnId::Local);
                            let local_now_empty = is_local
                                && unfiled.is_empty()
                                && folders.iter().all(|f| f.sessions.is_empty());
                            sm.update_tree(src, folders, unfiled, dormant);
                            // A plain tree refresh only updates and re-renders — it
                            // must never exit the client (an earlier version broke
                            // out here on an empty aggregate, which misfired when a
                            // remote reply was processed before the local one and
                            // silently exited the client on `Prefix x m`). The one
                            // exception is the last-local-session lifecycle: a
                            // foreground-local `SessionDeleted` arms
                            // `pending_manager_exit_check`, and only the ensuing LOCAL
                            // tree reply resolves it — exiting iff local now has no
                            // sessions and the foreground is still local. This is
                            // event-driven and order-independent (remote replies are
                            // ignored), so opening/refreshing the manager — even with
                            // a remote connected — can never trip it.
                            if pending_manager_exit_check && is_local {
                                pending_manager_exit_check = false;
                                if local_now_empty && mgr.is_foreground(&ConnId::Local) {
                                    input.session_manager = None;
                                    input.mode = Mode::Normal;
                                    break;
                                }
                            }
                            let (c, r) = crossterm::terminal::size()?;
                            renderer.clear_overlay()?;
                            let draw_cmds = sm.render(c, r, &theme);
                            renderer.render_whichkey_overlay(&draw_cmds)?;
                        }
                        renderer.flush()?;
                    }
                    Some(ServerMessage::Event(event)) => {
                        log::debug!("server event: src={:?} {:?}", src, event);
                        if let crate::protocol::SessionEvent::SessionRenamed { old, new } = &event {
                            apply_session_rename(&src, old, new, &mut current_attached, &mut previous_attached, &mut last_local_session, &mut popup);
                        }
                        if let crate::protocol::SessionEvent::SessionCreated(name) = &event {
                            if creating_session.as_ref().is_some_and(|(conn, n)| *conn == src && n == name) {
                                creating_session = None;
                            }
                        }
                        // A pane the SERVER reports dead is deliberately NOT
                        // foreground-scoped: a view cell can alias a pane on any
                        // connected server, and the whole point of the event is
                        // that the client cannot otherwise tell a dead pane from a
                        // quiet one -- a healthy connection to a server whose pane
                        // died never trips `disconnected`, so the cell sat on
                        // `waiting…` (or frozen content) forever and swallowed
                        // every keystroke.
                        if let crate::protocol::SessionEvent::PaneExited { pane_id, .. } = &event {
                            let mut active_touched = false;
                            let mut floats_ended = Vec::new();
                            for (vi, view) in views.iter_mut().enumerate() {
                                let floated = view.floated();
                                for (ci, cell) in view.cells.iter_mut().enumerate() {
                                    if cell.conn == src && cell.pane_id == *pane_id && !cell.exited {
                                        cell.exited = true;
                                        if floated == Some(ci) {
                                            floats_ended.push(view.id);
                                        }
                                        // Drop the last snapshot with it: keeping it
                                        // would keep painting stale content that
                                        // looks live.
                                        cell.snapshot = None;
                                        if active_view == Some(vi) {
                                            active_touched = true;
                                        }
                                    }
                                }
                            }
                            // The client does this, not the server, because a
                            // cell can alias a pane of another server and only
                            // the client hears of that pane's death.
                            for id in floats_ended {
                                mgr.send(&ConnId::Local, ClientMessage::ViewReleaseFloat { id })
                                    .await?;
                            }
                            if active_touched {
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                }
                            }
                        }
                        // A session created elsewhere (another terminal on this
                        // server, or any connected remote) must appear in an OPEN
                        // session manager: every tree refresh is event-driven with
                        // no timer, so without this the tree stayed stale until
                        // some unrelated action happened to refresh it. Symmetric
                        // with the `SessionDeleted` refresh below, minus the exit
                        // bookkeeping -- a creation can never be the last-session
                        // shutdown, so it must never arm `pending_manager_exit_check`.
                        if matches!(event, crate::protocol::SessionEvent::SessionCreated(_))
                            && input.session_manager.is_some()
                        {
                            for id in mgr.connected_ids() {
                                mgr.send(&id, ClientMessage::ListSessionTree).await?;
                            }
                        }
                        // Events are foreground-scoped: a background remote's
                        // SessionDeleted must not drive the local loop.
                        if mgr.is_foreground(&src)
                            && matches!(event, crate::protocol::SessionEvent::SessionDeleted(_))
                        {
                            // If session manager is open, refresh the tree instead
                            // of breaking out of the event loop. A foreground
                            // *local* deletion additionally arms a one-shot check
                            // so the refreshed LOCAL tree can exit iff it was the
                            // last local session (see `pending_manager_exit_check`).
                            if input.session_manager.is_some() {
                                if matches!(src, ConnId::Local) {
                                    pending_manager_exit_check = true;
                                }
                                for id in mgr.connected_ids() {
                                    mgr.send(&id, ClientMessage::ListSessionTree).await?;
                                }
                            } else if matches!(src, ConnId::Remote(_)) {
                                // A foreground *remote* session was deleted. Don't
                                // exit -- fall back to a local session instead. Ask
                                // the local server for its sessions; the reply is
                                // handled in the `SessionList` arm (gated on the
                                // flag + src == Local) to complete the switch.
                                //
                                // The standalone `attach-remote` flow has no local
                                // connection to fall back to -- exit gracefully
                                // rather than send to a connection that isn't there.
                                if mgr.connected_ids().contains(&ConnId::Local) {
                                    attach_check = Some(AttachCheck::LocalFallback);
                                    mgr.send(&ConnId::Local, ClientMessage::ListSessions).await?;
                                } else {
                                    break;
                                }
                            } else {
                                // A foreground *local* session was deleted. The
                                // server already switched us to another local
                                // session if one remained, so a SessionDeleted here
                                // means none are left -- shut down.
                                break;
                            }
                        }
                    }
                    Some(ServerMessage::SessionBorderStyle { style }) => {
                        // The style the server draws the session we just
                        // attached to. Only the FOREGROUND connection's answer
                        // applies: a background server attaching a session of
                        // its own must not reframe what this terminal is
                        // showing.
                        if mgr.is_foreground(&src) && style != view_border_style {
                            log::debug!("srv: SessionBorderStyle {style:?} (was {view_border_style:?})");
                            view_border_style = style;
                            chrome.set_border_style(view_border_style.clone());
                            // The frame is repainted by the attach's own
                            // FullRender, which follows this; painting here as
                            // well keeps the sidebar right even if the frame is
                            // a no-op diff.
                            let (tc, tr) = renderer.size();
                            if active_view.is_none() {
                                chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                renderer.flush()?;
                            }
                        }
                    }
                    Some(ServerMessage::CliSpawned { pane_id }) => {
                        // The interactive client never sends `CliSpawn`; only
                        // the unattached `remux split`/`remux new-tab` path
                        // does, and that one reads its own answer without ever
                        // reaching this loop. Logged rather than ignored so that
                        // if it ever DOES arrive here, the log says so instead of
                        // the message vanishing into a catch-all.
                        log::debug!("srv: CliSpawned pane_id={pane_id} (unexpected here)");
                    }
                    Some(ServerMessage::MirrorState { on, seq }) => {
                        log::debug!("srv: MirrorState on={on} seq={seq} from {src:?}");
                        let ours = matches!(&mirror_scope, Some(MirrorScope::Tab { conn }) if *conn == src);
                        if ours && apply_mirror_state(mirror_seqs.last(&src), seq, on) == Some(false) {
                            end_mirror("server", &mut input, &mut mirror_scope, &mut mirror_seqs, mgr).await;
                        }
                    }
                    Some(ServerMessage::LayoutList { request, layouts, current, popup_open }) => {
                        log::debug!(
                            "srv: LayoutList src={src:?} request={request} layouts={layouts:?} \
                             current={current} popup_open={popup_open}"
                        );
                        if let Some(ls) = input.layout_switch.as_mut() {
                            if ls.apply_from(&src, request, layouts, current, popup_open) {
                                let (c, r) = crossterm::terminal::size()?;
                                renderer.clear_overlay()?;
                                renderer.render_whichkey_overlay(&ls.render(c, r, &theme))?;
                                renderer.flush()?;
                            }
                        }
                    }
                    // The interactive client sends neither `MsgSend` nor
                    // `MsgRead`. The variant NAME only: a `MsgList` carries
                    // message bodies, which never go to a log.
                    Some(ServerMessage::MsgSent { .. })
                    | Some(ServerMessage::MsgList { .. })
                    | Some(ServerMessage::MsgAcked { .. })
                    | Some(ServerMessage::AgentNamed { .. })
                    | Some(ServerMessage::AgentStatusList { .. })
                    | Some(ServerMessage::AgentWaited { .. })
                    | Some(ServerMessage::AgentSessionStored { .. })
                    | Some(ServerMessage::MsgInbound { .. }) => {
                        log::warn!("client: a messaging reply on the TUI connection; ignored");
                    }
                    Some(ServerMessage::Pong { nonce }) => {
                        match copy_mode_wait.take() {
                            Some(wait) if wait.conn == src && wait.nonce == nonce => {
                                if !wait.focused {
                                    log::debug!(
                                        "copy mode: pane {} is not focused after the focus step; not entered",
                                        wait.pane_id
                                    );
                                } else if input.mode != Mode::Normal || active_view.is_some() {
                                    log::debug!(
                                        "copy mode: pane {} not entered, mode is {:?}",
                                        wait.pane_id,
                                        input.mode
                                    );
                                } else if let InputAction::ModeChanged(mode) = input.begin_visual_mode() {
                                    log::debug!("copy mode: entered on pane {}", wait.pane_id);
                                    apply_mode_change!(mode);
                                }
                            }
                            other => {
                                copy_mode_wait = other;
                                log::debug!("client: a Pong for no pending copy mode; ignored");
                            }
                        }
                    }
                    Some(ServerMessage::ScrollbackInfo { total_lines }) => {
                        log::debug!("srv: ScrollbackInfo total_lines={}", total_lines);
                        // Update visual state with accurate total line count.
                        // Never while a view is up: this counts the FOREGROUND
                        // session's scrollback, but there Visual mode is scoped to
                        // a view cell whose `total_lines` is pinned to the rows it
                        // paints. A reply still in flight from before the view was
                        // entered would otherwise un-pin it and let the copy view
                        // scroll into lines it cannot extract.
                        if active_view.is_none() {
                            if let Some(ref mut vs) = input.visual_state {
                                vs.total_lines = total_lines;
                            }
                        }
                    }
                    Some(ServerMessage::PaneContent {
                        pane_id,
                        cols: pane_cols,
                        rows: pane_rows,
                        cells: pane_cells,
                        cursor_x,
                        cursor_y,
                        cursor_visible,
                        application_cursor_keys,
                        bracketed_paste,
                        session_name: pc_session,
                        tab_name: pc_tab,
                        session_visible,
                        pane_name: pc_name,
                    }) => {
                        // Note: `pane_cols`/`pane_rows` are the PANE's size, not
                        // the terminal's; do not confuse them with the loop's
                        // `cols`/`rows`. Fold this snapshot into every view cell
                        // that aliases (src, pane_id), then repaint if the change
                        // touched the currently-active view.
                        log::debug!("srv: PaneContent pane_id={pane_id} {pane_cols}x{pane_rows}");
                        let snap = crate::client::view::PaneSnapshot {
                            cols: pane_cols,
                            rows: pane_rows,
                            cells: pane_cells,
                            cursor_x,
                            cursor_y,
                            cursor_visible,
                            application_cursor_keys,
                            bracketed_paste,
                            session_visible,
                        };
                        let title = crate::client::view::cell_label(
                            &src,
                            &pc_session,
                            &pc_tab,
                            pc_name.as_ref(),
                            pane_title.as_deref(),
                        );
                        let mut active_touched = false;
                        // A cell in the active view whose session-visibility just
                        // flipped needs a re-subscribe: entering visibility drops
                        // its size demand, and LEAVING it must re-assert the demand
                        // so the pane reflows to the cell (else the cell would show
                        // clipped full-size content instead of cell-sized content).
                        let mut active_visibility_flipped = false;
                        for (vi, view) in views.iter_mut().enumerate() {
                            for cell in view.cells.iter_mut() {
                                // An exited cell is terminal: an in-flight snapshot
                                // that raced the `PaneExited` event must not
                                // resurrect it into painting content for a pane
                                // that no longer exists.
                                if cell.conn == src && cell.pane_id == pane_id && !cell.exited {
                                    let was_visible = cell.is_session_visible();
                                    // Clone per match: the same pane can be
                                    // aliased by more than one cell/view. A fresh
                                    // snapshot means the source is live again.
                                    cell.snapshot = Some(snap.clone());
                                    cell.disconnected = false;
                                    cell.unavailable = None;
                                    if title.is_some() {
                                        cell.title = title.clone();
                                    }
                                    if active_view == Some(vi) {
                                        active_touched = true;
                                        if was_visible != session_visible {
                                            active_visibility_flipped = true;
                                        }
                                    }
                                }
                            }
                        }
                        if active_visibility_flipped {
                            if let Some(av) = active_view {
                                // Re-subscribe the whole active view so the flipped
                                // cell's size_demand is recomputed (see
                                // `subscribe_view_cells`).
                                subscribe_view_cells(mgr, &chrome, &renderer, &mut views[av], &view_border_style).await?;
                            }
                        }
                        if active_touched {
                            if let Some(av) = active_view {
                                paint_view(
                                    &mut renderer,
                                    &chrome,
                                    &views[av],
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &compositor_theme,
                                    &view_border_style,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                            }
                        }
                    }
                    // Direct ack to THIS client's `ViewCreate`. Finish the compose
                    // -> new-view flow (add any queued cells) and arm the enter that
                    // fires when the ensuing `ViewList` carries the new view.
                    Some(ServerMessage::ViewCreated { id }) => {
                        log::debug!("srv: ViewCreated id={id}");
                        if matches!(src, ConnId::Local) {
                            if let Some(cells) = pending_add_cells.take() {
                                mgr.send(
                                    &ConnId::Local,
                                    view_add_cells(id, cells, &remote_state_ids),
                                )
                                .await?;
                            }
                            pending_enter_view = Some(id);
                        }
                    }
                    // The shared-view registry snapshot. Rebuild the per-terminal
                    // cache from it (preserving each view's render state), then
                    // reconcile what this terminal is displaying: enter a
                    // just-created view, mirror focus/layout/zoom + cell adds/removes
                    // into the live view, or leave to a session if the displayed view
                    // was deleted. This is what makes views shared + live.
                    Some(ServerMessage::ViewList { views: view_infos }) => {
                        // Only the local server owns the registry this client drives.
                        if matches!(src, ConnId::Local) {
                            log::debug!("srv: ViewList {} view(s)", view_infos.len());
                            raw_view_infos = view_infos.clone();
                            verify_view_cells(mgr, &mut verifier, &raw_view_infos).await?;
                            // The displayed view's pane set BEFORE the rebuild, for
                            // the subscribe/unsubscribe diff. Keyed by (conn, pane):
                            // a pane still aliased by any surviving cell must keep its
                            // subscription even if one aliasing cell was removed.
                            let old_active_panes: Vec<(ConnId, crate::protocol::PaneId)> =
                                active_view
                                    .and_then(|av| views.get(av))
                                    .map(|v| {
                                        v.cells
                                            .iter()
                                            .map(|c| (c.conn.clone(), c.pane_id))
                                            .collect()
                                    })
                                    .unwrap_or_default();
                            // Rebuild the cache, carrying each view's per-terminal
                            // render state forward from the matching old entry.
                            let old_views = std::mem::take(&mut views);
                            views = view_infos
                                .iter()
                                .filter(|info| crate::client::view_verify::is_shown(info))
                                .map(|info| {
                                    let prev = old_views.iter().find(|v| v.id == info.id);
                                    crate::client::view::ClientView::from_info(info, prev)
                                })
                                .collect();
                            // Re-resolve the displayed cache index by stable id
                            // IMMEDIATELY, so no stale (pre-rebuild) index can index
                            // the new cache in any branch below (enter/leave/diff).
                            active_view =
                                active_view_id.and_then(|id| views.iter().position(|v| v.id == id));
                            broadcast_views(&mut chrome, &views, active_view_id);

                            // A switcher for a deleted View would hold the
                            // keyboard and offer a list no server applies.
                            let switcher_view = input.layout_switch.as_ref().and_then(|ls| match ls.target() {
                                LayoutTarget::View(id) => Some(id),
                                LayoutTarget::Tab => None,
                            });
                            if switcher_view.is_some_and(|id| !views.iter().any(|v| v.id == id)) {
                                log::debug!("layout switcher: closed, its view was deleted");
                                input.layout_switch = None;
                                input.mode = Mode::Normal;
                                renderer.clear_overlay()?;
                                mgr.send_foreground(ClientMessage::ModeChanged { mode: "NORMAL".to_string() }).await?;
                            }

                            // A view this terminal just created: enter it now that the
                            // snapshot carries it (takes precedence over plain sync).
                            let entered = match pending_enter_view {
                                Some(pid) => {
                                    match views.iter().position(|v| v.id == pid) {
                                        Some(idx) => {
                                            pending_enter_view = None;
                                            enter_view(
                                                mgr,
                                                &mut views,
                                                &mut active_view,
                                                &mut active_view_id,
                                                &mut chrome,
                                                &mut mouse_grab,
                                                idx,
                                                &current_attached,
                                                &mut renderer,
                                                &input,
                                                &whichkey,
                                                &theme,
                                                &compositor_theme,
                                                &view_border_style,
                                                &which_key_position,
                                                viewport_top,
                                                focused_pane_rect.as_ref(),
                                            )
                                            .await?;
                                            true
                                        }
                                        None => false,
                                    }
                                }
                                None => false,
                            };

                            if !entered {
                                if active_view_id.is_some() && active_view.is_none() {
                                    // The displayed view was deleted for everyone:
                                    // leave to the foreground session (unsubscribe our
                                    // cells, re-attach, resize). No `Detach`/`Attach`
                                    // dance beyond the re-attach.
                                    for (conn, pid) in &old_active_panes {
                                        let _ = mgr
                                            .send(
                                                conn,
                                                ClientMessage::UnsubscribePane {
                                                    pane_id: *pid,
                                                },
                                            )
                                            .await;
                                    }
                                    active_view = None;
                                    active_view_id = None;
                                    broadcast_views(&mut chrome, &views, None);
                                    // The screen goes back to the content, so
                                    // focus and any mouse grab do too -- same
                                    // reset `leave_active_view` performs, which
                                    // this path deliberately does not go through
                                    // (it re-attaches and repaints itself).
                                    chrome.leave_sidebar();
                                    mouse_grab = None;
                                    let (c, r) = crossterm::terminal::size()?;
                                    renderer.resize(c, r);
                                    // The view no longer owns the terminal: hand
                                    // the edges back to the sidebars.
                                    let content = chrome.content_rect(c, r);
                                    sync_content_rect(&mut renderer, &chrome, &content);
                                    reattach_after_view(mgr, &current_attached, &mut attach_check).await?;
                                    mgr.send_foreground(ClientMessage::Resize {
                                        cols: content.width,
                                        rows: content.height,
                                    })
                                    .await?;
                                    chrome.paint(&mut renderer, c, r, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                                    renderer.flush()?;
                                } else if let Some(av) = active_view {
                                    // Diff the pane set: unsubscribe panes fully gone,
                                    // (re)subscribe the current set (adds the new ones,
                                    // refreshes sizes for a layout/focus change). This
                                    // never sends Detach/Attach — the bug4 fix belongs
                                    // to the enter path only.
                                    let new_panes: Vec<(ConnId, crate::protocol::PaneId)> = views
                                        [av]
                                        .cells
                                        .iter()
                                        .map(|c| (c.conn.clone(), c.pane_id))
                                        .collect();
                                    for (conn, pid) in &old_active_panes {
                                        if !new_panes.iter().any(|(c, p)| c == conn && p == pid) {
                                            let _ = mgr
                                                .send(
                                                    conn,
                                                    ClientMessage::UnsubscribePane {
                                                        pane_id: *pid,
                                                    },
                                                )
                                                .await;
                                        }
                                    }
                                    subscribe_view_cells(mgr, &chrome, &renderer, &mut views[av], &view_border_style).await?;
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                }
                            }

                            // With no view displayed, no branch above repaints, yet the
                            // list in a views panel changed. The overlays below paint
                            // after this, so they stay on top.
                            if wants_views && !entered && active_view.is_none() {
                                let (tc, tr) = renderer.size();
                                chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref())?;
                                relay_overlays(
                                    &mut renderer,
                                    &input,
                                    &whichkey,
                                    &theme,
                                    &which_key_position,
                                    viewport_top,
                                    focused_pane_rect.as_ref(),
                                )?;
                                renderer.flush()?;
                            }

                            // Live-update an OPEN switcher's Views section so another
                            // terminal's create/rename shows without reopening it.
                            if input.session_switch.is_some() {
                                if let Some(ss) = input.session_switch.as_mut() {
                                    ss.set_views(views.iter().map(|v| v.name.clone()).collect());
                                }
                                let (c, r) = crossterm::terminal::size()?;
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else {
                                    renderer.clear_overlay()?;
                                }
                                if let Some(ref ss) = input.session_switch {
                                    let draw_cmds = ss.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                    renderer.flush()?;
                                }
                            }

                            // Same for an OPEN session manager's Views group: a view
                            // renamed, emptied or deleted anywhere (including by this
                            // overlay's own `vr`/`vx`/`vd`) shows without reopening.
                            // Painted AFTER the branches above, which repaint the
                            // screen underneath it (the deleted-view leave does).
                            if input.session_manager.is_some() {
                                if let Some(sm) = input.session_manager.as_mut() {
                                    sm.set_views(session_manager_views(&views));
                                }
                                let (c, r) = crossterm::terminal::size()?;
                                if let Some(av) = active_view {
                                    paint_view(
                                        &mut renderer,
                                        &chrome,
                                        &views[av],
                                        &input,
                                        &whichkey,
                                        &theme,
                                        &compositor_theme,
                                        &view_border_style,
                                        &which_key_position,
                                        viewport_top,
                                        focused_pane_rect.as_ref(),
                                    )?;
                                } else {
                                    renderer.clear_overlay()?;
                                }
                                if let Some(ref sm) = input.session_manager {
                                    let draw_cmds = sm.render(c, r, &theme);
                                    renderer.render_whichkey_overlay(&draw_cmds)?;
                                }
                                renderer.flush()?;
                            }
                        }
                    }
                    // Unreachable: `Closed` is handled in the preamble above, so
                    // `msg` is always `Some` here.
                    None => {}
                }
            }
            // Config hot-reload (rare, low-priority). Applies client-side
            // settings live so edits to the config file don't
            // require a restart. The channel is kept open by `_cfg_keepalive`,
            // so `None` only appears on a genuine full teardown.
            maybe_cfg = cfg_rx.recv() => {
                if let Some(mut new_config) = maybe_cfg {
                    // Coalesce the burst. One editor save typically produces
                    // several Create/Modify events (write, rename, chmod), and
                    // the watcher sends a `Config` for each -- so without this
                    // the whole arm below (chrome rebuild, subscription
                    // give-back and re-subscribe of every connection, plugin
                    // state wiped, repaint) ran two to five times per save,
                    // with a visible flash each time.
                    //
                    // Trailing edge, so the LAST config written wins: sleep out
                    // the burst, then drain everything that queued behind it.
                    // The event loop is parked for the sleep, but only ever
                    // right after a config save, where 150ms is imperceptible.
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    let mut coalesced = 0usize;
                    while let Ok(later) = cfg_rx.try_recv() {
                        new_config = later;
                        coalesced += 1;
                    }
                    if coalesced > 0 {
                        log::debug!("client: coalesced {coalesced} extra config events");
                    }

                    // Revalidate cross-references (logs on bad refs, like startup).
                    new_config.validate();

                    // Swap keybindings/leader/shortcuts and reset any stale chord.
                    input.reload_keybindings(
                        new_config.keybinding_tree(),
                        new_config.leader_key(),
                        new_config.shortcut_bindings(),
                        new_config.session_manager_bindings(),
                    );

                    // Update theme before any re-render so overlays repaint with
                    // the new colors.
                    theme = new_config.theme();
                    compositor_theme = new_config.compositor_theme();

                    // Update which-key placement so it changes live too.
                    which_key_position = new_config.appearance.which_key_position.clone();
                    pane_title = new_config.appearance.pane_title.clone();
                    // The popup's position and size apply live. A changed key
                    // drops every runtime resize. The box is announced by the
                    // top of the loop, and the server's answer is the frame
                    // that rebuilds the layer.
                    popup.apply_config(&new_config);
                    mgr.set_look(Look::from_config(&new_config));
                    mgr.announce_look().await;
                    agent_roster.set_pane_title(pane_title.clone());
                    notifier.set_pane_title(pane_title.clone());
                    let notify_before = notifier.config().enabled;
                    notifier.set_config(new_config.notifications.clone());
                    menu_modifier = new_config.mouse.menu_modifier();

                    // Reconcile the remotes roster (update in place / add new /
                    // drop idle config-removed remotes).
                    mgr.update_remotes(&new_config.remotes);

                    // Rebuild the client-side chrome. Plugins are rebuilt with
                    // it, so a sessions panel loses its expansion and selection
                    // on any config edit -- accepted, because the alternative
                    // is a `[[sidebar]]` block that needs a client restart to
                    // appear, and there is no meaningful way to carry state
                    // across a panel set that may have changed shape entirely.
                    if let Some(drag) = resize_drag.take() {
                        mouse_grab = None;
                        finish_resize_drag(sidebar_apply!(), drag, "config reload").await?;
                    }
                    let (tc, tr) = renderer.size();
                    let chrome_before = chrome.content_rect(tc, tr);
                    // Where the keyboard is, by EDGE rather than by index --
                    // the rebuild renumbers the sidebars, and an unrelated
                    // config edit yanking the keyboard out of a panel the user
                    // is working in reads as a dropped keypress.
                    let focused_edge = match chrome.focus {
                        crate::client::chrome::ChromeFocus::Sidebar { sidebar, panel } => {
                            Some((chrome.sidebars[sidebar].edge, panel))
                        }
                        crate::client::chrome::ChromeFocus::Content => None,
                    };
                    chrome = crate::client::chrome::Chrome::from_config(&new_config.sidebar);
                    chrome.broadcast(&crate::client::sidebar::PluginEvent::PaneTitle {
                        template: new_config.appearance.pane_title.clone(),
                    });
                    // The rebuilt panels have never seen a `ViewList`.
                    broadcast_views(&mut chrome, &views, active_view_id);
                    // The rebuild starts from the config default; the frame has
                    // to go back to the style the client is actually drawing
                    // with, which a runtime `ToggleStyle` may have flipped away
                    // from what any config says.
                    chrome.set_border_style(view_border_style.clone());
                    // Runtime state is layered back on -- but NOT the way
                    // startup does it. `sidebar.json` holds a size for every
                    // edge from the first toggle or resize onward, so a
                    // startup-style overlay would silently revert every
                    // `size = ...` the user then typed, which is the very
                    // complaint hot-reload exists to answer. `apply_on_reload`
                    // diffs old config against new, field by field: what the
                    // user just typed wins, what they did not type keeps what
                    // they dragged.
                    let sidebar_state = crate::client::sidebar_state::load();
                    crate::client::sidebar_state::apply_on_reload(
                        &mut chrome,
                        &sidebar_state,
                        &prev_sidebar_cfg,
                        &new_config.sidebar,
                    );
                    prev_sidebar_cfg = crate::client::sidebar_state::merge_seen_config(
                        &prev_sidebar_cfg,
                        &new_config.sidebar,
                    );
                    // Where the config won, the persisted state now describes
                    // something the user has overridden; write the truth back
                    // so the next reload diffs against it. Skipped when nothing
                    // has ever been persisted, so a config-only session still
                    // creates no state file.
                    if !sidebar_state.bars.is_empty()
                        && crate::client::sidebar_state::merged(&chrome, &sidebar_state)
                            != sidebar_state
                    {
                        crate::client::sidebar_state::save(&chrome);
                    }
                    // Put the keyboard back where it was. `refocus_edge`
                    // resolves the target against `panel_rects`, so a stack
                    // that changed shape cannot leave focus on a panel that is
                    // never painted -- `split_panels` drops one whose weighted
                    // share falls below its `min_size`, and the panel COUNT
                    // says nothing about that.
                    if let Some((edge, panel)) = focused_edge {
                        if !chrome.refocus_edge(edge, panel, tc, tr) {
                            log::debug!(
                                "sidebar: no panel on the focused {edge:?} edge survived the \
                                 reload; focus returns to the content"
                            );
                        }
                    }

                    // The panel that wants the session tree may have just
                    // appeared or gone. Recompute, and forget the existing
                    // subscriptions so the reconcile at the top of the loop
                    // re-subscribes every live connection: the server answers a
                    // subscribe with the tree at once, which is what fills a
                    // freshly built panel that has never seen a push.
                    let wanted_session_tree_before = wants_session_tree;
                    wants_session_tree = chrome.wants_session_tree();
                    // Removing the last panel that wanted it has to be said out
                    // loud. The reconcile only ever ADDS subscriptions, so
                    // without this every connection -- remotes over SSH
                    // included -- keeps pushing a full tree on every structural
                    // change for the rest of the client's life, to nobody.
                    if wanted_session_tree_before && !wants_session_tree {
                        for id in &tree_subscribed {
                            log::debug!("sidebar: unsubscribing from the session tree on {id:?}");
                            if let Err(e) =
                                mgr.send(id, ClientMessage::UnsubscribeSessionTree).await
                            {
                                log::warn!(
                                    "sidebar: UnsubscribeSessionTree to {id:?} failed: {e:#}"
                                );
                            }
                        }
                    }
                    tree_subscribed.clear();

                    // The same for the agents push, for the same reasons.
                    let wanted_agents_before = wants_agents;
                    wants_agents = chrome.wants_agents();
                    wants_views = chrome.wants_views();
                    let switcher_open = input.agent_switch.is_some();
                    let push_before = wanted_agents_before || switcher_open || notify_before;
                    let push_after = wants_agents || switcher_open || notifier.config().enabled;
                    if push_before && !push_after {
                        for id in &agents_subscribed {
                            log::debug!("sidebar: unsubscribing from the agent list on {id:?}");
                            if let Err(e) = mgr.send(id, ClientMessage::UnsubscribeAgents).await {
                                log::warn!("sidebar: UnsubscribeAgents to {id:?} failed: {e:#}");
                            }
                        }
                    }
                    agents_subscribed.clear();

                    // The panels are new ones: the loop's next pass tells them
                    // the target and subscribes again, which is answered with
                    // the report that fills them.
                    quota_target = None;
                    reconcile_quota_subscription(None, &mut quota_subscribed, mgr).await;
                    // Origin and `Resize` travel together (see
                    // `sync_content_rect`): `Renderer::resize` resets the
                    // content size but keeps the origin.
                    let chrome_content = chrome.content_rect(tc, tr);
                    if chrome_content != chrome_before {
                        sync_content_rect(&mut renderer, &chrome, &chrome_content);
                        mgr.send_foreground(ClientMessage::Resize {
                            cols: chrome_content.width,
                            rows: chrome_content.height,
                        })
                        .await?;
                    }
                    // Repaint so the new chrome is on screen now rather than at
                    // the next frame -- the same pair the sidebar-intent arm
                    // runs, for the same reason.
                    match active_view {
                        Some(av) => {
                            subscribe_view_cells(
                                mgr,
                                &chrome,
                                &renderer,
                                &mut views[av],
                                &view_border_style,
                            )
                            .await?;
                            paint_view(
                                &mut renderer,
                                &chrome,
                                &views[av],
                                &input,
                                &whichkey,
                                &theme,
                                &compositor_theme,
                                &view_border_style,
                                &which_key_position,
                                viewport_top,
                                focused_pane_rect.as_ref(),
                            )?;
                        }
                        None => {
                            chrome.paint(&mut renderer, tc, tr, &compositor_theme, focused_pane_rect.as_ref().filter(|_| active_view.is_none()))?;
                            renderer.flush()?;
                        }
                    }

                    // If the session-manager overlay is open, repaint it so the
                    // new theme takes effect immediately.
                    if input.session_manager.is_some() {
                        if let Some(sm) = input.session_manager.as_ref() {
                            let (c, r) = crossterm::terminal::size()?;
                            renderer.clear_overlay()?;
                            let draw_cmds = sm.render(c, r, &theme);
                            renderer.render_whichkey_overlay(&draw_cmds)?;
                            renderer.flush()?;
                        }
                    }

                    log::info!("client: config reloaded");
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_quota_report_read_after_its_connection_is_gone_is_dropped() {
        let mini = ConnId::Remote("mini".into());
        assert!(quota_event(&mini, vec![], &[ConnId::Local, mini.clone()]).is_some());
        assert!(quota_event(&mini, vec![], &[ConnId::Local]).is_none());
    }

    #[test]
    fn menu_forced_follows_the_configured_modifier_only() {
        use crate::config::MenuModifier;
        use crossterm::event::KeyModifiers as K;
        let held = [K::NONE, K::ALT, K::CONTROL, K::ALT | K::CONTROL, K::SHIFT];
        for (cfg, want) in [
            (MenuModifier::Alt, [false, true, false, true, false]),
            (MenuModifier::Ctrl, [false, false, true, true, false]),
            (MenuModifier::None, [false; 5]),
        ] {
            for (mods, want) in held.iter().zip(want) {
                assert_eq!(super::menu_forced(*mods, cfg), want, "{cfg:?} {mods:?}");
            }
        }
    }

    mod view_goto {
        use super::super::*;
        use crate::protocol::{PaneTreeEntry, SessionTreeEntry, TabTreeEntry};

        fn pending(conn: ConnId) -> PendingCellLookup {
            PendingCellLookup {
                view: 4,
                cell: 9,
                conn,
                pane_id: 21,
                asked: Instant::now(),
                purpose: LookupPurpose::Goto,
                needs_focus: true,
            }
        }

        fn screen_view(
            id: ViewId,
            cells: &[(u64, u64)],
            focused: usize,
        ) -> crate::client::view::ClientView {
            let mut v = crate::client::view::ClientView::new("v".to_string());
            v.id = id;
            v.focused = focused;
            v.cells = cells
                .iter()
                .map(|&(cell, pane_id)| crate::client::view::ViewCell {
                    id: cell,
                    conn: ConnId::Local,
                    pane_id,
                    snapshot: None,
                    exited: false,
                    disconnected: false,
                    unavailable: None,
                    pending: None,
                    title: None,
                })
                .collect();
            v
        }

        fn ask(asked: Instant) -> ViewRightAsk {
            ViewRightAsk {
                conn: ConnId::Local,
                pane_id: 21,
                view: 4,
                cell_id: 9,
                content: (3, 5),
                at: (40, 10),
                asked,
            }
        }

        #[test]
        fn an_unclaimed_answer_opens_the_asked_cells_menu_and_nothing_else() {
            let now = Instant::now();
            let a = ask(now);
            let v = screen_view(4, &[(8, 20), (9, 21)], 0);
            let local = ConnId::Local;
            assert_eq!(
                unclaimed_target(Some(&a), &local, 21, (3, 5), Some(&v), now),
                Unclaimed::Open { cell: 1 }
            );
            assert_eq!(
                unclaimed_target(None, &local, 21, (3, 5), Some(&v), now),
                Unclaimed::NotAsked
            );
            assert_eq!(
                unclaimed_target(Some(&a), &local, 21, (3, 6), Some(&v), now),
                Unclaimed::NotAsked,
                "the content point differs"
            );
            assert_eq!(
                unclaimed_target(
                    Some(&a),
                    &ConnId::Remote("mini".into()),
                    21,
                    (3, 5),
                    Some(&v),
                    now
                ),
                Unclaimed::NotAsked,
                "another connection's pane 21"
            );
            assert_eq!(
                unclaimed_target(
                    Some(&a),
                    &local,
                    21,
                    (3, 5),
                    Some(&v),
                    now + Duration::from_secs(3)
                ),
                Unclaimed::TooLate
            );
        }

        #[test]
        fn an_unclaimed_answer_for_a_removed_or_repointed_cell_or_another_view_opens_nothing() {
            let now = Instant::now();
            let a = ask(now);
            let local = ConnId::Local;
            let removed = screen_view(4, &[(8, 20)], 0);
            let repointed = screen_view(4, &[(8, 20), (9, 22)], 0);
            let other = screen_view(5, &[(8, 20), (9, 21)], 0);
            for v in [&removed, &repointed, &other] {
                assert_eq!(
                    unclaimed_target(Some(&a), &local, 21, (3, 5), Some(v), now),
                    Unclaimed::ViewChanged
                );
            }
            assert_eq!(
                unclaimed_target(Some(&a), &local, 21, (3, 5), None, now),
                Unclaimed::ViewChanged,
                "no View on screen"
            );
        }

        #[test]
        fn a_key_lookup_needs_its_cell_focused_and_a_menu_lookup_only_its_cell_present() {
            let key = pending(ConnId::Local);
            let focused = screen_view(4, &[(8, 20), (9, 21)], 1);
            let moved = screen_view(4, &[(8, 20), (9, 21)], 0);
            assert!(lookup_applies(&key, Some(&focused)));
            assert!(!lookup_applies(&key, Some(&moved)));
            assert!(!lookup_applies(&key, None));
            assert!(!lookup_applies(&key, Some(&screen_view(5, &[(9, 21)], 0))));
            let menu = PendingCellLookup {
                needs_focus: false,
                purpose: LookupPurpose::Close,
                ..pending(ConnId::Local)
            };
            assert!(lookup_applies(&menu, Some(&moved)));
            assert!(!lookup_applies(&menu, Some(&screen_view(4, &[(8, 20)], 0))));
            assert!(
                !lookup_applies(&menu, Some(&screen_view(4, &[(9, 22)], 0))),
                "the cell now aliases another pane"
            );
        }

        fn tree() -> Vec<SessionTreeEntry> {
            let tab = |id: u64, panes: &[u64]| TabTreeEntry {
                id,
                name: format!("Tab {id}"),
                panes: panes
                    .iter()
                    .map(|&p| PaneTreeEntry {
                        id: p,
                        name: String::new(),
                        is_focused: false,
                        cwd: None,
                    })
                    .collect(),
                is_active: false,
            };
            vec![SessionTreeEntry {
                name: "beta".to_string(),
                tabs: vec![tab(1, &[20]), tab(2, &[21, 22])],
                client_count: 0,
                is_current: false,
            }]
        }

        #[test]
        fn a_tree_for_a_view_or_cell_that_changed_is_dropped() {
            let p = pending(ConnId::Local);
            assert_eq!(
                resolve_cell_lookup(&p, false, &[], &tree()),
                LookupResolve::ViewChanged
            );
        }

        #[test]
        fn a_pane_in_no_tab_is_refused() {
            let mut p = pending(ConnId::Local);
            p.pane_id = 99;
            assert_eq!(
                resolve_cell_lookup(&p, true, &[], &tree()),
                LookupResolve::NotInTab
            );
        }

        #[test]
        fn the_jump_names_the_panes_tab_on_the_cells_connection_and_hides_a_popup() {
            let mini = ConnId::Remote("mini".to_string());
            assert_eq!(
                resolve_cell_lookup(&pending(mini.clone()), true, &[], &tree()),
                LookupResolve::Found(JumpTarget::Pane {
                    conn: mini,
                    session: "beta".to_string(),
                    tab_index: 1,
                    pane_id: 21,
                    hide_popup: true,
                })
            );
        }
    }

    /// Under a live mirror pin every `Input` this client sends reaches every
    /// pane of the tab, so each producer of one has to be a deliberate choice.
    /// The four are a typed key, `SendKey` from a single action, `SendKey`
    /// inside a chain, and an un-mirrored paste, all in `main.rs`. A fifth must
    /// be added to that list in the spec (section 3.7) and here.
    ///
    /// A tripwire, not a guarantee: it matches source text, so a producer
    /// written another way (a helper that builds the message, a macro) slips
    /// past it. Every client source file is read, not a fixed list, so a
    /// producer added in a new file is caught too. The server is skipped because it only
    /// receives `Input`, and a test module is skipped because it only builds
    /// messages to inspect them. An occurrence BEFORE a `=>` on its line is a
    /// match pattern; one after it is an arm whose body produces, and counts.
    #[test]
    fn input_producers_are_the_four_known() {
        fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read src") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    if !path.ends_with("server") {
                        walk(&path, out);
                    }
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let needle = concat!("ClientMessage::", "Input {");
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        let mut found = Vec::new();
        for file in files {
            let text = std::fs::read_to_string(&file).expect("read");
            let code = text.split("#[cfg(test)]\nmod tests").next().unwrap_or("");
            for (n, line) in code.lines().enumerate() {
                let produces = line
                    .find(needle)
                    .is_some_and(|i| line.find("=>").is_none_or(|j| i > j));
                if produces {
                    found.push(format!("{}:{}", file.display(), n + 1));
                }
            }
        }
        assert_eq!(
            found.len(),
            4,
            "the producers of `Input` changed: {found:#?}"
        );
        assert!(
            found.iter().all(|f| f.contains("src/main.rs:")),
            "{found:#?}"
        );
    }

    use super::session_to_open_file_in;
    use crate::client::registry::ConnId;

    fn on(conn: &ConnId, session: &str) -> (ConnId, String) {
        (conn.clone(), session.to_string())
    }

    fn names(sessions: &[&str]) -> Vec<String> {
        sessions.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_file_opens_in_the_session_the_view_was_entered_from() {
        let remote = ConnId::Remote("mini".into());
        let current = on(&remote, "work");
        let previous = on(&remote, "older");
        assert_eq!(
            session_to_open_file_in(
                &remote,
                &names(&["older", "work"]),
                Some(&current),
                Some(&previous),
                None,
            ),
            Some("work".to_string()),
        );
    }

    #[test]
    fn a_file_never_opens_in_a_session_of_another_connection() {
        let remote = ConnId::Remote("mini".into());
        let elsewhere = ConnId::Remote("other".into());
        let current = on(&ConnId::Local, "main");
        let previous = on(&elsewhere, "main");
        assert_eq!(
            session_to_open_file_in(
                &remote,
                &names(&["main"]),
                Some(&current),
                Some(&previous),
                Some("main"),
            ),
            None,
        );
    }

    #[test]
    fn a_local_file_returns_to_a_local_session_from_a_remote_attachment() {
        let remote = ConnId::Remote("mini".into());
        let current = on(&remote, "work");
        let previous = on(&ConnId::Local, "main");
        let live = names(&["main", "scratch"]);
        assert_eq!(
            session_to_open_file_in(
                &ConnId::Local,
                &live,
                Some(&current),
                Some(&previous),
                Some("scratch"),
            ),
            Some("main".to_string()),
        );
        assert_eq!(
            session_to_open_file_in(&ConnId::Local, &live, Some(&current), None, Some("scratch")),
            Some("scratch".to_string()),
        );
    }

    #[test]
    fn a_dead_session_is_skipped_and_none_left_stays_in_the_view() {
        let current = on(&ConnId::Local, "gone");
        let previous = on(&ConnId::Local, "main");
        assert_eq!(
            session_to_open_file_in(
                &ConnId::Local,
                &names(&["main"]),
                Some(&current),
                Some(&previous),
                None,
            ),
            Some("main".to_string()),
        );
        assert_eq!(
            session_to_open_file_in(
                &ConnId::Local,
                &names(&["unrelated"]),
                Some(&current),
                Some(&previous),
                Some("gone"),
            ),
            None,
        );
    }

    #[test]
    fn a_server_a_client_starts_never_inherits_the_peer_seam() {
        let cmd = super::server_command("remux".into());
        assert!(cmd
            .get_envs()
            .any(|(key, value)| key == "REMUX_TEST_PEER_ANCESTOR" && value.is_none()));
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            ["server"],
            "it is still `remux server`"
        );
    }

    use super::*;

    mod session_names {
        use super::*;

        fn entry(conn: &ConnId, name: &str) -> Option<(ConnId, String)> {
            Some((conn.clone(), name.to_string()))
        }

        fn live(names: &[&str]) -> Vec<String> {
            names.iter().map(|s| s.to_string()).collect()
        }

        struct Names {
            current: Option<(ConnId, String)>,
            previous: Option<(ConnId, String)>,
            last_local: Option<String>,
        }

        impl Names {
            fn reconcile(
                &mut self,
                conn: &ConnId,
                sessions: &[&str],
                landed: Option<&str>,
                creating: Option<&(ConnId, String)>,
            ) {
                reconcile_session_names(
                    conn,
                    &live(sessions),
                    landed,
                    creating,
                    &mut self.current,
                    &mut self.previous,
                    &mut self.last_local,
                );
            }
        }

        fn on_main() -> Names {
            Names {
                current: entry(&ConnId::Local, "main"),
                previous: None,
                last_local: Some("main".to_string()),
            }
        }

        #[test]
        fn a_moved_client_follows_the_server_off_a_deleted_session() {
            let mut names = on_main();
            names.reconcile(&ConnId::Local, &["haven"], Some("haven"), None);
            assert_eq!(names.current, entry(&ConnId::Local, "haven"));
            assert_eq!(names.last_local.as_deref(), Some("haven"));
            assert_eq!(names.previous, None, "the user did not switch");
        }

        #[test]
        fn a_moved_client_on_a_remote_keeps_its_local_fallback() {
            let far = ConnId::Remote("far".to_string());
            let mut names = on_main();
            names.current = entry(&far, "r1");
            names.reconcile(&far, &["r2"], Some("r2"), None);
            assert_eq!(names.current, entry(&far, "r2"));
            assert_eq!(names.last_local.as_deref(), Some("main"));
        }

        #[test]
        fn a_tree_in_flight_does_not_undo_a_switch_to_a_live_session() {
            let mut names = on_main();
            names.current = entry(&ConnId::Local, "haven");
            names.previous = entry(&ConnId::Local, "main");
            names.reconcile(&ConnId::Local, &["main", "haven"], Some("main"), None);
            assert_eq!(names.current, entry(&ConnId::Local, "haven"));
            assert_eq!(names.previous, entry(&ConnId::Local, "main"));
        }

        #[test]
        fn a_tree_in_flight_does_not_undo_a_switch_to_a_session_being_created() {
            let mut names = on_main();
            names.current = entry(&ConnId::Local, "fresh");
            names.previous = entry(&ConnId::Local, "main");
            let creating = entry(&ConnId::Local, "fresh");
            names.reconcile(&ConnId::Local, &["main"], Some("main"), creating.as_ref());
            assert_eq!(names.current, entry(&ConnId::Local, "fresh"));
            assert_eq!(names.previous, entry(&ConnId::Local, "main"));
        }

        #[test]
        fn a_tree_from_another_server_proves_nothing_about_these_names() {
            let far = ConnId::Remote("far".to_string());
            let mut names = on_main();
            names.previous = entry(&far, "r1");
            names.reconcile(&ConnId::Local, &["main"], Some("main"), None);
            assert_eq!(names.previous, entry(&far, "r1"));

            names.current = entry(&far, "r1");
            names.previous = entry(&ConnId::Local, "main");
            names.reconcile(&ConnId::Local, &["haven"], None, None);
            assert_eq!(names.current, entry(&far, "r1"));
        }

        #[test]
        fn a_dead_previous_session_is_cleared_and_a_live_one_kept() {
            let mut names = on_main();
            names.previous = entry(&ConnId::Local, "side");
            names.reconcile(&ConnId::Local, &["main", "side"], Some("main"), None);
            assert_eq!(names.previous, entry(&ConnId::Local, "side"));
            names.reconcile(&ConnId::Local, &["main"], Some("main"), None);
            assert_eq!(names.previous, None);
        }

        #[test]
        fn landing_on_the_previous_session_leaves_nothing_to_toggle_to() {
            let mut names = on_main();
            names.current = entry(&ConnId::Local, "side");
            names.previous = entry(&ConnId::Local, "main");
            names.reconcile(&ConnId::Local, &["main"], Some("main"), None);
            assert_eq!(names.current, entry(&ConnId::Local, "main"));
            assert_eq!(names.previous, None);
        }

        #[test]
        fn a_detached_client_keeps_its_name_for_the_view_exit_to_resolve() {
            let mut names = on_main();
            names.reconcile(&ConnId::Local, &["haven"], None, None);
            assert_eq!(names.current, entry(&ConnId::Local, "main"));
        }

        #[test]
        fn only_a_check_that_can_leave_the_client_detached_blocks_alt_o() {
            let conn = ConnId::Remote("far".to_string());
            let session = "r1".to_string();
            assert!(AttachCheck::LocalFallback.owes_attach());
            assert!(AttachCheck::ViewExit { conn: conn.clone() }.owes_attach());
            assert!(!AttachCheck::SwitchLast {
                conn: conn.clone(),
                session: session.clone()
            }
            .owes_attach());
            assert!(!AttachCheck::SwitchedLast {
                conn: conn.clone(),
                session: session.clone()
            }
            .owes_attach());
            let target = JumpTarget::Session {
                conn: conn.clone(),
                session: session.clone(),
            };
            assert!(!AttachCheck::Jump {
                target,
                then: None,
                origin_view: None
            }
            .owes_attach());
            let before = Box::new(SessionNames {
                current: None,
                previous: None,
                last_local: None,
            });
            assert!(!AttachCheck::Jumped {
                conn,
                session,
                before
            }
            .owes_attach());
        }

        #[test]
        fn a_waiting_jump_is_dropped_when_the_view_on_screen_changed() {
            let live = vec!["beta".to_string()];
            assert_eq!(
                settle_jump("beta", Some(4), Some(4), &live),
                JumpSettle::Switch
            );
            assert_eq!(settle_jump("beta", None, None, &live), JumpSettle::Switch);
            assert_eq!(
                settle_jump("gone", Some(4), Some(4), &live),
                JumpSettle::SessionGone
            );
            assert_eq!(
                settle_jump("beta", Some(4), Some(5), &live),
                JumpSettle::ViewChanged,
                "another View"
            );
            assert_eq!(
                settle_jump("beta", Some(4), None, &live),
                JumpSettle::ViewChanged,
                "the View was left"
            );
            assert_eq!(
                settle_jump("beta", None, Some(5), &live),
                JumpSettle::ViewChanged,
                "a View was entered"
            );
            assert_eq!(
                settle_jump("gone", Some(4), Some(5), &live),
                JumpSettle::ViewChanged,
                "the view wins"
            );
        }

        #[test]
        fn a_deferred_jump_is_settled_by_its_target_server() {
            let far = ConnId::Remote("far".to_string());
            let target = JumpTarget::Tab {
                conn: far.clone(),
                session: "r1".to_string(),
                tab_index: 1,
            };
            let mut check = Some(AttachCheck::Jump {
                target,
                then: None,
                origin_view: None,
            });
            assert_eq!(check.as_ref().map(AttachCheck::conn), Some(&far));
            let mut creating = None;
            forget_pending_on(&far, &mut check, &mut creating);
            assert_eq!(check, None, "a dropped target server will never answer");
        }

        #[test]
        fn a_dropped_connection_takes_what_was_waiting_on_it() {
            let far = ConnId::Remote("far".to_string());
            let mut check = Some(AttachCheck::ViewExit { conn: far.clone() });
            let mut creating = entry(&far, "fresh");
            forget_pending_on(&ConnId::Local, &mut check, &mut creating);
            assert!(check.is_some(), "another connection's drop proves nothing");
            assert!(creating.is_some());
            forget_pending_on(&far, &mut check, &mut creating);
            assert_eq!(check, None);
            assert_eq!(creating, None);
        }

        #[test]
        fn only_an_error_naming_the_session_refuses_its_creation() {
            let far = ConnId::Remote("far".to_string());
            let creating = (far.clone(), "fresh".to_string());
            assert!(refuses_creation(
                &creating,
                &far,
                "session 'fresh' already exists"
            ));
            assert!(!refuses_creation(&creating, &far, "pane 7 not found"));
            assert!(!refuses_creation(
                &creating,
                &far,
                "session 'refresh' not found"
            ));
            assert!(!refuses_creation(
                &creating,
                &ConnId::Local,
                "session 'fresh' already exists"
            ));
        }

        #[test]
        fn a_refused_alt_o_names_the_session_the_client_stayed_on() {
            let current = entry(&ConnId::Local, "gone");
            let previous = entry(&ConnId::Local, "main");
            let stayed = |sessions: &[&str]| {
                stayed_after_refused_switch(
                    &ConnId::Local,
                    "gone",
                    &live(sessions),
                    &current,
                    &previous,
                )
            };
            assert_eq!(stayed(&["main"]).as_deref(), Some("main"));
            assert_eq!(stayed(&["main", "gone"]), None, "the attach was accepted");
        }

        #[test]
        fn a_refused_alt_o_changes_nothing_once_the_names_have_moved_on() {
            let current = entry(&ConnId::Local, "third");
            let previous = entry(&ConnId::Local, "main");
            assert_eq!(
                stayed_after_refused_switch(
                    &ConnId::Local,
                    "gone",
                    &live(&["main", "third"]),
                    &current,
                    &previous,
                ),
                None
            );
        }
    }

    mod tree_focus {
        use super::super::current_tree_focus;
        use crate::client::registry::ConnId;
        use std::collections::HashSet;

        fn far() -> ConnId {
            ConnId::Remote("far".to_string())
        }

        fn subscribed(ids: &[ConnId]) -> HashSet<ConnId> {
            ids.iter().cloned().collect()
        }

        #[test]
        fn a_focus_on_the_subscribed_foreground_server_is_kept() {
            let kept = current_tree_focus(
                Some((far(), 3)),
                &subscribed(&[ConnId::Local, far()]),
                |c| *c == far(),
            );
            assert_eq!(kept, Some((far(), 3)));
        }

        #[test]
        fn a_focus_is_dropped_when_the_tree_is_no_longer_subscribed() {
            // Covers a dropped connection too: the reconcile forgets every
            // connection that is not live.
            let kept = current_tree_focus(Some((far(), 3)), &subscribed(&[ConnId::Local]), |c| {
                *c == far()
            });
            assert_eq!(kept, None);
        }

        #[test]
        fn a_focus_is_dropped_when_another_server_comes_to_the_foreground() {
            let kept = current_tree_focus(
                Some((far(), 3)),
                &subscribed(&[ConnId::Local, far()]),
                |c| *c == ConnId::Local,
            );
            assert_eq!(kept, None);
        }
    }

    fn local(name: &str) -> (ConnId, String) {
        (ConnId::Local, name.to_string())
    }

    fn pane(id: u64, is_focused: bool, cwd: Option<&str>) -> crate::protocol::PaneTreeEntry {
        crate::protocol::PaneTreeEntry {
            id,
            name: format!("p{id}"),
            is_focused,
            cwd: cwd.map(|s| s.to_string()),
        }
    }

    fn tab(
        id: u64,
        is_active: bool,
        panes: Vec<crate::protocol::PaneTreeEntry>,
    ) -> crate::protocol::TabTreeEntry {
        crate::protocol::TabTreeEntry {
            id,
            name: format!("t{id}"),
            panes,
            is_active,
        }
    }

    fn session(
        name: &str,
        is_current: bool,
        tabs: Vec<crate::protocol::TabTreeEntry>,
    ) -> crate::protocol::SessionTreeEntry {
        crate::protocol::SessionTreeEntry {
            name: name.to_string(),
            tabs,
            client_count: 1,
            is_current,
        }
    }

    /// The three qualifiers, all exercised at once: the answer is the CURRENT
    /// session's ACTIVE tab's FOCUSED pane, and every other tab names a focused
    /// pane of its own that must not be picked.
    #[test]
    fn focused_pane_takes_the_current_sessions_active_tabs_focused_pane() {
        let unfiled = vec![
            session(
                "other",
                false,
                vec![tab(1, true, vec![pane(10, true, Some("/wrong/session"))])],
            ),
            session(
                "mine",
                true,
                vec![
                    tab(2, false, vec![pane(20, true, Some("/wrong/tab"))]),
                    tab(
                        3,
                        true,
                        vec![
                            pane(30, false, Some("/wrong/pane")),
                            pane(31, true, Some("/right")),
                        ],
                    ),
                ],
            ),
        ];
        let found = focused_pane(&[], &unfiled).expect("a focused pane");
        assert_eq!(found.id, 31);
        assert_eq!(found.cwd.as_deref(), Some("/right"));
    }

    /// Sessions inside folders are searched too, not just the unfiled ones.
    #[test]
    fn focused_pane_looks_inside_folders() {
        let folders = vec![crate::protocol::FolderTreeEntry {
            name: "work".to_string(),
            sessions: vec![session(
                "mine",
                true,
                vec![tab(1, true, vec![pane(7, true, Some("/in/a/folder"))])],
            )],
        }];
        assert_eq!(focused_pane(&folders, &[]).map(|p| p.id), Some(7));
    }

    /// No session is the client's -- it is attached to nothing on this server.
    #[test]
    fn focused_pane_is_none_when_no_session_is_current() {
        let unfiled = vec![session(
            "other",
            false,
            vec![tab(1, true, vec![pane(10, true, Some("/somewhere"))])],
        )];
        assert!(focused_pane(&[], &unfiled).is_none());
    }

    /// `is_active` is `#[serde(default)]`, so a server too old to send it marks
    /// no tab -- which reads as "unknown", and unknown must produce nothing
    /// rather than a guess at the first tab.
    #[test]
    fn focused_pane_is_none_when_the_current_session_has_no_active_tab() {
        let unfiled = vec![session(
            "mine",
            true,
            vec![
                tab(1, false, vec![pane(10, true, Some("/a"))]),
                tab(2, false, vec![pane(11, true, Some("/b"))]),
            ],
        )];
        assert!(focused_pane(&[], &unfiled).is_none());
    }

    #[test]
    fn focused_pane_is_none_when_the_active_tab_marks_no_focused_pane() {
        let unfiled = vec![session(
            "mine",
            true,
            vec![tab(1, true, vec![pane(10, false, Some("/a"))])],
        )];
        assert!(focused_pane(&[], &unfiled).is_none());
    }

    /// The entry is returned whole so that one walk can feed both broadcasts;
    /// a pane whose cwd could not be read is still the focused PANE.
    #[test]
    fn focused_pane_still_names_the_pane_when_its_cwd_is_unreadable() {
        let unfiled = vec![session(
            "mine",
            true,
            vec![tab(1, true, vec![pane(42, true, None)])],
        )];
        let found = focused_pane(&[], &unfiled).expect("a focused pane");
        assert_eq!(found.id, 42);
        assert!(found.cwd.is_none(), "and the cwd half is honestly absent");
    }

    /// The reported bug: every tab marks one focused pane, so the first tab's
    /// pane must lose to the ACTIVE tab's.
    #[test]
    fn view_add_target_takes_the_active_tabs_focused_pane_not_the_first_tabs() {
        let unfiled = vec![session(
            "mine",
            true,
            vec![
                tab(1, false, vec![pane(10, true, None)]),
                tab(2, true, vec![pane(20, false, None), pane(21, true, None)]),
            ],
        )];
        assert_eq!(view_add_target(&[], &unfiled, None), Some(21));
    }

    /// An older peer sends no `is_active` at all (`#[serde(default)]`), so the
    /// only answer left is the first focused pane -- better than adding nothing.
    #[test]
    fn view_add_target_falls_back_to_the_first_focused_pane_without_an_active_tab() {
        let unfiled = vec![session(
            "mine",
            true,
            vec![
                tab(1, false, vec![pane(10, true, None)]),
                tab(2, false, vec![pane(20, true, None)]),
            ],
        )];
        assert_eq!(view_add_target(&[], &unfiled, None), Some(10));
    }

    /// A named session wins over `is_current`, and still resolves by ITS
    /// active tab -- the name comes from `current_attached`, which can lead the
    /// server's `is_current` right after a switch.
    #[test]
    fn view_add_target_resolves_a_named_session_by_its_active_tab() {
        let folders = vec![crate::protocol::FolderTreeEntry {
            name: "work".to_string(),
            sessions: vec![session(
                "named",
                false,
                vec![
                    tab(1, false, vec![pane(30, true, None)]),
                    tab(2, true, vec![pane(31, false, None), pane(32, true, None)]),
                ],
            )],
        }];
        let unfiled = vec![session(
            "current",
            true,
            vec![tab(3, true, vec![pane(40, true, None)])],
        )];
        assert_eq!(view_add_target(&folders, &unfiled, Some("named")), Some(32));
    }

    #[test]
    fn record_switch_sets_previous_on_change() {
        let mut current = Some(local("a"));
        let mut previous = None;

        record_switch(&mut current, &mut previous, ConnId::Local, "b".to_string());

        assert_eq!(current, Some(local("b")));
        assert_eq!(previous, Some(local("a")));
    }

    #[test]
    fn record_switch_ignores_same_session() {
        let mut current = Some(local("a"));
        let mut previous = Some(local("z"));

        record_switch(&mut current, &mut previous, ConnId::Local, "a".to_string());

        // No self-switch: current unchanged and previous is NOT clobbered.
        assert_eq!(current, Some(local("a")));
        assert_eq!(previous, Some(local("z")));
    }

    #[test]
    fn record_switch_from_empty_seeds_current() {
        let mut current: Option<(ConnId, String)> = None;
        let mut previous: Option<(ConnId, String)> = None;

        record_switch(&mut current, &mut previous, ConnId::Local, "a".to_string());

        assert_eq!(current, Some(local("a")));
        assert_eq!(previous, None);
    }

    #[test]
    fn record_switch_toggles_back_and_forth() {
        let mut current = Some(local("a"));
        let mut previous = None;

        // a -> b
        record_switch(&mut current, &mut previous, ConnId::Local, "b".to_string());
        assert_eq!(current, Some(local("b")));
        assert_eq!(previous, Some(local("a")));

        // Toggle back to previous (b -> a): repeated Alt-o must ping-pong.
        record_switch(&mut current, &mut previous, ConnId::Local, "a".to_string());
        assert_eq!(current, Some(local("a")));
        assert_eq!(previous, Some(local("b")));

        record_switch(&mut current, &mut previous, ConnId::Local, "b".to_string());
        assert_eq!(current, Some(local("b")));
        assert_eq!(previous, Some(local("a")));
    }

    #[test]
    fn a_move_into_another_session_arms_a_follow() {
        assert_eq!(
            move_follow_for(&ConnId::Local, "Macbook", "Work"),
            Some(local("Work"))
        );
    }

    #[test]
    fn a_move_within_the_pickers_session_arms_nothing_even_after_a_rename() {
        // The picker read `Macbook` from the server's tree. Whatever name the
        // client last recorded, such as a stale `main` from before a rename,
        // does not take part.
        assert_eq!(move_follow_for(&ConnId::Local, "Macbook", "Macbook"), None);
    }

    fn armed(conn: ConnId, session: &str) -> MoveFollow {
        let mut f = MoveFollow::default();
        f.arm((conn, session.to_string()));
        f
    }

    #[test]
    fn a_move_follow_is_recorded_when_the_tree_shows_the_target() {
        let mut f = armed(ConnId::Local, "other");
        assert_eq!(
            f.settle(&ConnId::Local, &ConnId::Local, Some("other")),
            Some(local("other"))
        );
        assert!(f.is_idle(), "settled once");
        assert_eq!(
            f.settle(&ConnId::Local, &ConnId::Local, Some("other")),
            None
        );
    }

    #[test]
    fn a_tree_still_on_the_source_records_nothing_and_keeps_waiting() {
        // A refused move, or a tree pushed before the move was handled.
        let mut f = armed(ConnId::Local, "other");
        assert_eq!(f.settle(&ConnId::Local, &ConnId::Local, Some("main")), None);
        assert!(!f.is_idle());
    }

    #[test]
    fn a_tree_from_another_connection_does_not_settle_a_move_follow() {
        let mut f = armed(ConnId::Local, "other");
        let mini = ConnId::Remote("mini".to_string());
        assert_eq!(f.settle(&mini, &ConnId::Local, Some("other")), None);
        assert!(!f.is_idle());
    }

    #[test]
    fn a_follow_on_a_connection_no_longer_in_front_is_dropped_unrecorded() {
        // The user switched servers before the answer came: a background
        // connection's session must never become the current one.
        let mini = ConnId::Remote("mini".to_string());
        let mut f = armed(mini.clone(), "build");
        assert_eq!(f.settle(&mini, &ConnId::Local, Some("build")), None);
        assert!(f.is_idle());
    }

    #[test]
    fn a_tree_from_before_the_tab_move_keeps_it_armed() {
        // The first tree predates the move, and the second is pushed after the
        // tab moved but before the server attached the requester to `other`.
        // Both still show the client in `main`.
        let mut f = armed(ConnId::Local, "other");
        for _ in 0..2 {
            assert_eq!(f.settle(&ConnId::Local, &ConnId::Local, Some("main")), None);
            assert!(!f.is_idle());
        }
        assert_eq!(
            f.settle(&ConnId::Local, &ConnId::Local, Some("other")),
            Some(local("other"))
        );
    }

    #[test]
    fn opening_a_picker_forgets_the_last_follow() {
        let mut f = armed(ConnId::Local, "other");
        f.picker_opened();
        assert!(f.is_idle());
        assert_eq!(
            f.settle(&ConnId::Local, &ConnId::Local, Some("other")),
            None
        );
    }

    #[test]
    fn a_dropped_connection_forgets_its_follow_and_only_its_own() {
        let mini = ConnId::Remote("mini".to_string());
        let mut f = armed(mini.clone(), "build");
        f.conn_dropped(&ConnId::Local);
        assert!(!f.is_idle(), "another connection's drop keeps it");
        f.conn_dropped(&mini);
        assert!(f.is_idle());
    }

    #[test]
    fn record_switch_tracks_remote_server() {
        let mut current = Some(local("a"));
        let mut previous = None;
        let remote = (ConnId::Remote("mini".to_string()), "build".to_string());

        record_switch(
            &mut current,
            &mut previous,
            ConnId::Remote("mini".to_string()),
            "build".to_string(),
        );

        assert_eq!(current, Some(remote));
        assert_eq!(previous, Some(local("a")));
    }

    /// The popup box: a framed float at (16, 5), 128x37, interior (17, 6, 126, 35).
    mod popup_client {
        use super::super::*;
        use crate::client::chrome::Chrome;
        use crate::config::sidebar::SidebarConfig;
        use crate::config::PopupPosition;
        use crate::protocol::{CellChange, PopupCells, RenderCell};
        use crate::server::layout::Rect;
        use crossterm::event::{KeyModifiers, MouseEvent};

        fn float_box() -> PopupBox {
            crate::client::popup::popup_box(
                PopupPosition::Float,
                (80, 80),
                (160, 48),
                Rect {
                    x: 34,
                    y: 0,
                    width: 126,
                    height: 48,
                },
            )
        }

        fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
            MouseEvent {
                kind,
                column,
                row,
                modifiers: KeyModifiers::NONE,
            }
        }

        fn down(column: u16, row: u16) -> MouseEvent {
            mouse(MouseEventKind::Down(MouseButton::Left), column, row)
        }

        #[test]
        fn a_press_inside_the_interior_is_interior_local() {
            let b = float_box();
            assert_eq!(
                popup_pointer(&b, None, &down(17, 6)),
                Some(PopupPointer::Interior(0, 0))
            );
            assert_eq!(
                popup_pointer(&b, None, &down(20, 10)),
                Some(PopupPointer::Interior(3, 4))
            );
        }

        #[test]
        fn the_box_claims_a_press_over_a_sidebar() {
            // Column 20 is inside the 34-column sidebar and inside the float.
            let b = float_box();
            assert_eq!(
                popup_pointer(&b, None, &down(20, 10)),
                Some(PopupPointer::Interior(3, 4))
            );
        }

        #[test]
        fn a_press_on_the_frame_is_swallowed() {
            let b = float_box();
            for (x, y) in [(16, 5), (16, 20), (143, 20), (60, 5), (60, 41)] {
                assert_eq!(
                    popup_pointer(&b, None, &down(x, y)),
                    Some(PopupPointer::Frame),
                    "({x}, {y})"
                );
            }
            assert_eq!(
                popup_pointer(&b, None, &mouse(MouseEventKind::ScrollUp, 16, 20)),
                Some(PopupPointer::Frame),
                "the wheel too"
            );
        }

        #[test]
        fn outside_the_box_the_popup_has_no_claim() {
            let b = float_box();
            for (x, y) in [(15, 5), (144, 20), (60, 4), (60, 42), (0, 0)] {
                assert_eq!(popup_pointer(&b, None, &down(x, y)), None, "({x}, {y})");
            }
        }

        #[test]
        fn the_wheel_in_the_interior_goes_to_the_popup() {
            let b = float_box();
            assert_eq!(
                popup_pointer(&b, None, &mouse(MouseEventKind::ScrollDown, 30, 12)),
                Some(PopupPointer::Interior(13, 6))
            );
        }

        #[test]
        fn a_drag_that_began_in_the_popup_clamps_into_the_interior() {
            let b = float_box();
            let drag = |x, y| mouse(MouseEventKind::Drag(MouseButton::Left), x, y);
            let grab = Some(MouseGrab::Popup);
            // Out over the sidebar, above and below the box.
            assert_eq!(
                popup_pointer(&b, grab, &drag(0, 0)),
                Some(PopupPointer::Interior(0, 0))
            );
            assert_eq!(
                popup_pointer(&b, grab, &drag(159, 47)),
                Some(PopupPointer::Interior(125, 34))
            );
            assert_eq!(
                popup_pointer(
                    &b,
                    grab,
                    &mouse(MouseEventKind::Up(MouseButton::Left), 0, 0)
                ),
                Some(PopupPointer::Interior(0, 0)),
                "the release too"
            );
        }

        #[test]
        fn a_drag_that_began_elsewhere_is_not_the_popups() {
            let b = float_box();
            let drag = mouse(MouseEventKind::Drag(MouseButton::Left), 60, 20);
            assert_eq!(popup_pointer(&b, Some(MouseGrab::Content), &drag), None);
            assert_eq!(
                popup_pointer(
                    &b,
                    Some(MouseGrab::Panel {
                        sidebar: 0,
                        panel: 0
                    }),
                    &drag
                ),
                None
            );
            // With no press behind it, motion over the box is swallowed.
            assert_eq!(popup_pointer(&b, None, &drag), Some(PopupPointer::Frame));
        }

        fn layer(cols: u16, rows: u16, fill: char) -> Box<PopupCells> {
            let cell = RenderCell {
                c: fill,
                ..RenderCell::default()
            };
            Box::new(PopupCells {
                pane_id: 7,
                cols,
                rows,
                cursor_x: 2,
                cursor_y: 1,
                cursor_visible: true,
                cursor_style: 2,
                cells: Some(vec![vec![cell; cols as usize]; rows as usize]),
                changes: Vec::new(),
            })
        }

        fn sidebar_chrome() -> Chrome {
            let cfg: Vec<SidebarConfig> = toml::from_str::<crate::config::Config>(
                "[[sidebar]]\nedge = \"left\"\nsize = 34\nvisible = true\n[[sidebar.panel]]\nplugin = \"sessions\"\n",
            )
            .expect("config")
            .sidebar;
            Chrome::from_config(&cfg)
        }

        fn setup() -> (
            Renderer,
            Chrome,
            PopupState,
            crate::config::theme::CompositorTheme,
        ) {
            (
                Renderer::new(160, 48),
                sidebar_chrome(),
                PopupState::from_config(&Config::default()),
                crate::config::theme::CompositorTheme::default(),
            )
        }

        #[test]
        fn a_layer_puts_the_box_over_the_sidebar_and_owns_cursor_and_pane_rect() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let frame = sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap()
            .expect("a popup frame");
            let rect = renderer.popup_rect().expect("the box is up");
            assert_eq!(
                rect,
                Rect {
                    x: 16,
                    y: 5,
                    width: 128,
                    height: 37
                },
                "over the sidebar's columns"
            );
            // The cursor is the layer's, offset to the interior origin (17, 6).
            assert_eq!(frame.cursor, (19, 7, true, 2));
            // The pane rect is the SHARED interior, not the box's.
            let r = frame.focused_pane_rect;
            assert_eq!((r.x, r.y, r.width, r.height), (17, 6, 4, 2));
            assert_eq!(renderer.rect_origin(), (0, 0));
        }

        #[test]
        fn a_later_diff_is_applied_to_the_held_layer() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            let mut diff = layer(4, 2, 'x');
            diff.cells = None;
            diff.changes = vec![CellChange {
                x: 1,
                y: 0,
                cell: RenderCell {
                    c: 'q',
                    ..RenderCell::default()
                },
            }];
            sync_popup(
                Some(diff),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert_eq!(renderer.held_layer().unwrap().cells[0][1].c, 'q');
            assert_eq!(renderer.held_layer().unwrap().cells[0][0].c, 'x');
        }

        #[test]
        fn a_frame_that_changes_nothing_in_the_layer_only_moves_the_cursor() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            let grid = renderer.popup_cells().unwrap().as_ptr();
            let mut idle = layer(4, 2, 'x');
            idle.cells = None;
            idle.cursor_x = 3;
            let frame = sync_popup(
                Some(idle),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap()
            .expect("still up");
            assert_eq!(
                renderer.popup_cells().unwrap().as_ptr(),
                grid,
                "the box grid is not rebuilt"
            );
            assert_eq!(frame.cursor, (20, 7, true, 2));
            assert_eq!(renderer.held_layer().unwrap().cursor_x, 3);
        }

        #[test]
        fn a_layer_opened_by_a_named_key_is_placed_where_the_key_said() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            popup.toggle(
                &popup_key(&attached),
                Some(PopupPosition::Right.into()),
                false,
            );
            for _ in 0..2 {
                sync_popup(
                    Some(layer(4, 2, 'x')),
                    &mut popup,
                    &chrome,
                    &mut renderer,
                    &attached,
                    &theme,
                )
                .unwrap();
                assert_eq!(
                    renderer.popup_box().map(|b| b.frame),
                    Some(crate::client::popup::PopupFrame::OpenRight)
                );
            }
            // Another tab's popup, opened plainly: the configured float.
            let mut other = layer(4, 2, 'y');
            other.pane_id = 9;
            sync_popup(
                Some(other),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert_eq!(
                renderer.popup_box().map(|b| b.frame),
                Some(crate::client::popup::PopupFrame::Full)
            );
            // Back on the first tab, its popup is still on the right.
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert_eq!(
                renderer.popup_box().map(|b| b.frame),
                Some(crate::client::popup::PopupFrame::OpenRight)
            );
            // Closed: the box stays the drawer, so the hidden popup keeps its
            // size, and a plain reopen is the configured float.
            popup.toggle(&popup_key(&attached), None, true);
            sync_popup(None, &mut popup, &chrome, &mut renderer, &attached, &theme).unwrap();
            assert_eq!(
                popup_box_now(&popup, &chrome, &renderer, &attached).frame,
                crate::client::popup::PopupFrame::OpenRight
            );
            popup.toggle(&popup_key(&attached), None, false);
            assert_eq!(
                popup_box_now(&popup, &chrome, &renderer, &attached).frame,
                crate::client::popup::PopupFrame::Full
            );
        }

        #[test]
        fn a_tab_switch_away_from_a_named_popup_and_back_announces_nothing() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let conn = ConnId::Local;
            // The first box the server hears of, at attach.
            assert!(popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn).is_some());
            // Tab 1: open on the right. The open announces the drawer.
            popup.toggle(
                &popup_key(&attached),
                Some(PopupPosition::Right.into()),
                false,
            );
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn),
                Some((99, 45))
            );
            sync_popup(
                Some(layer(99, 45, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn),
                None
            );
            // Tab 2 has no popup: its frames carry no layer. The box is still the
            // right drawer, which the server already has.
            sync_popup(None, &mut popup, &chrome, &mut renderer, &attached, &theme).unwrap();
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn),
                None,
                "no float is announced for a tab with no popup"
            );
            // Back on tab 1: the drawer, at the size it already has.
            sync_popup(
                Some(layer(99, 45, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn),
                None
            );
        }

        #[test]
        fn a_terminal_resize_while_the_popup_is_hidden_still_announces_its_box() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let conn = ConnId::Local;
            popup.toggle(
                &popup_key(&attached),
                Some(PopupPosition::Right.into()),
                false,
            );
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn),
                Some((99, 45))
            );
            sync_popup(
                Some(layer(99, 45, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            popup.toggle(&popup_key(&attached), None, true);
            sync_popup(None, &mut popup, &chrome, &mut renderer, &attached, &theme).unwrap();
            // The terminal grows while the popup is hidden. The server must hear
            // the new want, or this client's old one keeps capping the size every
            // other client's popup gets.
            renderer.resize(200, 60);
            let grown = popup_size_to_send(&mut popup, &chrome, &renderer, &attached, &conn)
                .expect("the new box is announced");
            assert!(grown.0 > 99 && grown.1 > 45, "{grown:?}");
            assert_eq!(
                popup_box_now(&popup, &chrome, &renderer, &attached).frame,
                crate::client::popup::PopupFrame::OpenRight,
                "still the drawer it was last placed as"
            );
        }

        fn status_of(session: &str) -> crate::server::compositor::StatusInfo {
            crate::server::compositor::StatusInfo {
                mode: "NORMAL".to_string(),
                session_name: session.to_string(),
                tabs: Vec::new(),
                layout_mode: "bsp".to_string(),
                search_info: None,
            }
        }

        #[test]
        fn a_stale_frame_from_the_session_left_leaves_the_new_sessions_records() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let main = Some((ConnId::Local, "main".to_string()));
            let other = Some((ConnId::Local, "other".to_string()));
            // "other" left a popup open on the right; then "main" opened one at
            // the bottom.
            popup.toggle(&popup_key(&other), Some(PopupPosition::Right.into()), false);
            popup.bind_layer(&popup_key(&other), Some(9));
            popup.toggle(&popup_key(&main), Some(PopupPosition::Bottom.into()), false);
            popup.bind_layer(&popup_key(&main), Some(7));
            // The user attaches to "other". A frame "main" queued before the
            // switch arrives after it.
            let current = other.clone();
            let status = status_of("main");
            let attached = frame_attached(&current, Some(&status));
            assert_eq!(attached, main, "the frame is main's");
            popup.prune(&popup_key(&attached), &[7]);
            let mut stale = layer(4, 2, 'x');
            stale.pane_id = 7;
            sync_popup(
                Some(stale),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            // other's frame, with its popup 9, still finds it on the right.
            let status = status_of("other");
            let attached = frame_attached(&current, Some(&status));
            popup.prune(&popup_key(&attached), &[9]);
            let mut own = layer(4, 2, 'y');
            own.pane_id = 9;
            sync_popup(
                Some(own),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert_eq!(
                renderer.popup_box().map(|b| b.frame),
                Some(crate::client::popup::PopupFrame::OpenRight)
            );
            // A server too old to describe its bar sends no status: the frame
            // is taken as the attached session's, as before.
            assert_eq!(frame_attached(&current, None), current);
        }

        #[test]
        fn switching_between_two_open_popups_at_different_positions_announces_each_box() {
            // Accepted: one terminal size per session, so two tabs whose popups
            // are open at different positions resize the popups on a switch.
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let conn = ConnId::Local;
            let key = popup_key(&attached);
            let send = |popup: &mut PopupState, renderer: &Renderer| {
                popup_size_to_send(popup, &chrome, renderer, &attached, &conn)
            };
            let show = |popup: &mut PopupState, renderer: &mut Renderer, pane: u64| {
                let mut l = layer(4, 2, 'x');
                l.pane_id = pane;
                sync_popup(Some(l), popup, &chrome, renderer, &attached, &theme).unwrap();
            };
            // Tab 1: a right drawer.
            popup.toggle(&key, Some(PopupPosition::Right.into()), false);
            let right = send(&mut popup, &renderer).expect("right announced");
            show(&mut popup, &mut renderer, 7);
            // Tab 2: no popup at first, then a bottom drawer.
            sync_popup(None, &mut popup, &chrome, &mut renderer, &attached, &theme).unwrap();
            assert_eq!(send(&mut popup, &renderer), None);
            popup.toggle(&key, Some(PopupPosition::Bottom.into()), false);
            let bottom = send(&mut popup, &renderer).expect("bottom announced");
            assert_ne!(bottom, right);
            show(&mut popup, &mut renderer, 9);
            // Each switch between the two announces the box it shows.
            show(&mut popup, &mut renderer, 7);
            assert_eq!(send(&mut popup, &renderer), Some(right));
            show(&mut popup, &mut renderer, 9);
            assert_eq!(send(&mut popup, &renderer), Some(bottom));
        }

        #[test]
        fn a_local_rename_renames_the_session_a_fallback_reattaches_to() {
            let (_, _, mut popup, _) = setup();
            let far = ConnId::Remote("far".to_string());
            let mut current = Some((far.clone(), "work".to_string()));
            let mut previous = None;
            let mut last_local = Some("work".to_string());
            // A session of the same name on a remote is not the local one.
            apply_session_rename(
                &far,
                "work",
                "play",
                &mut current,
                &mut previous,
                &mut last_local,
                &mut popup,
            );
            assert_eq!(last_local.as_deref(), Some("work"));
            apply_session_rename(
                &ConnId::Local,
                "work",
                "home",
                &mut current,
                &mut previous,
                &mut last_local,
                &mut popup,
            );
            assert_eq!(last_local.as_deref(), Some("home"));
            assert_eq!(current, Some((far, "play".to_string())));
        }

        #[test]
        fn renaming_the_attached_session_keeps_its_named_popup_where_it_is() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let mut current = Some((ConnId::Local, "main".to_string()));
            let mut previous = Some((ConnId::Local, "old".to_string()));
            let conn = ConnId::Local;
            popup.toggle(
                &popup_key(&current),
                Some(PopupPosition::Right.into()),
                false,
            );
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &current, &conn),
                Some((99, 45))
            );
            sync_popup(
                Some(layer(99, 45, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &current,
                &theme,
            )
            .unwrap();

            let mut last_local = Some("main".to_string());
            apply_session_rename(
                &conn,
                "main",
                "work",
                &mut current,
                &mut previous,
                &mut last_local,
                &mut popup,
            );
            assert_eq!(current, Some((ConnId::Local, "work".to_string())));
            assert_eq!(
                previous,
                Some((ConnId::Local, "old".to_string())),
                "only the renamed one"
            );

            // The next frame names the new session.
            let status = status_of("work");
            let frame_session = frame_attached(&current, Some(&status));
            assert_eq!(frame_session, current);
            popup.prune(&popup_key(&frame_session), &[7]);
            sync_popup(
                Some(layer(99, 45, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &frame_session,
                &theme,
            )
            .unwrap();
            let wanted = popup_box_now(&popup, &chrome, &renderer, &current);
            assert_eq!(
                wanted.frame,
                crate::client::popup::PopupFrame::OpenRight,
                "the position survives"
            );
            assert_eq!(
                renderer.popup_box(),
                Some(wanted),
                "placed and wanted agree"
            );
            assert_eq!(
                popup_size_to_send(&mut popup, &chrome, &renderer, &current, &conn),
                None,
                "the announced box is the one already sent"
            );
            let inside = down(wanted.interior.x, wanted.interior.y);
            assert_eq!(
                popup_hit(renderer.popup_box(), &wanted, None, &inside),
                Some(PopupPointer::Interior(0, 0)),
                "the mouse reaches the popup"
            );
        }

        #[test]
        fn a_popup_key_inside_a_view_is_swallowed() {
            let (renderer, chrome, mut popup, _) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let mut cmd = RemuxCommand::PopupToggle(Some(PopupPosition::Right.into()));
            assert_eq!(
                plan_popup_toggle(&mut cmd, &mut popup, &renderer, &attached, true),
                PopupToggleStep::Swallow
            );
            assert!(!popup.is_opening(), "nothing is recorded as an open");
            assert_eq!(
                popup_box_now(&popup, &chrome, &renderer, &attached).frame,
                crate::client::popup::PopupFrame::Full
            );
        }

        #[test]
        fn a_second_popup_key_before_the_first_layer_closes_it() {
            let (renderer, chrome, mut popup, _) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let mut open = RemuxCommand::PopupToggle(Some(PopupPosition::Right.into()));
            assert_eq!(
                plan_popup_toggle(&mut open, &mut popup, &renderer, &attached, false),
                PopupToggleStep::Forward
            );
            assert_eq!(
                open,
                RemuxCommand::PopupToggle(None),
                "the server learns no position"
            );
            assert!(popup.is_opening());
            let mut again = RemuxCommand::PopupToggle(Some(PopupPosition::Bottom.into()));
            assert_eq!(
                plan_popup_toggle(&mut again, &mut popup, &renderer, &attached, false),
                PopupToggleStep::Forward
            );
            assert!(
                !popup.is_opening(),
                "the second key closes the popup being opened"
            );
            assert_eq!(
                popup_box_now(&popup, &chrome, &renderer, &attached).frame,
                crate::client::popup::PopupFrame::Full
            );
            let mut other = RemuxCommand::TabNew;
            assert_eq!(
                plan_popup_toggle(&mut other, &mut popup, &renderer, &attached, false),
                PopupToggleStep::NotAToggle
            );
        }

        #[test]
        fn a_sized_popup_key_opens_at_its_size_and_the_server_learns_neither() {
            let (renderer, chrome, mut popup, _) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let plain = popup_box_now(&popup, &chrome, &renderer, &attached);
            let mut open = RemuxCommand::PopupToggle(Some(crate::config::PopupPlacement {
                position: PopupPosition::Float,
                size: Some(crate::config::PopupSize {
                    width: Some(30),
                    height: Some(30),
                }),
            }));
            assert_eq!(
                plan_popup_toggle(&mut open, &mut popup, &renderer, &attached, false),
                PopupToggleStep::Forward
            );
            assert_eq!(open, RemuxCommand::PopupToggle(None));
            let sized = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert_eq!(sized.frame, crate::client::popup::PopupFrame::Full);
            assert!(
                sized.rect.width < plain.rect.width && sized.rect.height < plain.rect.height,
                "{sized:?} should be smaller than {plain:?}"
            );
        }

        #[test]
        fn no_layer_drops_the_box() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            assert!(
                sync_popup(None, &mut popup, &chrome, &mut renderer, &attached, &theme)
                    .unwrap()
                    .is_none()
            );
            assert_eq!(renderer.popup_rect(), None);
            assert!(renderer.held_layer().is_none());
        }

        #[test]
        fn a_diff_with_nothing_to_apply_it_to_drops_the_box_and_asks_again() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            let placed = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert!(popup.announce(&ConnId::Local, &placed).is_some());
            assert!(popup.announce(&ConnId::Local, &placed).is_none());
            let mut diff = layer(4, 2, 'x');
            diff.cells = None;
            assert!(sync_popup(
                Some(diff),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme
            )
            .unwrap()
            .is_none());
            assert_eq!(renderer.popup_rect(), None);
            // The next pass re-announces the box, and the server answers that
            // with a full frame that carries the whole layer.
            assert!(popup.announce(&ConnId::Local, &placed).is_some());
        }

        #[test]
        fn switching_server_drops_the_layer() {
            // `switch_to_server` clears the box before the new foreground is
            // handed the screen.
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            renderer.clear_popup();
            assert_eq!(renderer.popup_rect(), None);
        }

        #[test]
        fn the_box_on_screen_is_hit_tested_and_swallows_until_the_wanted_one_replaces_it() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            assert_eq!(
                popup_hit(renderer.popup_box(), &float_box(), None, &down(20, 10)),
                None,
                "no box on screen"
            );
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            let shown = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert_eq!(renderer.popup_box(), Some(shown));
            assert_eq!(
                popup_hit(renderer.popup_box(), &shown, None, &down(20, 10)),
                Some(PopupPointer::Interior(3, 4))
            );

            // A reload makes it a left drawer, before the server has answered
            // the new size: the float is still what is on screen.
            let mut config = Config::default();
            config.appearance.popup_position = PopupPosition::Left;
            assert!(popup.apply_config(&config));
            let wanted = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert_ne!(wanted, shown);
            // (20, 10) is over the sidebar, inside the float but outside the
            // drawer: it must not reach the sidebar beneath the visible box.
            assert_eq!(
                popup_hit(renderer.popup_box(), &wanted, None, &down(20, 10)),
                Some(PopupPointer::Frame)
            );
            // Outside the box on screen the popup has no claim.
            assert_eq!(
                popup_hit(renderer.popup_box(), &wanted, None, &down(150, 2)),
                None
            );
            // A drag the popup grabbed is swallowed too, release included.
            let up = mouse(MouseEventKind::Up(MouseButton::Left), 150, 2);
            assert_eq!(
                popup_hit(renderer.popup_box(), &wanted, Some(MouseGrab::Popup), &up),
                Some(PopupPointer::Frame)
            );
        }

        #[test]
        fn only_a_left_press_outside_the_box_dismisses_the_popup() {
            let b = float_box();
            let pointer = |m: &MouseEvent| popup_pointer(&b, None, m);
            let mut state = PopupState::from_config(&Config::default());
            let outside = down(150, 2);
            assert!(dismisses_popup(
                &mut state,
                true,
                pointer(&outside),
                &outside
            ));

            let interior = down(20, 10);
            let frame = down(16, 5);
            for m in [&interior, &frame] {
                assert!(!dismisses_popup(&mut state, true, pointer(m), m), "{m:?}");
            }

            let right = mouse(MouseEventKind::Down(MouseButton::Right), 150, 2);
            let wheel = mouse(MouseEventKind::ScrollUp, 150, 2);
            let drag = mouse(MouseEventKind::Drag(MouseButton::Left), 150, 2);
            let up = mouse(MouseEventKind::Up(MouseButton::Left), 150, 2);
            for m in [&right, &wheel, &drag, &up] {
                assert!(!dismisses_popup(&mut state, true, pointer(m), m), "{m:?}");
            }

            assert!(
                !dismisses_popup(&mut state, false, None, &outside),
                "no popup on screen"
            );
        }

        #[test]
        fn a_press_before_the_first_layer_cancels_the_pending_open() {
            let mut state = PopupState::from_config(&Config::default());
            state.toggle("main", None, false);
            assert!(state.is_opening());

            // No box on screen yet, so the popup has no claim on the press.
            let outside = down(150, 2);
            assert!(dismisses_popup(&mut state, false, None, &outside));
            assert!(!state.is_opening(), "the open the server cancelled");

            // Without a pending open there is nothing to dismiss.
            assert!(!dismisses_popup(&mut state, false, None, &outside));
        }

        #[test]
        fn a_press_the_client_answers_closes_the_popup_without_toggling_it() {
            match popup_dismiss_message() {
                ClientMessage::MouseClick {
                    x,
                    y,
                    pane_id,
                    release,
                    popup,
                } => {
                    assert_eq!((x, y), (u16::MAX, u16::MAX), "off every region");
                    assert_eq!(pane_id, None);
                    assert!(!release && !popup, "a plain press");
                }
                other => panic!("expected a press that only dismisses, got {other:?}"),
            }
        }

        #[test]
        fn a_resize_while_the_popup_is_up_resizes_the_popup_not_the_layout() {
            let (mut renderer, chrome, mut popup, theme) = setup();
            let attached = Some((ConnId::Local, "main".to_string()));
            // No popup up: the command is not the popup's.
            assert!(!intercept_popup_resize(
                &RemuxCommand::ResizeRight(5),
                &mut popup,
                &chrome,
                &renderer,
                &attached
            ));
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            let before = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert!(intercept_popup_resize(
                &RemuxCommand::ResizeRight(5),
                &mut popup,
                &chrome,
                &renderer,
                &attached
            ));
            let after = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert!(after.rect.width > before.rect.width);
            // Not a resize: left alone.
            assert!(!intercept_popup_resize(
                &RemuxCommand::PaneFocusLeft,
                &mut popup,
                &chrome,
                &renderer,
                &attached
            ));
        }

        #[test]
        fn a_drawer_consumes_a_resize_on_the_axis_it_ignores_without_changing() {
            let (mut renderer, chrome, _, theme) = setup();
            let mut config = Config::default();
            config.appearance.popup_position = PopupPosition::Left;
            let mut popup = PopupState::from_config(&config);
            let attached = Some((ConnId::Local, "main".to_string()));
            sync_popup(
                Some(layer(4, 2, 'x')),
                &mut popup,
                &chrome,
                &mut renderer,
                &attached,
                &theme,
            )
            .unwrap();
            let before = popup_box_now(&popup, &chrome, &renderer, &attached);
            assert!(intercept_popup_resize(
                &RemuxCommand::ResizeDown(5),
                &mut popup,
                &chrome,
                &renderer,
                &attached
            ));
            assert_eq!(popup_box_now(&popup, &chrome, &renderer, &attached), before);
        }
    }

    mod view_drag {
        use super::super::*;
        use crate::client::view::{view_split_at, view_split_sides, ClientView, ViewCell};
        use crate::server::layout::{grab_offset, ColumnsLayout, LayoutMode, Rect};

        const CONTENT: Rect = Rect {
            x: 20,
            y: 0,
            width: 107,
            height: 30,
        };

        fn columns(n: u64) -> ClientView {
            let mut v = ClientView::new("v".into());
            v.layout = LayoutMode::Columns(ColumnsLayout);
            v.cells = (1..=n)
                .map(|id| ViewCell {
                    id,
                    conn: ConnId::Local,
                    pane_id: id,
                    snapshot: None,
                    exited: false,
                    disconnected: false,
                    unavailable: None,
                    pending: None,
                    title: None,
                })
                .collect();
            v
        }

        /// A press on the first band of `v`, in content-local `(x, y)`.
        fn press(v: &ClientView, x: u16, y: u16) -> ResizeDrag {
            let area = Rect {
                x: 0,
                y: 0,
                ..CONTENT
            };
            let split = view_split_at(v, area, &crate::config::BorderStyle::TmuxStyle, x, y)
                .expect("a band at the press");
            let sides = view_split_sides(v, &split.path).expect("sides");
            let grab = grab_offset(&split, x, y);
            ResizeDrag::view_split(v.id, split, sides, grab, (CONTENT.x + x, y))
        }

        fn asked(drag: &ResizeDrag) -> Option<f32> {
            match drag.press {
                PressState::View { ratio, .. } => ratio,
                PressState::Sidebar(_) => None,
            }
        }

        #[test]
        fn a_motion_along_the_divider_asks_for_nothing() {
            let views = [columns(2)];
            let mut drag = press(&views[0], 53, 5);
            for y in [6, 9, 2] {
                assert!(move_view_drag(
                    CONTENT,
                    &views,
                    Some(0),
                    &mut drag,
                    (CONTENT.x + 53, y)
                ));
            }
            assert_eq!(asked(&drag), None);
            assert_eq!(drag.gesture.deadline(), None);
            assert!(move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 56, 5)
            ));
            assert!(asked(&drag).is_some());
            assert!(drag.gesture.deadline().is_some());
        }

        #[test]
        fn a_motion_back_to_the_press_after_a_send_still_asks() {
            let views = [columns(2)];
            let mut drag = press(&views[0], 53, 5);
            assert!(move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 58, 5)
            ));
            let away = asked(&drag);
            assert!(move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 53, 5)
            ));
            assert!(asked(&drag).is_some() && asked(&drag) != away);
        }

        #[test]
        fn an_owed_ratio_is_dropped_when_the_split_holds_other_cells() {
            let mut views = [columns(3)];
            let mut drag = press(&views[0], 35, 5);
            assert!(move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 40, 5)
            ));
            assert!(drag.gesture.deadline().is_some(), "a ratio is owed");
            views[0].cells.remove(0);
            assert!(!move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 41, 5)
            ));
            assert_eq!(
                asked(&drag),
                None,
                "the owed ratio must not reach another split"
            );
        }

        /// The tick and the release send through `owed_view_ratio`, with no
        /// motion of their own, so a cell removed inside the interval reaches
        /// them first.
        #[test]
        fn the_owed_send_rechecks_the_split() {
            let mut views = [columns(3)];
            let mut drag = press(&views[0], 35, 5);
            assert!(move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 40, 5)
            ));
            let msg = owed_view_ratio(CONTENT, &views, Some(0), &mut drag);
            let Some(ClientMessage::ViewSetSplitRatio {
                first_cells,
                second_cells,
                ..
            }) = msg
            else {
                panic!("a ratio is owed: {msg:?}");
            };
            assert_eq!((first_cells, second_cells), (vec![1], vec![2, 3]));
            views[0].cells.remove(0);
            assert!(owed_view_ratio(CONTENT, &views, Some(0), &mut drag).is_none());
            assert_eq!(asked(&drag), None);
            views[0] = columns(3);
            assert!(
                owed_view_ratio(CONTENT, &views, Some(0), &mut drag).is_none(),
                "a dropped ratio stays dropped"
            );
        }

        #[test]
        fn the_owed_send_is_dropped_on_another_view() {
            let views = [columns(3)];
            let mut drag = press(&views[0], 35, 5);
            assert!(move_view_drag(
                CONTENT,
                &views,
                Some(0),
                &mut drag,
                (CONTENT.x + 40, 5)
            ));
            assert!(owed_view_ratio(CONTENT, &views, None, &mut drag).is_none());
        }

        #[test]
        fn a_drag_ends_when_another_view_is_on_screen() {
            let mut other = columns(2);
            other.id = 9;
            let views = [columns(2), other];
            let mut drag = press(&views[0], 53, 5);
            assert!(!move_view_drag(
                CONTENT,
                &views,
                Some(1),
                &mut drag,
                (CONTENT.x + 58, 5)
            ));
            assert!(!move_view_drag(
                CONTENT,
                &views,
                None,
                &mut drag,
                (CONTENT.x + 58, 5)
            ));
        }
    }
}
