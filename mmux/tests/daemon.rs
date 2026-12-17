//! End-to-end daemon test over a real Unix socket: handshake, UI keys, pane
//! input, multiple clients, detach, and restore across a daemon restart.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::net::UnixStream;

use mmux::protocol::{
    ClientMessage, KeyCodeMsg, KeyEventMsg, KeyModifiers, PROTOCOL_VERSION, ServerMessage,
    read_message, write_message,
};

struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    async fn start(root: &Path) -> Self {
        let socket = root.join("mmux.sock");
        let state = root.join("state");
        let config = root.join("mmux.toml");
        let child = Command::new(env!("CARGO_BIN_EXE_mmux"))
            .arg("daemon")
            .arg("--socket")
            .arg(&socket)
            .arg("--state-dir")
            .arg(&state)
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn daemon");
        let daemon = Self { child, socket };
        daemon.wait_ready().await;
        daemon
    }

    async fn wait_ready(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if UnixStream::connect(&self.socket).await.is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("daemon did not start on {}", self.socket.display());
    }

    fn terminate(&mut self) {
        let _ = kill(Pid::from_raw(self.child.id() as i32), Signal::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Screen {
    parser: vt100::Parser,
}

impl Screen {
    fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(nonzero(rows), nonzero(cols), 0),
        }
    }

    fn apply(&mut self, data: &str) {
        self.parser.process(data.as_bytes());
    }

    fn text(&self) -> String {
        self.parser.screen().contents()
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        self.parser.set_size(nonzero(rows), nonzero(cols));
    }
}

fn nonzero(value: u16) -> std::num::NonZeroU16 {
    std::num::NonZeroU16::new(value.max(1)).expect("non-zero")
}

struct TestClient {
    incoming: tokio::sync::mpsc::UnboundedReceiver<ServerMessage>,
    writer: tokio::io::WriteHalf<UnixStream>,
    screen: Screen,
}

