//! Opening URLs with the platform's default handler.

/// Returns whether `url` is absolute enough to hand to the platform launcher.
/// Relative markdown links stay inert.
pub fn is_openable(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once(':') else {
        return false;
    };
    !rest.is_empty()
        && matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "mailto" | "ftp" | "file"
        )
}

/// Opens a URL in the user's browser. Launcher failures are ignored so the UI
/// never blocks on a missing opener.
pub fn url(url: &str) {
    if !is_openable(url) {
        return;
    }
    let mut command = if cfg!(target_os = "macos") {
        let mut command = std::process::Command::new("open");
        command.arg(url);
        command
    } else if cfg!(target_os = "windows") {
        let mut command = std::process::Command::new("rundll32");
        command.args(["url.dll,FileProtocolHandler", url]);
        command
    } else {
        let mut command = std::process::Command::new("xdg-open");
        command.arg(url);
        command
    };
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Reap short-lived launchers without waiting on the UI thread. Dropping
    // Child alone would leave a zombie for every opened link on Unix.
    let _ = std::thread::Builder::new()
        .name("qw-open".into())
        .spawn(move || {
            let _ = command.status();
        });
}
