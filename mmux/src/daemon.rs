//! Daemon lifecycle: socket binding, state directory, and wiring configuration
//! into a live session.

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;

use crate::config::Config;
use crate::fsutil::expand_tilde;
use crate::persistence;
use crate::protocol::{ClientMessage, ServerMessage, read_message, write_message};
use crate::server::Server;
use crate::session::{Session, SessionConfig};

/// `$XDG_RUNTIME_DIR/mmux.sock`, or a per-user file under the temp directory.
pub fn default_socket_path() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)
        && runtime.is_absolute()
    {
        return runtime.join("mmux.sock");
    }
    std::env::temp_dir().join(format!(
        "mmux-{}.sock",
        nix::unistd::Uid::effective().as_raw()
    ))
}

/// Resolves a user-supplied path, expanding `~` and making it absolute.
pub fn expand_path(path: &Path) -> PathBuf {
    let expanded = expand_tilde(path);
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
        .map(|path| expand_path(&path))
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
    let (listener, _socket_path) = bind_socket(&socket).await?;

    let workspace_root = expand_path(&config.workspace.root);
    let mut identity_env =
        BTreeMap::from([("MMUX_SOCKET".into(), socket.to_string_lossy().into_owned())]);
    if let Some(path) = config_path.as_ref() {
        let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        identity_env.insert("MMUX_CONFIG".into(), path.to_string_lossy().into_owned());
    }
    if let Some(dir) = state_dir.as_ref() {
        identity_env.insert("MMUX_STATE_DIR".into(), dir.to_string_lossy().into_owned());
    }

    let session_config = SessionConfig {
        default_size: (config.terminal.rows, config.terminal.cols),
        appearance: config.terminal.appearance,
        shell: expand_tilde(Path::new(&config.integrations.bash.command))
            .to_string_lossy()
            .into_owned(),
        identity_env,
        state_dir: state_dir.clone(),
        history: config.terminal.history,
    };
    let (session_tx, session_rx) = mpsc::unbounded_channel();
    let mut session = Session::new(session_config, session_tx);
    let restored = session.restore();
    if restored > 0 {
        session.save();
        tracing::info!(restored, "restored projects");
    }

    tracing::info!(
        socket = %socket.display(),
        state = ?state_dir.as_ref().map(|dir| dir.display().to_string()),
        "mmux daemon started"
    );

    let server = Server::new(session, workspace_root);
    server.run(listener, session_rx).await
}

/// Tracks the file created at bind, not just its name.
struct SocketPath<'a> {
    path: &'a Path,
    dev: u64,
    ino: u64,
}

impl<'a> SocketPath<'a> {
    fn new(path: &'a Path, metadata: &fs::Metadata) -> Self {
        Self {
            path,
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }

    fn matches(&self, metadata: &fs::Metadata) -> bool {
        metadata.file_type().is_socket() && metadata.dev() == self.dev && metadata.ino() == self.ino
    }
}

impl Drop for SocketPath<'_> {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::symlink_metadata(self.path)
            && self.matches(&metadata)
        {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Protocol-level readiness probe. A bare connect can succeed against a daemon
/// that is already shutting down, so require a Pong.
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

async fn bind_socket(socket: &Path) -> anyhow::Result<(UnixListener, SocketPath<'_>)> {
    if let Some(parent) = socket.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    match fs::symlink_metadata(socket) {
        Ok(metadata) => remove_stale_socket(socket, &metadata).await?,
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("checking {}", socket.display())),
    }

    let listener =
        UnixListener::bind(socket).with_context(|| format!("binding {}", socket.display()))?;
    let metadata = fs::symlink_metadata(socket)
        .with_context(|| format!("checking newly bound socket {}", socket.display()))?;
    let path = SocketPath::new(socket, &metadata);
    fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting permissions on {}", socket.display()))?;
    Ok((listener, path))
}

async fn remove_stale_socket(socket: &Path, metadata: &fs::Metadata) -> anyhow::Result<()> {
    if !metadata.file_type().is_socket() {
        bail!("refusing to replace non-socket path {}", socket.display());
    }

    // A listening socket can be live even if the process doesn't speak mmux
    // or hasn't started handling requests yet. Only a refused connection
    // is evidence of a stale socket; a timeout is not.
    match tokio::time::timeout(Duration::from_millis(500), UnixStream::connect(socket)).await {
        Ok(Ok(_)) | Err(_) => bail!("a process is already listening on {}", socket.display()),
        Ok(Err(err)) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Ok(Err(err)) if err.kind() == ErrorKind::ConnectionRefused => {}
        Ok(Err(err)) => {
            return Err(err).with_context(|| format!("connecting to {}", socket.display()));
        }
    }

    let current = match fs::symlink_metadata(socket) {
        Ok(current) => current,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).with_context(|| format!("checking {}", socket.display())),
    };
    if metadata.dev() != current.dev()
        || metadata.ino() != current.ino()
        || !current.file_type().is_socket()
    {
        bail!("socket path {} changed while checking it", socket.display());
    }
    match fs::remove_file(socket) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("removing stale socket {}", socket.display())),
    }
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

    #[tokio::test]
    async fn bind_preserves_non_socket_paths() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("file");
        fs::write(&file, "keep this").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(bind_socket(&file).await.is_err());
        assert!(bind_socket(&link).await.is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep this");
        assert_eq!(fs::read_link(&link).unwrap(), file);
    }

    #[tokio::test]
    async fn bind_preserves_live_sockets_and_reclaims_stale_ones() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("mmux.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(bind_socket(&socket).await.is_err());
        assert!(UnixStream::connect(&socket).await.is_ok());
        drop(listener);

        let (listener, bound) = bind_socket(&socket).await.unwrap();
        assert_eq!(fs::metadata(&socket).unwrap().mode() & 0o777, 0o600);
        drop(listener);
        drop(bound);
        assert!(!socket.exists());
    }

    #[tokio::test]
    async fn socket_cleanup_leaves_a_replacement_in_place() {
        let dir = tempfile::TempDir::new().unwrap();
        let socket = dir.path().join("mmux.sock");
        let (_listener, bound) = bind_socket(&socket).await.unwrap();
        fs::rename(&socket, dir.path().join("old.sock")).unwrap();
        let _replacement = UnixListener::bind(&socket).unwrap();
        drop(bound);
        assert!(UnixStream::connect(&socket).await.is_ok());
    }

    #[test]
    fn explicit_state_dir_takes_precedence() {
        // Do not mutate process env in parallel tests; just check precedence
        // for an explicit argument.
        let explicit = PathBuf::from("/tmp/mmux-state");
        assert_eq!(
            resolve_state_dir(Some(explicit.clone())),
            Some(expand_path(&explicit))
        );
    }
}
