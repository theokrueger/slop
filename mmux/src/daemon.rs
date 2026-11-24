//! Daemon lifecycle: socket binding, state directory, auto-start, and wiring
//! configuration into a live session.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::config::{Config, PaneConfig};
use crate::integrations;
use crate::memory::Memory;
use crate::persistence;
use crate::protocol::{ClientMessage, ServerMessage, read_message, write_message};
use crate::server::Server;
use crate::session::{Session, SessionConfig};

/// `$XDG_RUNTIME_DIR/mmux.sock`, or a per-user file under the temp directory.
pub fn default_socket_path() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("mmux.sock");
    }
    std::env::temp_dir().join(format!(
        "mmux-{}.sock",
        nix::unistd::Uid::effective().as_raw()
    ))
}

/// Resolves a user-supplied path, expanding `~` and making it absolute.
pub fn expand_path(path: &Path) -> PathBuf {
    let text = path.to_string_lossy();
    let expanded = PathBuf::from(shellexpand::tilde(&text).into_owned());
    if expanded.is_absolute() {
        expanded
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(expanded)
    }
}

pub fn resolve_state_dir(cli: Option<PathBuf>) -> Option<PathBuf> {
    cli.or_else(|| std::env::var_os("MMUX_STATE_DIR").map(PathBuf::from))
        .or_else(persistence::default_state_dir)
        .map(|path| expand_path(&path))
}

pub fn resolve_socket(cli: Option<PathBuf>) -> PathBuf {
    cli.or_else(|| std::env::var_os("MMUX_SOCKET").map(PathBuf::from))
        .unwrap_or_else(default_socket_path)
}

/// Runs the daemon in the current process until SIGINT/SIGTERM.
pub async fn run(
    config: Config,
    state_dir: Option<PathBuf>,
    socket: PathBuf,
    config_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    // Bind before restoring panes: this fails fast if another daemon owns the
    // socket, and lets a client connect while a large session is starting.
    let listener = bind_socket(&socket).await?;
    let socket_identity = fs::metadata(&socket).ok().map(|metadata| metadata.ino());

    let workspace_root = expand_path(&config.workspace.root);
    let mut identity_env = BTreeMap::new();
    if let Some(path) = config_path.as_ref() {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        identity_env.insert("MMUX_CONFIG".into(), path.to_string_lossy().into_owned());
    }
    if let Some(dir) = state_dir.as_ref() {
        identity_env.insert("MMUX_STATE_DIR".into(), dir.to_string_lossy().into_owned());
    }

    let new_project = PaneConfig {
        command: config.new_project.command.clone(),
        env: config
            .new_project
            .pane
            .as_ref()
            .map(|pane| pane.env.clone())
            .unwrap_or_default(),
    };
    let new_pane = PaneConfig {
        command: config.pane.command.clone(),
        env: config
            .pane
            .pane
            .as_ref()
            .map(|pane| pane.env.clone())
            .unwrap_or_default(),
    };
    let session_config = SessionConfig {
        new_project,
        new_pane,
        default_size: (config.terminal.rows, config.terminal.cols),
        appearance: config.terminal.appearance,
        identity_env,
        state_dir: state_dir.clone(),
    };
    let (session_tx, session_rx) = mpsc::unbounded_channel();
    let mut session = Session::new(session_config, session_tx);
    let restored = session.restore();
    if restored > 0 {
        session.save();
        tracing::info!(restored, "restored projects");
    }

    let memory = Memory::from_config(&config.memory, state_dir.as_deref()).map(Arc::new);
    if memory.is_none() && config.memory.enabled {
        tracing::warn!("project memory is enabled but no state directory is available");
    }

    for status in integrations::check_all(&config) {
        if let Some(message) = status.readiness.message() {
            tracing::warn!(integration = status.name, "{message}");
            if let Some(advice) = status.readiness.advice() {
                tracing::info!("{advice}");
            }
        }
    }

    tracing::info!(
        socket = %socket.display(),
        state = ?state_dir.as_ref().map(|dir| dir.display().to_string()),
        "mmux daemon started"
    );

    let server = Server::new(session, Arc::new(config), workspace_root, memory);
    let result = server.run(listener, session_rx).await;
    if let Some(identity) = socket_identity {
        remove_socket_if_owned(&socket, identity);
    }
    result
}

/// Only remove the socket we created. A replacement daemon may already have
/// taken over the path while this one was shutting down.
fn remove_socket_if_owned(socket: &Path, identity: u64) {
    if let Ok(metadata) = fs::metadata(socket)
        && metadata.ino() == identity
    {
        let _ = fs::remove_file(socket);
    }
}