impl TestClient {
    async fn connect(socket: &Path, rows: u16, cols: u16) -> Self {
        let stream = UnixStream::connect(socket).await.expect("connect client");
        let (mut reader, mut writer) = tokio::io::split(stream);
        write_message(
            &mut writer,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                rows,
                cols,
            },
        )
        .await
        .unwrap();
        match read_message::<_, ServerMessage>(&mut reader).await.unwrap() {
            Some(ServerMessage::Welcome { version }) => assert_eq!(version, PROTOCOL_VERSION),
            other => panic!("unexpected handshake: {other:?}"),
        }
        let (incoming_tx, incoming) = tokio::sync::mpsc::unbounded_channel();
        // Keep frame reads alive across polling timeouts. Cancelling
        // read_message after a partial header or body would corrupt the next
        // read and make these tests flaky.
        tokio::spawn(async move {
            while let Ok(Some(message)) = read_message::<_, ServerMessage>(&mut reader).await {
                if incoming_tx.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            incoming,
            writer,
            screen: Screen::new(rows, cols),
        };
        client.wait_for_text("mmux", Duration::from_secs(5)).await;
        client
    }

    async fn send(&mut self, message: ClientMessage) {
        write_message(&mut self.writer, &message).await.unwrap();
    }

    async fn key(&mut self, code: KeyCodeMsg) {
        self.send(ClientMessage::Key {
            key: KeyEventMsg::plain(code),
        })
        .await;
    }

    async fn ctrl(&mut self, ch: char) {
        self.send(ClientMessage::Key {
            key: KeyEventMsg::new(
                KeyCodeMsg::Char(ch),
                KeyModifiers {
                    control: true,
                    alt: false,
                    shift: false,
                },
            ),
        })
        .await;
    }

    async fn chars(&mut self, text: &str) {
        for ch in text.chars() {
            self.key(KeyCodeMsg::Char(ch)).await;
        }
    }

    async fn read_draw(&mut self, timeout: Duration) -> Option<()> {
        loop {
            let message = tokio::time::timeout(timeout, self.incoming.recv())
                .await
                .ok()??;
            match message {
                ServerMessage::Draw { data } => {
                    self.screen.apply(&data);
                    return Some(());
                }
                ServerMessage::Close { .. } => return None,
                // Clipboard writes are not part of what these tests assert.
                ServerMessage::Welcome { .. }
                | ServerMessage::Pong
                | ServerMessage::Clipboard { .. } => {}
            }
        }
    }

    async fn resize(&mut self, rows: u16, cols: u16) {
        self.screen.resize(rows, cols);
        self.send(ClientMessage::Resize { rows, cols }).await;
    }

    async fn wait_for_text(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.screen.text().contains(needle) {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if self
                .read_draw(remaining.min(Duration::from_millis(500)))
                .await
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        self.screen.text().contains(needle)
    }

    async fn wait_for_clipboard(&mut self, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = match tokio::time::timeout(remaining, self.incoming.recv()).await {
                Ok(Some(message)) => message,
                _ => return None,
            };
            match message {
                ServerMessage::Clipboard { text } => return Some(text),
                ServerMessage::Draw { data } => self.screen.apply(&data),
                ServerMessage::Close { .. } | ServerMessage::Welcome { .. } => return None,
                ServerMessage::Pong => {}
            }
        }
        None
    }

    async fn wait_for_text_count(&mut self, needle: &str, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.screen.text().matches(needle).count() >= count {
                return true;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if self
                .read_draw(remaining.min(Duration::from_millis(500)))
                .await
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        self.screen.text().matches(needle).count() >= count
    }
}

async fn open_projects(client: &mut TestClient) {
    client.ctrl('v').await;
    client.ctrl('t').await;
    assert!(
        client
            .wait_for_text("[projects]", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
}

async fn open_new_project_picker(client: &mut TestClient) {
    open_projects(client).await;
    client.key(KeyCodeMsg::Char('n')).await;
    assert!(
        client
            .wait_for_text("new project:", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(
        client.screen.text().contains("[project path]"),
        "status bar missing the path picker label: {}",
        client.screen.text()
    );
}

async fn choose_project_directory(client: &mut TestClient, dir: &Path) {
    // Typing the path selects it directly; no list navigation needed.
    client.chars(&dir.to_string_lossy()).await;
    client.key(KeyCodeMsg::Enter).await;
    assert!(
        client
            .wait_for_text("project name", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(
        client.screen.text().contains("[project name]"),
        "status bar missing the naming prompt label: {}",
        client.screen.text()
    );
}

async fn open_project_selector(client: &mut TestClient, dir: &Path) {
    choose_project_directory(client, dir).await;
    // Accept the prefilled directory name; the selector is pane content.
    client.key(KeyCodeMsg::Enter).await;
    assert!(
        client
            .wait_for_text("open pane", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(
        client.screen.text().contains("[pane 0]"),
        "status bar missing the selector pane label: {}",
        client.screen.text()
    );
}

async fn create_project(client: &mut TestClient, dir: &Path) {
    open_new_project_picker(client).await;
    open_project_selector(client, dir).await;
    // Select the first integration (the configured shell).
    client.key(KeyCodeMsg::Enter).await;
}

async fn assert_resize_redraws(client: &mut TestClient, rows: u16, cols: u16, what: &str) {
    client.resize(rows, cols).await;
    assert!(
        client.read_draw(Duration::from_secs(5)).await.is_some(),
        "no redraw after resizing the {what}"
    );
    assert!(
        client
            .wait_for_text("[projects]", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
}

async fn wait_for_start(client: &mut TestClient) {
    assert!(
        client
            .wait_for_text("STARTED_MARKER", Duration::from_secs(10))
            .await,
        "{}",
        client.screen.text()
    );
}

async fn mark_started(client: &mut TestClient) {
    client.chars("printf 'STARTED_MARKER\\n'").await;
    client.key(KeyCodeMsg::Enter).await;
    wait_for_start(client).await;
}

fn write_config(root: &Path) {
    let config = format!(
        r#"
[workspace]
root = "{}"
"#,
        root.display()
    );
    std::fs::write(root.join("mmux.toml"), config).unwrap();
}

#[tokio::test]
async fn end_to_end_session_lifecycle() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());
    let project_dir = root.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let mut daemon = Daemon::start(root.path()).await;
    assert!(mmux::daemon::probe(&daemon.socket).await);
    let mut client = TestClient::connect(&daemon.socket, 30, 90).await;

    // A new client starts on the project selector.
    assert!(
        client.wait_for_text("none!", Duration::from_secs(5)).await,
        "{}",
        client.screen.text()
    );

    // Resizing while a full-screen panel is open must still force a redraw.
    assert_resize_redraws(&mut client, 24, 80, "project selector").await;

    // C-v C-h works from the project screen, and closing help returns here.
    client.ctrl('v').await;
    client.ctrl('h').await;
    assert!(
        client
            .wait_for_text("project switcher", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(
        client.screen.text().contains("[help]"),
        "status bar missing the help label: {}",
        client.screen.text()
    );
    client.key(KeyCodeMsg::Esc).await;
    assert!(
        client
            .wait_for_text("[projects]", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(
        client.wait_for_text("none!", Duration::from_secs(5)).await,
        "{}",
        client.screen.text()
    );

    // Opening the project switcher must repaint even though it does not
    // change the session.
    client.ctrl('v').await;
    client.ctrl('t').await;
    assert!(
        client.wait_for_text("none!", Duration::from_secs(5)).await,
        "{}",
        client.screen.text()
    );

    // Resizing while a full-screen panel is open must still force a redraw.
    assert_resize_redraws(&mut client, 24, 80, "project selector").await;

    create_project(&mut client, &project_dir).await;
    mark_started(&mut client).await;

    // A resize redraws at the new dimensions. Consume frames until the
    // resize redraw arrives; old content may still satisfy text checks.
    client.resize(24, 80).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last = String::new();
    while Instant::now() < deadline {
        last = client
            .screen
            .text()
            .lines()
            .last()
            .unwrap_or_default()
            .to_owned();
        if last.contains('@') {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        client
            .read_draw(remaining.min(Duration::from_millis(500)))
            .await;
    }
    assert!(last.contains('@'), "status bar missing identity: {last:?}");
    assert!(
        last.contains("project"),
        "status bar missing project: {last:?}"
    );
    assert!(
        last.contains("[pane 0]"),
        "status bar missing the pane label: {last:?}"
    );

    // Type into the pane's shell.
    client.chars("printf 'INPUT_OK\\n'").await;
    client.key(KeyCodeMsg::Enter).await;
    assert!(
        client
            .wait_for_text("INPUT_OK", Duration::from_secs(10))
            .await,
        "{}",
        client.screen.text()
    );

    // A second client starts on the project selector, not on the pane screen.
    let mut second = TestClient::connect(&daemon.socket, 30, 90).await;
    assert!(
        second
            .wait_for_text("C-n new", Duration::from_secs(5))
            .await,
        "{}",
        second.screen.text()
    );
    assert!(
        client
            .wait_for_text("STARTED_MARKER", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    second.key(KeyCodeMsg::Enter).await;
    assert!(
        second
            .wait_for_text("STARTED_MARKER", Duration::from_secs(5))
            .await,
        "{}",
        second.screen.text()
    );

    // Detach the first client. The daemon and panes must keep running.
    client.ctrl('v').await;
    client.ctrl('d').await;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut closed = false;
    while Instant::now() < deadline && !closed {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let message = tokio::time::timeout(remaining, client.incoming.recv())
            .await
            .expect("close message timed out");
        match message {
            Some(ServerMessage::Close { .. }) => closed = true,
            Some(ServerMessage::Draw { data }) => client.screen.apply(&data),
            Some(ServerMessage::Welcome { .. })
            | Some(ServerMessage::Pong)
            | Some(ServerMessage::Clipboard { .. }) => {}
            None => break,
        }
    }
    assert!(closed, "server did not close the client");

    // A reconnect still finds the project.
    drop(second);
    let mut again = TestClient::connect(&daemon.socket, 30, 90).await;
    assert!(
        again.wait_for_text("C-n new", Duration::from_secs(5)).await,
        "{}",
        again.screen.text()
    );
    assert!(
        again.screen.text().contains("[projects]"),
        "status bar missing the project switcher label: {}",
        again.screen.text()
    );
    // Page keys stay on the one-project list, so Enter still opens it.
    again.key(KeyCodeMsg::PageDown).await;
    again.key(KeyCodeMsg::PageUp).await;
    again.key(KeyCodeMsg::Enter).await;
    assert!(
        again
            .wait_for_text("STARTED_MARKER", Duration::from_secs(5))
            .await,
        "{}",
        again.screen.text()
    );

    // A daemon restart restores the project and starts fresh panes.
    drop(again);
    daemon.terminate();
    let mut daemon = Daemon::start(root.path()).await;
    let mut restored = TestClient::connect(&daemon.socket, 30, 90).await;
    assert!(
        restored
            .wait_for_text("C-n new", Duration::from_secs(5))
            .await,
        "{}",
        restored.screen.text()
    );
    assert!(
        restored
            .wait_for_text("project", Duration::from_secs(5))
            .await,
        "{}",
        restored.screen.text()
    );
    restored.key(KeyCodeMsg::Enter).await;
    mark_started(&mut restored).await;
    daemon.terminate();
}

#[tokio::test]
async fn attached_clients_view_and_size_projects_independently() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());
    let alpha_dir = root.path().join("alpha");
    let beta_dir = root.path().join("beta");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::create_dir_all(&beta_dir).unwrap();

    let mut daemon = Daemon::start(root.path()).await;

    // The first client creates two projects and ends up viewing beta.
    let mut one = TestClient::connect(&daemon.socket, 30, 90).await;
    create_project(&mut one, &alpha_dir).await;
    mark_started(&mut one).await;
    create_project(&mut one, &beta_dir).await;
    assert!(
        one.wait_for_text("[pane 0]", Duration::from_secs(5)).await,
        "{}",
        one.screen.text()
    );

    // A second client attaches and opens the other project.
    let mut two = TestClient::connect(&daemon.socket, 30, 90).await;
    assert!(
        two.wait_for_text("[projects]", Duration::from_secs(5))
            .await,
        "{}",
        two.screen.text()
    );
    two.key(KeyCodeMsg::Up).await;
    two.key(KeyCodeMsg::Enter).await;
    assert!(
        two.wait_for_text("[pane 0]", Duration::from_secs(5)).await,
        "{}",
        two.screen.text()
    );

    // Typing reaches only the pane of the client's own project.
    one.chars("printf 'BETA_ONLY\\n'").await;
    one.key(KeyCodeMsg::Enter).await;
    assert!(
        one.wait_for_text("BETA_ONLY", Duration::from_secs(10))
            .await,
        "{}",
        one.screen.text()
    );
    two.chars("printf 'ALPHA_ONLY\\n'").await;
    two.key(KeyCodeMsg::Enter).await;
    assert!(
        two.wait_for_text("ALPHA_ONLY", Duration::from_secs(10))
            .await,
        "{}",
        two.screen.text()
    );
    assert!(
        !two.screen.text().contains("BETA_ONLY"),
        "{}",
        two.screen.text()
    );
    assert!(
        !one.screen.text().contains("ALPHA_ONLY"),
        "{}",
        one.screen.text()
    );

    // A resize only affects the project that client is viewing.
    one.resize(20, 60).await;
    one.chars("stty size").await;
    one.key(KeyCodeMsg::Enter).await;
    assert!(
        one.wait_for_text("19 60", Duration::from_secs(10)).await,
        "{}",
        one.screen.text()
    );
    two.chars("stty size").await;
    two.key(KeyCodeMsg::Enter).await;
    assert!(
        two.wait_for_text("29 90", Duration::from_secs(10)).await,
        "{}",
        two.screen.text()
    );

    // When both clients view beta, the most recent resize wins; the smaller
    // client sees the same geometry clipped to its own terminal.
    open_projects(&mut two).await;
    two.key(KeyCodeMsg::Down).await;
    two.key(KeyCodeMsg::Enter).await;
    assert!(
        two.wait_for_text("BETA_ONLY", Duration::from_secs(10))
            .await,
        "{}",
        two.screen.text()
    );
    two.chars("stty size").await;
    two.key(KeyCodeMsg::Enter).await;
    assert!(
        two.wait_for_text("29 90", Duration::from_secs(10)).await,
        "{}",
        two.screen.text()
    );
    assert!(
        one.wait_for_text("29 90", Duration::from_secs(10)).await,
        "the smaller client should see the project's new geometry: {}",
        one.screen.text()
    );

    daemon.terminate();
}

#[tokio::test]
async fn path_picker_creates_and_deletes_empty_directories() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());

    let mut daemon = Daemon::start(root.path()).await;
    let mut client = TestClient::connect(&daemon.socket, 30, 90).await;

    open_new_project_picker(&mut client).await;

    // C-n creates a child directory and highlights it.
    client.ctrl('n').await;
    assert!(
        client
            .wait_for_text("new directory", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    client.chars("scratch").await;
    client.key(KeyCodeMsg::Enter).await;
    assert!(
        client
            .wait_for_text("scratch/", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(root.path().join("scratch").is_dir());

    // C-d asks first; y removes it because it is empty.
    client.ctrl('d').await;
    assert!(
        client
            .wait_for_text("delete \"scratch\"?", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    client.key(KeyCodeMsg::Char('y')).await;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && root.path().join("scratch").exists() {
        client.read_draw(Duration::from_millis(200)).await;
    }
    assert!(!root.path().join("scratch").exists());

    // Typing a new name offers it as the top row; Enter creates it.
    client.chars("quickdir").await;
    assert!(
        client
            .wait_for_text("quickdir", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    client.key(KeyCodeMsg::Enter).await;
    assert!(
        client
            .wait_for_text("project name", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    assert!(root.path().join("quickdir").is_dir());
    daemon.terminate();
}

#[tokio::test]
async fn path_picker_right_enters_a_filtered_directory() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());
    std::fs::create_dir_all(root.path().join("child").join("grandchild")).unwrap();

    let mut daemon = Daemon::start(root.path()).await;
    let mut client = TestClient::connect(&daemon.socket, 30, 90).await;

    client.ctrl('v').await;
    client.ctrl('t').await;
    assert!(
        client
            .wait_for_text("projects", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    client.key(KeyCodeMsg::Char('n')).await;
    assert!(
        client
            .wait_for_text("new project:", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    client.chars("chi").await;
    client.key(KeyCodeMsg::Down).await;
    client.key(KeyCodeMsg::Right).await;
    assert!(
        client
            .wait_for_text("grandchild/", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    daemon.terminate();
}

#[tokio::test]
async fn path_picker_enter_chooses_the_highlighted_directory() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());
    std::fs::create_dir(root.path().join("chi")).unwrap();
    std::fs::create_dir(root.path().join("child-notes")).unwrap();

    let mut daemon = Daemon::start(root.path()).await;
    let mut client = TestClient::connect(&daemon.socket, 30, 90).await;
    open_new_project_picker(&mut client).await;
    client.chars("chi").await;
    client.key(KeyCodeMsg::Down).await;
    client.key(KeyCodeMsg::Enter).await;

    assert!(
        client
            .wait_for_text("> child-notes", Duration::from_secs(5))
            .await,
        "{}",
        client.screen.text()
    );
    daemon.terminate();
}

#[tokio::test]
async fn selector_panes_stay_inside_their_own_pane() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());
    let project_dir = root.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let mut daemon = Daemon::start(root.path()).await;
    let mut client = TestClient::connect(&daemon.socket, 30, 90).await;

    // Create a project but do not commit to an integration yet.
    open_new_project_picker(&mut client).await;
    open_project_selector(&mut client, &project_dir).await;
    assert!(
        client.screen.text().contains("Enter open"),
        "{}",
        client.screen.text()
    );

    // Splitting adds another selector pane; each keeps its own footer.
    client.ctrl('v').await;
    client.key(KeyCodeMsg::Char('2')).await;
    assert!(
        client
            .wait_for_text_count("Enter open", 2, Duration::from_secs(5))
            .await,
        "selector did not stay inside the split pane: {}",
        client.screen.text()
    );
    assert!(
        client.screen.text().contains("[pane 1]"),
        "status bar missing the focused pane label: {}",
        client.screen.text()
    );
    daemon.terminate();
}

#[tokio::test]
async fn pane_osc52_writes_reach_the_attached_clipboard() {
    let root = tempfile::TempDir::new().unwrap();
    write_config(root.path());
    let project_dir = root.path().join("project");
    std::fs::create_dir_all(&project_dir).unwrap();

    let mut daemon = Daemon::start(root.path()).await;
    let mut client = TestClient::connect(&daemon.socket, 30, 90).await;
    create_project(&mut client, &project_dir).await;
    mark_started(&mut client).await;

    // A program in the pane copies through OSC 52. The daemon has to hand the
    // decoded text to the client, which turns it back into an OSC 52 write for
    // the terminal at the other end of an SSH session.
    client.chars("printf '\\033]52;c;SGVsbG8=\\007'").await;
    client.key(KeyCodeMsg::Enter).await;
    assert_eq!(
        client
            .wait_for_clipboard(Duration::from_secs(10))
            .await
            .as_deref(),
        Some("Hello"),
        "{}",
        client.screen.text()
    );
    daemon.terminate();
}