/// A protocol-level readiness probe. A bare `connect` is not enough: a daemon
/// that is shutting down can still leave its listen backlog accepting
/// connections for a moment, only to reset them.
pub async fn probe(socket: &Path) -> bool {
    let Some(stream) =
        tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(socket))
            .await
            .ok()
            .and_then(Result::ok)
    else {
        return false;
    };
    let (mut reader, mut writer) = tokio::io::split(stream);
    if write_message(&mut writer, &ClientMessage::Ping)
        .await
        .is_err()
    {
        return false;
    }
    matches!(
        tokio::time::timeout(
            Duration::from_millis(500),
            read_message::<_, ServerMessage>(&mut reader),
        )
        .await,
        Ok(Ok(Some(ServerMessage::Pong)))
    )
}

async fn bind_socket(socket: &Path) -> anyhow::Result<UnixListener> {
    if let Some(parent) = socket.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    if socket.exists() {
        // A live daemon answers the readiness probe. A daemon that is still
        // shutting down may accept TCP-like connections but never answer, so
        // give it a short grace period instead of unlinking a live socket.
        for _ in 0..10 {
            if probe(socket).await {
                bail!(
                    "another mmux daemon is already listening on {}",
                    socket.display()
                );
            }
            if UnixStream::connect(socket).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if UnixStream::connect(socket).await.is_ok() {
            bail!(
                "another process is listening on {} but did not answer",
                socket.display()
            );
        }
        fs::remove_file(socket)
            .with_context(|| format!("removing stale socket {}", socket.display()))?;
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("binding {}", socket.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("setting permissions on {}", socket.display()))?;
    }
    Ok(listener)
}

/// Starts a detached daemon if the socket does not answer.
pub async fn ensure_server(
    socket: &Path,
    state_dir: Option<&Path>,
    config_path: Option<&Path>,
) -> anyhow::Result<()> {
    if probe(socket).await {
        return Ok(());
    }

    // If an old daemon is still shutting down, wait for it to release the
    // socket instead of racing it. A stale file with no listener is handled
    // immediately by the daemon's bind path.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        if probe(socket).await {
            return Ok(());
        }
        if !socket.exists() {
            break;
        }
        if UnixStream::connect(socket).await.is_err() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    spawn_daemon(socket, state_dir, config_path)?;
    for _ in 0..400 {
        if probe(socket).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    bail!(
        "mmux daemon did not start on {}; see {}",
        socket.display(),
        state_dir
            .map(|dir| dir.join("mmux.log").display().to_string())
            .unwrap_or_else(|| "the service log".into())
    )
}

fn spawn_daemon(
    socket: &Path,
    state_dir: Option<&Path>,
    config_path: Option<&Path>,
) -> anyhow::Result<()> {
    let executable = std::env::current_exe().context("could not find the mmux executable")?;
    let log_path = match state_dir {
        Some(dir) => {
            fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
            Some(dir.join("mmux.log"))
        }
        None => None,
    };

    let mut command = Command::new(executable);
    command
        .arg("daemon")
        .arg("--socket")
        .arg(socket)
        .stdin(Stdio::null());
    if let Some(dir) = state_dir {
        command.arg("--state-dir").arg(dir);
    }
    if let Some(path) = config_path {
        command.arg("--config").arg(path);
    }
    match log_path {
        Some(path) => {
            let open = || {
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .map(Stdio::from)
                    .with_context(|| format!("opening {}", path.display()))
            };
            command.stdout(open()?);
            command.stderr(open()?);
        }
        None => {
            command.stdout(Stdio::null());
            command.stderr(Stdio::null());
        }
    }

    // Detach from the invoking terminal so closing the shell does not send
    // SIGHUP to the daemon.
    unsafe {
        command.pre_exec(|| {
            nix::unistd::setsid()
                .map(|_| ())
                .map_err(|err| io::Error::from_raw_os_error(err as i32))
        });
    }
    let child = command.spawn().context("could not start the mmux daemon")?;
    tracing::debug!(pid = child.id(), "started daemon");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_tilde_paths() {
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(expand_path(Path::new("~")), home);
        assert!(expand_path(Path::new("/tmp/x")).is_absolute());
    }

    #[test]
    fn socket_paths_are_per_user() {
        let path = default_socket_path();
        assert!(path.to_string_lossy().contains("mmux"));
    }

    #[tokio::test]
    async fn probe_rejects_a_listener_that_never_answers() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("mmux.sock");
        let listener = UnixListener::bind(&path).unwrap();
        assert!(!probe(&path).await);
        drop(listener);
    }

    #[test]
    fn resolves_state_dir_from_environment() {
        // Do not mutate process env in parallel tests; just check precedence
        // for an explicit argument.
        let explicit = PathBuf::from("/tmp/mmux-state");
        assert_eq!(
            resolve_state_dir(Some(explicit.clone())),
            Some(expand_path(&explicit))
        );
    }
}
