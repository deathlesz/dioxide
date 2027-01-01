mod support;

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use support::{FakeServer, Reply, text_stream, text_stream_with_usage, tool_stream};
use tempfile::TempDir;
use tokio::sync::Notify;

/// Everything the child needs: an isolated home, a project root with a config
/// file pointing at the fake provider, and the provider credentials.
struct TuiFixture {
    project: TempDir,
    home: TempDir,
    base_url: String,
    /// Whether this run grants the project layer full effect with
    /// `--trust-project`. Trust-prompt tests opt out.
    trusted: bool,
}

impl TuiFixture {
    fn new(server: &FakeServer) -> Self {
        Self::with_config(
            server,
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
        )
    }

    fn with_config(server: &FakeServer, config: &str) -> Self {
        let project = TempDir::new().expect("project dir");
        let home = TempDir::new().expect("home dir");

        std::fs::create_dir_all(project.path().join(".dx")).expect("config dir");
        std::fs::write(project.path().join(".dx/config.toml"), config).expect("write config");
        write_notify_shim(home.path());
        write_browser_shim(home.path());

        Self {
            project,
            home,
            base_url: server.base_url(),
            trusted: true,
        }
    }

    /// Run with the project layer restricted, so `requires_trust` decides
    /// whether the interface prompts.
    fn untrusted(mut self) -> Self {
        self.trusted = false;

        self
    }

    /// The same command with no environment credential, so the session starts
    /// disconnected until `/login`.
    fn command_without_key(&self) -> CommandBuilder {
        let mut command = self.command();

        command.env_remove("LITELLM_API_KEY");
        command.env_remove("OPENROUTER_API_KEY");
        command.env_remove("OPENCODE_GO_API_KEY");
        command.env_remove("OPENAI_API_KEY");

        command
    }

    fn write_user_skill(&self, name: &str, description: &str, body: &str) {
        let directory = self.home.path().join("config/dx/skills").join(name);

        std::fs::create_dir_all(&directory).expect("skill dir");
        std::fs::write(
            directory.join("SKILL.md"),
            format!("---\nname: {name}\ndescription: {description}\n---\n\n{body}\n"),
        )
        .expect("skill file");
    }

    /// The isolated environment shared by the TUI and CLI invocations.
    fn environment(&self) -> Vec<(&'static str, String)> {
        vec![
            ("HOME", self.home.path().display().to_string()),
            (
                "XDG_CACHE_HOME",
                self.home.path().join("cache").display().to_string(),
            ),
            (
                "XDG_CONFIG_HOME",
                self.home.path().join("config").display().to_string(),
            ),
            (
                "XDG_STATE_HOME",
                self.home.path().join("state").display().to_string(),
            ),
            (
                "XDG_CONFIG_DIRS",
                self.home.path().join("xdg").display().to_string(),
            ),
            ("LITELLM_API_KEY", "test-key".to_owned()),
            ("LITELLM_BASE_URL", self.base_url.clone()),
            ("DX_LOG", "off".to_owned()),
            ("TERM", "xterm-256color".to_owned()),
            ("DX_IMAGE_PROTOCOL", "halfblocks".to_owned()),
            ("GIT_CONFIG_GLOBAL", "/dev/null".to_owned()),
            ("GIT_CONFIG_SYSTEM", "/dev/null".to_owned()),
            ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
            // Shadow any real `notify-send` and `xdg-open` so a finished turn
            // never raises a desktop notification and a sign-in link never
            // launches the developer's browser.
            (
                "PATH",
                format!(
                    "{}:{}",
                    notify_shim_dir(self.home.path()).display(),
                    std::env::var("PATH").expect("test PATH")
                ),
            ),
            (
                "DX_NOTIFY_LOG",
                notify_log(self.home.path()).display().to_string(),
            ),
            (
                "DX_OPEN_LOG",
                open_log(self.home.path()).display().to_string(),
            ),
        ]
    }

    /// Environment variables the host must not leak into a test process.
    const REMOVED_ENVIRONMENT: &'static [&'static str] = &[
        // A run over SSH or Mosh skips the native clipboard helpers, which
        // would copy to the wrong machine. A developer's own SSH session must
        // not decide which clipboard path a test takes.
        "SSH_CONNECTION",
        "MOSH_CONNECTION",
        // The loopback fake server is the only endpoint; a proxy from the
        // developer shell would intercept it.
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "TMUX",
        "TERM_PROGRAM",
        "KITTY_WINDOW_ID",
        "DX_MODEL",
        "DX_MODE",
        "OPENROUTER_API_KEY",
        "OPENCODE_GO_API_KEY",
        "OPENAI_API_KEY",
    ];

    fn command(&self) -> CommandBuilder {
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_dx"));

        if self.trusted {
            command.arg("--trust-project");
        }

        command.cwd(self.project.path());

        for (key, value) in self.environment() {
            command.env(key, value);
        }

        for key in Self::REMOVED_ENVIRONMENT {
            command.env_remove(key);
        }

        command
    }

    /// The same isolated environment as a CLI subprocess.
    fn cli_command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_dx"));

        if self.trusted {
            command.arg("--trust-project");
        }

        command.current_dir(self.project.path());

        for (key, value) in self.environment() {
            command.env(key, value);
        }

        for key in Self::REMOVED_ENVIRONMENT {
            command.env_remove(key);
        }

        command
    }

    /// The arguments of each notification raised so far, one tab-separated
    /// line per invocation.
    fn notifications(&self) -> Vec<String> {
        std::fs::read_to_string(notify_log(self.home.path()))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// How many times the browser helper ran, without recording the URL.
    fn browser_open_count(&self) -> usize {
        std::fs::read_to_string(open_log(self.home.path()))
            .unwrap_or_default()
            .lines()
            .count()
    }
}

fn notify_shim_dir(home: &std::path::Path) -> std::path::PathBuf {
    home.join("noop-bin")
}

fn notify_log(home: &std::path::Path) -> std::path::PathBuf {
    home.join("notifications.log")
}

fn open_log(home: &std::path::Path) -> std::path::PathBuf {
    home.join("browser-opens.log")
}

/// Install a `notify-send` that only records its arguments.
///
/// The interface looks `notify-send` up on `PATH`, so a real one would raise a
/// desktop notification on every test turn. The shim keeps the suite off the
/// desktop and makes the notifier deterministic even on a host that has none.
fn write_notify_shim(home: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    let directory = notify_shim_dir(home);

    std::fs::create_dir_all(&directory).expect("notify shim dir");

    let path = directory.join("notify-send");
    // One log line per invocation, its arguments tab-separated, so a test can
    // tell the title from the message and see how many times it ran.
    let body = "#!/bin/sh\nif [ -n \"$DX_NOTIFY_LOG\" ]; then\n  line=\"$1\"\n  shift\n  for argument in \"$@\"; do\n    line=\"$line\t$argument\"\n  done\n  printf '%s\\n' \"$line\" >> \"$DX_NOTIFY_LOG\"\nfi\nexit 0\n";

    std::fs::write(&path, body).expect("notify shim");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// Install an `xdg-open` shim that records one invocation without its URL.
///
/// The sign-in flow opens the authorization link through `xdg-open` on
/// `PATH`; a real helper would launch the developer's browser on
/// `auth.openai.com`. The shim keeps the suite off the desktop and never
/// writes the URL itself into the log.
fn write_browser_shim(home: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;

    let directory = notify_shim_dir(home);
    let path = directory.join("xdg-open");
    let body = "#!/bin/sh\nif [ -n \"$DX_OPEN_LOG\" ]; then\n  printf 'open\\n' >> \"$DX_OPEN_LOG\"\nfi\nexit 0\n";

    std::fs::write(&path, body).expect("browser shim");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// How long the interface may take to exit before the test kills it.
const QUIT_TIMEOUT: Duration = Duration::from_secs(10);

/// The session directories that exist so far.
///
/// A session is written lazily, so this is empty until the session records its
/// first document.
fn session_dirs(fixture: &TuiFixture) -> Vec<std::path::PathBuf> {
    let sessions = fixture.home.path().join("state/dx/sessions");
    let entries = match std::fs::read_dir(&sessions) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!("session directory: {error}"),
    };

    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect()
}

/// The journal text, or an empty string while the session has not been written.
fn session_journal(fixture: &TuiFixture) -> String {
    let dirs = session_dirs(fixture);

    assert!(dirs.len() <= 1, "expected at most one session: {dirs:?}");

    dirs.first()
        .map(|dir| dir.join("journal.jsonl"))
        .filter(|journal| journal.exists())
        .map(|journal| std::fs::read_to_string(journal).expect("session journal"))
        .unwrap_or_default()
}

fn single_session_id(fixture: &TuiFixture) -> String {
    let dirs = session_dirs(fixture);

    assert_eq!(dirs.len(), 1, "expected one session directory: {dirs:?}");

    dirs[0]
        .file_name()
        .and_then(|name| name.to_str())
        .expect("session id")
        .to_owned()
}

async fn wait_for_journal(fixture: &TuiFixture, needle: &str) {
    wait_for_journal_count(fixture, needle, 1).await;
}

async fn wait_for_journal_count(fixture: &TuiFixture, needle: &str, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);

    while Instant::now() < deadline {
        if session_journal(fixture).matches(needle).count() >= count {
            return;
        }

        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    panic!(
        "journal never contained {count} copies of {needle:?}: {}",
        session_journal(fixture)
    );
}

/// Every file under `root`, by relative path, with its bytes.
fn state_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn collect(root: &Path, dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };

        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let Ok(metadata) = entry.metadata() else {
                continue;
            };

            if metadata.is_dir() {
                collect(root, &path, files);
            } else if metadata.is_file() {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_path_buf();

                if let Ok(bytes) = std::fs::read(&path) {
                    files.insert(relative, bytes);
                }
            }
        }
    }

    let mut files = BTreeMap::new();
    collect(root, root, &mut files);
    files
}

/// Wait until the state directory stops changing, then return its contents.
async fn settled_state_snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut previous = state_snapshot(root);

    loop {
        tokio::time::sleep(Duration::from_millis(120)).await;

        let current = state_snapshot(root);

        if current == previous {
            return current;
        }

        assert!(
            Instant::now() < deadline,
            "session state never settled: {:?}",
            current.keys().collect::<Vec<_>>()
        );
        previous = current;
    }
}

/// The latest tick number the background shell wrote, or zero before its first.
fn latest_tick(path: &Path) -> u32 {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| text.lines().rev().find_map(|line| line.trim().parse().ok()))
        .unwrap_or(0)
}

async fn wait_for_ticks(path: &Path, at_least: u32) {
    let deadline = Instant::now() + Duration::from_secs(20);

    loop {
        if latest_tick(path) >= at_least {
            return;
        }

        assert!(
            Instant::now() < deadline,
            "the background shell stopped ticking at {}: waiting for {at_least}",
            latest_tick(path)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn tiny_png() -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();

    bytes.extend_from_slice(&13_u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&1_u32.to_be_bytes());
    bytes.extend_from_slice(&1_u32.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes.extend_from_slice(&[0, 0, 0, 0]);
    bytes.extend_from_slice(b"IEND");
    bytes
}

struct Session {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    writer: Box<dyn std::io::Write + Send>,
    receiver: std::sync::mpsc::Receiver<Vec<u8>>,
    /// Raw terminal output, kept for escape-sequence assertions.
    screen: String,
    /// Parsed alternate-screen contents, kept after the alternate screen exits.
    terminal: vt100::Parser,
    visible: String,
}

impl Session {
    fn start(fixture: &TuiFixture) -> Self {
        Self::start_command(fixture.command())
    }

    fn start_command(command: CommandBuilder) -> Self {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("open pty");

        let child = pair
            .slave
            .spawn_command(command)
            .expect("spawn dx under a pty");

        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().expect("pty reader");
        let writer = pair.master.take_writer().expect("pty writer");
        let (sender, receiver) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let mut buffer = [0_u8; 4096];

            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        if sender.send(buffer[..read].to_vec()).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Self {
            child,
            master: pair.master,
            writer,
            receiver,
            screen: String::new(),
            terminal: vt100::Parser::new(
                NonZeroU16::new(30).expect("height"),
                NonZeroU16::new(100).expect("width"),
                0,
            ),
            visible: String::new(),
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) {
        self.master
            .resize(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .expect("resize pty");
        self.terminal.set_size(
            NonZeroU16::new(rows).expect("height"),
            NonZeroU16::new(cols).expect("width"),
        );
    }

    /// Feed one PTY chunk to both the raw log and the terminal parser.
    fn feed(&mut self, chunk: &[u8]) {
        self.screen.push_str(&String::from_utf8_lossy(chunk));
        self.terminal.process(chunk);

        if self.terminal.screen().alternate_screen() {
            self.visible = self.terminal.screen().contents();
        }
    }

    /// One-based screen row containing `needle`, when it is visible.
    fn row_of(&self, needle: &str) -> Option<u16> {
        self.visible
            .lines()
            .position(|line| line.contains(needle))
            .and_then(|index| u16::try_from(index + 1).ok())
    }

    /// The visible terminal contents, with styling and cursor updates applied.
    fn text(&self) -> &str {
        &self.visible
    }

    /// The visible rows joined into one line of prose: rails and padding are
    /// dropped and whitespace collapsed, so a sentence the layout wrapped still
    /// reads as written. Where it wraps depends on the width and on paths such
    /// as the temporary directory, which differ between machines.
    fn prose(&self) -> String {
        self.visible
            .lines()
            .map(|line| line.trim().trim_start_matches('┃').trim())
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Wait until `needle` appears in the visible screen read as prose.
    fn wait_for_prose(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        while !self.prose().contains(needle) {
            if Instant::now() >= deadline {
                return false;
            }

            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => self.feed(&chunk),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
            }
        }

        true
    }

    fn send(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("write to the pty");
        self.writer.flush().expect("flush the pty");
    }

    /// Wait until the visible screen no longer contains `needle`.
    fn wait_for_gone(&mut self, needle: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if !self.visible.contains(needle) {
                return true;
            }

            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => self.feed(&chunk),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        !self.visible.contains(needle)
    }

    /// Wait until the footer no longer offers to interrupt the turn, even if
    /// its busy transcript row was scrolled out of view.
    fn wait_for_idle(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if !self.busy_visible() {
                return true;
            }

            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => self.feed(&chunk),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        !self.busy_visible()
    }

    /// Wait until the busy line is drawn, which is how a turn the UI did not
    /// start becomes observable.
    fn wait_for_busy(&mut self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            if self.busy_visible() {
                return true;
            }

            if let Ok(chunk) = self.receiver.recv_timeout(Duration::from_millis(100)) {
                self.feed(&chunk);
            }
        }

        self.busy_visible()
    }

    fn busy_visible(&self) -> bool {
        self.visible
            .trim_end()
            .lines()
            .last()
            .is_some_and(|line| line.trim_start().starts_with("esc interrupt"))
    }

    /// Wait until the currently visible screen contains `needle`.
    ///
    /// Unlike [`Session::wait_for`], historical bytes in the raw log do not
    /// count. This is how a test waits for a redraw (for example, the footer
    /// showing a newly selected model) instead of matching text that was
    /// already typed into a popup.
    fn wait_for_visible(&mut self, needle: &str, timeout: Duration) -> bool {
        if self.visible.contains(needle) {
            return true;
        }

        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    self.feed(&chunk);

                    if self.visible.contains(needle) {
                        return true;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        self.visible.contains(needle)
    }

    fn wait_for(&mut self, needle: &str, timeout: Duration) -> bool {
        // A status flash can come and go between two polls. The raw log keeps
        // what the visible screen no longer shows, so a test never misses it
        // merely because the machine was busy.
        if self.visible.contains(needle) || self.screen.contains(needle) {
            return true;
        }

        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    self.feed(&chunk);

                    if self.visible.contains(needle) || self.screen.contains(needle) {
                        return true;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        false
    }

    /// Wait until the raw terminal log contains `needle`. Used for bytes the
    /// parser consumes, such as the bell.
    fn wait_for_raw(&mut self, needle: &str, timeout: Duration) -> bool {
        if self.screen.contains(needle) {
            return true;
        }

        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    self.feed(&chunk);

                    if self.screen.contains(needle) {
                        return true;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        false
    }

    fn wait_for_ready(&mut self, timeout: Duration) -> bool {
        if self.ready() {
            return true;
        }

        let deadline = Instant::now() + timeout;

        while Instant::now() < deadline {
            match self.receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => {
                    self.feed(&chunk);

                    if self.ready() {
                        return true;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        false
    }

    fn ready(&self) -> bool {
        self.visible.contains("Coding ·") || self.visible.contains("Plan ·")
    }

    /// Prove the interface consumes keystrokes and repaints before a test
    /// sends the keys it asserts on.
    ///
    /// The first frame only proves that layout works. Typing a marker into the
    /// composer and erasing it again proves the whole keystroke path — terminal
    /// event, state, repaint — so a test that then sends its own keys cannot be
    /// racing a frontend whose input side is still starting up.
    fn wait_for_input_ready(&mut self, timeout: Duration) -> bool {
        const MARKER: &str = "input-ready";

        self.send(MARKER.as_bytes());

        if !self.wait_for_visible(MARKER, timeout) {
            return false;
        }

        // Ctrl-U is `Edit::KillToStart`: one key erases exactly what the gate
        // typed, so the composer is empty again when the caller takes over.
        self.send(b"\x15");

        self.wait_for_gone(MARKER, timeout)
    }

    fn drain(&mut self) {
        while let Ok(chunk) = self.receiver.recv_timeout(Duration::from_millis(300)) {
            self.feed(&chunk);
        }
    }

    /// Wait for the interface to exit on its own, feeding output meanwhile.
    ///
    /// Returns `None` when it is still running at the deadline, which is how a
    /// swallowed quit key becomes a failed assertion instead of a hung test.
    fn wait_for_exit(&mut self, timeout: Duration) -> Option<portable_pty::ExitStatus> {
        let deadline = Instant::now() + timeout;

        loop {
            if let Some(status) = self.child.try_wait().expect("poll the pty child") {
                return Some(status);
            }

            if Instant::now() >= deadline {
                return None;
            }

            if let Ok(chunk) = self.receiver.recv_timeout(Duration::from_millis(50)) {
                self.feed(&chunk);
            }
        }
    }

    fn quit(self) -> (bool, String) {
        let (success, screen, _raw) = self.quit_with_raw();

        (success, screen)
    }

    /// Quit an idle session that intentionally keeps a draft: a pending image
    /// token is composer content, so Ctrl-D would only delete it. Ctrl-C quits
    /// from an idle session and leaves the driver's pending image for resume.
    fn quit_with_draft(mut self) -> (bool, String) {
        self.send(b"\x03");

        let status = self.wait_for_exit(QUIT_TIMEOUT);

        if status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }

        self.drain();

        let status = status.unwrap_or_else(|| {
            panic!(
                "dx did not exit {:?} after Ctrl-C while idle with a draft: {:?}",
                QUIT_TIMEOUT, self.visible
            )
        });

        (status.success(), self.screen)
    }

    /// Send `Ctrl-D` and wait for exit, bounded.
    ///
    /// `Ctrl-D` only quits from an empty composer, so a test that leaves text
    /// there would otherwise wait forever; a bounded wait reports the failure
    /// with the final screen and kills the child so the suite still finishes.
    fn quit_with_raw(mut self) -> (bool, String, String) {
        self.send(b"\x04");

        let status = self.wait_for_exit(QUIT_TIMEOUT);

        if status.is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }

        self.drain();

        let status = status.unwrap_or_else(|| {
            panic!(
                "dx did not exit {:?} after Ctrl-D, so the composer was \
                 probably not empty: {:?}",
                QUIT_TIMEOUT, self.visible
            )
        });

        (status.success(), self.visible, self.screen)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswered_terminal_probe_keeps_keyboard_working() {
    let server = FakeServer::start(vec![Reply::body(text_stream("received probe test"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut command = fixture.command();
    command.env_remove("DX_IMAGE_PROTOCOL");
    let mut session = Session::start_command(command);

    assert!(
        session.wait_for_raw("\x1b[5n", Duration::from_secs(5)),
        "TUI did not query the terminal: {:?}",
        session.screen
    );
    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"check input after probing\r");
    assert!(session.wait_for("received probe test", Duration::from_secs(20)));
    let (success, screen) = session.quit();
    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tui_streams_a_turn_in_the_alternate_screen_and_restores_the_terminal() {
    let server = FakeServer::start(vec![Reply::body(text_stream("hello from the agent"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"say hello\r");

    assert!(
        session.wait_for("hello from the agent", Duration::from_secs(20)),
        "the streamed answer never appeared: {:?}",
        session.screen
    );

    let (success, _screen, raw) = session.quit_with_raw();

    assert!(success, "dx did not exit cleanly: {raw:?}");
    assert!(
        raw.contains("\u{1b}[?1049h"),
        "the alternate screen was never entered"
    );
    assert!(
        raw.contains("\u{1b}[?1049l"),
        "the alternate screen was not restored on exit"
    );
    assert!(
        raw.contains("\u{1b}[?1006h"),
        "mouse capture was never enabled"
    );
    assert!(
        raw.contains("\u{1b}[?1006l"),
        "mouse capture was not disabled on exit"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_frame_does_not_wait_for_the_model_catalog() {
    let gate = Arc::new(Notify::new());
    let models = serde_json::json!({ "data": [{ "id": "vendor/test-model" }] }).to_string();
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("unused"))],
        Reply::json(models).with_gate(Arc::clone(&gate)),
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(2)),
        "the first frame waited for the gated catalog: {:?}",
        session.screen
    );

    let deadline = Instant::now() + Duration::from_secs(5);

    while server.models_requests() == 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    assert!(
        server.models_requests() >= 1,
        "the catalog request was never started"
    );

    let (success, screen) = session.quit();

    gate.notify_one();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_submitted_before_the_catalog_is_queued() {
    let gate = Arc::new(Notify::new());
    let models = serde_json::json!({
        "data": [{
            "id": "vendor/test-model",
            "context_length": 128000,
            "top_provider": { "max_completion_tokens": 16384 },
            "architecture": { "input_modalities": ["text", "image"] }
        }]
    })
    .to_string();
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("after catalog"))],
        Reply::json(models).with_gate(Arc::clone(&gate)),
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"hello\r");

    assert!(
        session.wait_for("Follow-up: hello", Duration::from_secs(20)),
        "the prompt was not held while metadata was pending: {:?}",
        session.screen
    );
    assert!(
        server.requests().is_empty(),
        "a chat request was made before metadata resolved"
    );

    gate.notify_one();

    assert!(
        session.wait_for("after catalog", Duration::from_secs(20)),
        "the queued prompt never ran: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/test-model")
    );
    assert_eq!(requests[0].body["max_tokens"], serde_json::json!(16384));

    let (success, _screen) = session.quit();

    assert!(success);
}

/// `bash` from `PATH`, so the fixture is launched explicitly rather than
/// through its shebang: a Nix build sandbox has no `/usr/bin/env`.
fn bash_on_path() -> String {
    let path = std::env::var("PATH").expect("PATH must be set");

    std::env::split_paths(&path)
        .map(|directory| directory.join("bash"))
        .find(|candidate| candidate.is_file())
        .expect("bash must be on PATH for the MCP tests")
        .display()
        .to_string()
}

/// The fake MCP stdio server shipped with `dx-mcp`.
fn mcp_server_script() -> std::path::PathBuf {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../dx-mcp/tests/support/fake_server.sh");

    assert!(
        path.is_file(),
        "the fake MCP server fixture is missing: {}",
        path.display()
    );

    path
}

/// One MCP server whose handshake is held until a file appears.
///
/// The gate is a file rather than a timer, so the test observes the real
/// window in which startup is pending without guessing at a duration.
struct GatedMcp {
    gate: std::path::PathBuf,
    methods: std::path::PathBuf,
    /// `slow` holds the handshake until the gate exists; `ok` answers it at
    /// once, for a test that needs the tools installed and then acts.
    mode: &'static str,
}

impl GatedMcp {
    fn new(fixture: &TuiFixture) -> Self {
        Self {
            gate: fixture.home.path().join("mcp-gate"),
            methods: fixture.home.path().join("mcp-methods.log"),
            mode: "slow",
        }
    }

    /// The same server with an immediate handshake.
    fn ungated(fixture: &TuiFixture) -> Self {
        Self {
            mode: "ok",
            ..Self::new(fixture)
        }
    }

    fn config(&self) -> String {
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[mcp.servers.fake]\ncommand = [\"{}\", \"{}\", \"{}\", \"{}\"]\npass_env = [\"DX_FAKE_METHOD_LOG\"]\n",
            bash_on_path(),
            mcp_server_script().display(),
            self.mode,
            self.gate.display(),
        )
    }

    /// Let the server answer `initialize`.
    fn release(&self) {
        std::fs::write(&self.gate, b"go").expect("release the MCP handshake");
    }

    fn methods(&self) -> String {
        std::fs::read_to_string(&self.methods).unwrap_or_default()
    }

    /// The command that runs the interface against the gated server.
    ///
    /// A project layer may define an MCP server only when it is trusted, which
    /// the fixture grants for this run without recording a decision.
    fn command(&self, fixture: &TuiFixture) -> CommandBuilder {
        let mut command = fixture.command();

        command.env("DX_FAKE_METHOD_LOG", self.methods.display().to_string());

        command
    }
}

fn with_gated_mcp(server: &FakeServer) -> (TuiFixture, GatedMcp) {
    let fixture = TuiFixture::with_config(
        server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    );
    let gated = GatedMcp::new(&fixture);

    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        gated.config(),
    )
    .expect("write project config");

    (fixture, gated)
}

/// Wait until the fake server recorded one request method.
async fn wait_for_mcp_method(gated: &GatedMcp, method: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;

    while Instant::now() < deadline {
        if gated.methods().lines().any(|line| line == method) {
            return true;
        }

        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    gated.methods().lines().any(|line| line == method)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_frame_does_not_wait_for_mcp_servers() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let (fixture, gated) = with_gated_mcp(&server);
    let mut session = Session::start_command(gated.command(&fixture));

    // The same budget the catalog test uses. The handshake is held, so a first
    // frame that appears at all proves startup no longer waits for it.
    assert!(
        session.wait_for_ready(Duration::from_secs(2)),
        "the first frame waited for the MCP handshake: {:?}",
        session.screen
    );
    assert!(
        wait_for_mcp_method(&gated, "initialize", Duration::from_secs(5)).await,
        "the MCP server was never contacted: {:?}",
        gated.methods()
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn warm_catalog_does_not_bypass_the_mcp_startup_gate() {
    let catalog_gate = Arc::new(Notify::new());
    let models = serde_json::json!({"data":[{"id":"vendor/test-model","context_length":64000}]});
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("after mcp"))],
        Reply::json(models.to_string()).with_gate(catalog_gate.clone()),
    )
    .await;
    let (fixture, gated) = with_gated_mcp(&server);
    gated.release();
    catalog_gate.notify_one();
    let mut prime = Session::start_command(gated.command(&fixture));
    assert!(
        prime.wait_for("64k", Duration::from_secs(10)),
        "{}",
        prime.screen
    );
    assert!(prime.quit().0);
    std::fs::remove_file(&gated.gate).unwrap();

    let mut session = Session::start_command(gated.command(&fixture));

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"hello\r");

    assert!(
        session.wait_for(
            "Waiting for MCP servers before running this prompt",
            Duration::from_secs(10)
        ),
        "the prompt was not held while MCP startup was pending: {:?}",
        session.screen
    );
    assert!(
        server.requests().is_empty(),
        "a chat request was made before the MCP servers settled"
    );

    gated.release();

    assert!(
        session.wait_for("after mcp", Duration::from_secs(20)),
        "the queued prompt never ran: {:?}",
        session.screen
    );
    catalog_gate.notify_one();

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");

    // The first request can already search the settled registry, but no
    // remote schema is sent until the model selects it.
    let tools = requests[0].body["tools"].as_array().expect("tools");
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "tool_search")
    );
    assert!(
        !tools
            .iter()
            .any(|tool| tool["function"]["name"] == "mcp__fake__echo")
    );

    let system = requests[0].body["messages"][0]["content"]
        .as_str()
        .expect("system content");

    assert!(
        system.contains("tool_search") && !system.contains("mcp__fake__echo"),
        "the first prompt did not advertise search without naming the MCP tool: {system}"
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_waits_for_mcp_discovery_after_a_mode_switch() {
    let server = FakeServer::start(vec![Reply::body(text_stream("after cutover"))]).await;
    let (fixture, gated) = with_gated_mcp(&server);
    let mut command = gated.command(&fixture);
    command.arg("--mode");
    command.arg("plan");
    command.env("DX_SANDBOX", "disabled");
    let mut session = Session::start_command(command);

    assert!(session.wait_for("planning sandbox is unavailable", Duration::from_secs(10)));
    session.send(b"\t");
    assert!(wait_for_mcp_method(&gated, "initialize", Duration::from_secs(10)).await);
    session.send(b"hello\r");
    assert!(session.wait_for("before running this prompt", Duration::from_secs(10)));
    assert!(server.requests().is_empty());

    gated.release();
    assert!(session.wait_for("after cutover", Duration::from_secs(10)));
    let requests = server.requests();
    assert_eq!(requests.len(), 1);
    let tools = requests[0].body["tools"].as_array().unwrap();
    assert!(
        tools
            .iter()
            .any(|tool| tool["function"]["name"] == "tool_search")
    );
    assert!(session.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_session_reports_mcp_servers_stopped_and_withdraws_their_tools() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "search-echo",
            "tool_search",
            &serde_json::json!({"query": "mcp__fake__echo"}),
        )),
        Reply::body(text_stream("original session")),
        Reply::body(text_stream("fresh session")),
    ])
    .await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    );
    let mcp = GatedMcp::ungated(&fixture);

    std::fs::write(fixture.project.path().join(".dx/config.toml"), mcp.config())
        .expect("write project config");

    let mut session = Session::start_command(mcp.command(&fixture));

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"original prompt\r");
    assert!(session.wait_for("original session", Duration::from_secs(20)));
    assert!(session.wait_for_idle(Duration::from_secs(20)));
    session.send(b"/mcp\r");
    assert!(
        session.wait_for_visible("MCP servers", Duration::from_secs(20)),
        "the MCP drawer did not open: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("running", Duration::from_secs(20)),
        "the server was not listed as running: {:?}",
        session.text()
    );
    session.send(b"\r");
    assert!(
        session.wait_for_visible("Tools:", Duration::from_secs(20)),
        "the MCP details never opened: {:?}",
        session.text()
    );
    assert!(
        session.text().contains("mcp__fake__echo"),
        "the MCP details did not list the tools: {:?}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Tools:", Duration::from_secs(20)),
        "the MCP details did not return to the list: {:?}",
        session.text()
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("s stop", Duration::from_secs(20)),
        "the MCP drawer did not close: {:?}",
        session.text()
    );

    // The driver handles the two commands in order: the switch first, then the
    // prompt, so the request below is the new session's first.
    session.send(b"/new\r");
    session.send(b"hello\r");

    assert!(
        session.wait_for("fresh session", Duration::from_secs(20)),
        "the prompt never ran in the new session: {:?}",
        session.screen
    );

    assert!(session.wait_for_idle(Duration::from_secs(20)));
    session.send(b"/mcp\r");
    assert!(
        session.wait_for_visible("MCP servers", Duration::from_secs(20)),
        "the MCP drawer did not open in the new session: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("stopped", Duration::from_secs(20)),
        "the previous server was not reported as stopped: {:?}",
        session.text()
    );
    session.send(b"\r");
    assert!(
        session.wait_for_visible("No tools available", Duration::from_secs(20)),
        "the stopped server's details were missing: {:?}",
        session.text()
    );
    assert!(
        !session.text().contains("mcp__fake__echo"),
        "a stopped server still listed tools: {:?}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("No tools available", Duration::from_secs(20)),
        "the stopped server's details did not close: {:?}",
        session.text()
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Enter details", Duration::from_secs(20)),
        "the MCP drawer did not close: {:?}",
        session.text()
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    assert!(
        requests[0].body["tools"]
            .to_string()
            .contains("tool_search")
    );
    assert!(
        requests[1].body["tools"]
            .to_string()
            .contains("mcp__fake__echo")
    );
    let tools = requests[2].body["tools"].as_array().expect("tools");

    assert!(
        !tools.iter().any(|tool| {
            let name = tool["function"]["name"].as_str().unwrap_or_default();
            name == "tool_search" || name.starts_with("mcp__")
        }),
        "the new session kept the previous session's MCP tools: {tools:?}"
    );

    let system = requests[2].body["messages"][0]["content"]
        .as_str()
        .expect("system content");

    assert!(
        !system.contains("<mcp>"),
        "the new session's prompt still lists MCP tools: {system}"
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_mcp_server_does_not_block_the_first_frame() {
    let server = FakeServer::start(vec![Reply::body(text_stream("without mcp"))]).await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[mcp.servers.broken]\ncommand = [\"/nonexistent/dx-test-mcp\"]\n",
    );
    let command = fixture.command();

    let mut session = Session::start_command(command);

    assert!(
        session.wait_for_ready(Duration::from_secs(2)),
        "the first frame waited for a failing MCP server: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("could not start", Duration::from_secs(20)),
        "the failed server produced no warning: {:?}",
        session.screen
    );

    session.send(b"hello\r");

    assert!(
        session.wait_for("without mcp", Duration::from_secs(20)),
        "the run stopped with the server that failed: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");

    let tools = requests[0].body["tools"].as_array().expect("tools");

    assert!(
        !tools.iter().any(|tool| {
            tool["function"]["name"]
                .as_str()
                .unwrap_or_default()
                .starts_with("mcp__")
        }),
        "a server that never started contributed tools: {tools:?}"
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quitting_while_mcp_is_pending_exits_cleanly() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let (fixture, gated) = with_gated_mcp(&server);
    let mut session = Session::start_command(gated.command(&fixture));

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    assert!(
        wait_for_mcp_method(&gated, "initialize", Duration::from_secs(5)).await,
        "the MCP server was never contacted: {:?}",
        gated.methods()
    );

    let (success, screen) = session.quit();

    assert!(
        success,
        "the pending MCP startup kept the process alive: {screen:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_without_a_configured_model_starts_model_less_and_remembers_the_selection() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::start(vec![Reply::body(text_stream("answered"))]).await;
    let fixture = TuiFixture::with_config(&server, "");
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // Nothing configured a model and nothing was remembered, so the interface
    // starts model-less and the footer shows the empty selection.
    assert!(
        session.wait_for_visible("no model", Duration::from_secs(20)),
        "the model-less start never reached the footer: {:?}",
        session.screen
    );

    // Submitting without a model names the two ways to pick one.
    session.send(b"hello\r");

    assert!(
        session.wait_for("no model selected", Duration::from_secs(20)),
        "a prompt without a model ran instead of explaining: {:?}",
        session.screen
    );
    assert!(server.requests().is_empty());

    // Clear the retained draft (Enter without a model keeps it), then pick
    // the catalog model; the selection is applied and remembered.
    session.send(b"\x15");
    session.send(b"/model\r");
    assert!(
        session.wait_for("vendor/test-model", Duration::from_secs(20)),
        "the picker never showed the discovered model: {:?}",
        session.screen
    );
    session.send(b"\r");
    assert!(
        session.wait_for_gone("Search:", Duration::from_secs(20)),
        "the picker never closed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("vendor/test-model", Duration::from_secs(20)),
        "the selected model never reached the footer: {:?}",
        session.screen
    );

    session.send(b"hello\r");

    assert!(
        session.wait_for("answered", Duration::from_secs(20)),
        "the prompt never ran after selecting a model: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/test-model")
    );

    let (success, _screen) = session.quit();

    assert!(success);

    let remembered = std::fs::read_to_string(fixture.home.path().join("state/dx/last_model.json"))
        .expect("the TUI remembered the applied model");
    assert!(
        remembered.contains("litellm:vendor/test-model"),
        "{remembered}"
    );
    assert_eq!(
        std::fs::metadata(fixture.home.path().join("state/dx/last_model.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    // A second model-less start in the same state directory reuses the
    // remembered, authenticated model.
    let mut again = Session::start(&fixture);
    assert!(again.wait_for_ready(Duration::from_secs(20)));
    assert!(
        again.wait_for_visible("vendor/test-model", Duration::from_secs(20)),
        "the remembered model was not selected at startup: {:?}",
        again.screen
    );
    assert!(again.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_model_flag_outranks_the_remembered_model_and_provider_config() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("flag answer")),
        Reply::body(text_stream("configured answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let remembered = fixture.home.path().join("state/dx/last_model.json");

    std::fs::create_dir_all(remembered.parent().unwrap()).unwrap();
    std::fs::write(
        &remembered,
        r#"{"version":1,"model":"litellm:vendor/remembered-model"}"#,
    )
    .unwrap();

    // The global --model flag wins over the remembered pin even though the
    // project config names another model.
    let mut command = fixture.command();
    command.arg("--model");
    command.arg("litellm:vendor/flag-model");

    let mut session = Session::start_command(command);

    assert!(
        session.wait_for_visible("vendor/flag-model", Duration::from_secs(20)),
        "the --model pin never reached the footer: {:?}",
        session.screen
    );
    session.send(b"hello\r");
    assert!(
        session.wait_for("flag answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/flag-model")
    );
    assert!(session.quit().0);

    // Without the flag the configured project model still wins over the
    // remembered pin.
    let mut configured = Session::start(&fixture);
    assert!(
        configured.wait_for_visible("vendor/test-model", Duration::from_secs(20)),
        "the configured model was not selected: {:?}",
        configured.screen
    );
    configured.send(b"hello\r");
    assert!(
        configured.wait_for("configured answer", Duration::from_secs(20)),
        "{:?}",
        configured.screen
    );
    let requests = server.requests();
    assert_eq!(
        requests[1].body["model"],
        serde_json::json!("vendor/test-model")
    );
    assert!(configured.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_follow_up_runs_with_the_configured_model() {
    // The catalog is gated so the follow-up is queued while metadata is still
    // pending; it must then drain at the boundary without a `/model` step.
    let gate = Arc::new(Notify::new());
    let models = serde_json::json!({ "data": [{ "id": "vendor/test-model" }] }).to_string();
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("queued after configured"))],
        Reply::json(models).with_gate(Arc::clone(&gate)),
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"held prompt");
    session.send(b"\x11");

    assert!(
        session.wait_for("Follow-up: held prompt", Duration::from_secs(20)),
        "the follow-up was not queued: {:?}",
        session.screen
    );
    assert!(
        server.requests().is_empty(),
        "a queued prompt ran before the catalog resolved"
    );

    gate.notify_one();

    assert!(
        session.wait_for("queued after configured", Duration::from_secs(20)),
        "the queued prompt never ran with the configured model: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/test-model")
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalog_failure_warns_and_still_runs_the_prompt() {
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("after failure"))],
        Reply::status(500, "{\"error\":\"catalog down\"}"),
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"hello\r");

    assert!(
        session.wait_for("unavailable", Duration::from_secs(20)),
        "no visible catalog warning appeared: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("after failure", Duration::from_secs(20)),
        "the prompt did not run with fallback limits: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].body["max_tokens"],
        serde_json::json!(3276),
        "the fallback output budget was not used"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_startup_warning_never_reaches_the_composer() {
    // A configured model this catalog does not list makes the driver both push
    // the unresolved-model warning to the transcript and log it. The log must
    // not reach stderr: in the alternate screen that is the composer itself.
    let models = serde_json::json!({ "data": [{ "id": "vendor/test-model" }] }).to_string();
    let server = FakeServer::start_with_models_reply(vec![], Reply::json(models)).await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/unlisted-model\"\n",
    );
    let mut command = fixture.command();

    command.env("DX_LOG", "warn");

    let mut session = Session::start_command(command);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    assert!(
        session.wait_for(
            "was not found in the model catalog",
            Duration::from_secs(20)
        ),
        "the transcript never showed the model warning: {:?}",
        session.screen
    );
    // The raw log keeps every byte, so a log line is caught even if the next
    // frame overwrote it on the visible screen.
    assert!(
        !session.screen.contains("WARN"),
        "a tracing log line reached the terminal: {:?}",
        session.screen
    );

    let log = std::fs::read_to_string(fixture.home.path().join("state/dx/logs/dx.log"))
        .expect("the diagnostic log file");

    assert!(log.contains("WARN"), "no warning was logged: {log:?}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_dashboard_uses_cached_metadata_without_waiting_for_refresh() {
    let gate = Arc::new(Notify::new());
    let models = serde_json::json!({ "data": [{
        "id": "vendor/test-model", "context_length": 64000,
        "top_provider": {"max_completion_tokens": 1234}
    }]});
    let server = FakeServer::start_with_models_reply(
        vec![
            Reply::body(text_stream("WARM-DASHBOARD-ANSWER")),
            Reply::body(text_stream("AFTER-REFRESH-ANSWER")),
        ],
        Reply::json(models.to_string()).with_gate(gate.clone()),
    )
    .await;
    let fixture = TuiFixture::new(&server);
    gate.notify_one();
    let mut prime = Session::start_command(fixture.command());
    assert!(
        prime.wait_for("64k", Duration::from_secs(10)),
        "{}",
        prime.screen
    );
    assert!(prime.quit().0);

    let snapshot = std::fs::read_dir(fixture.home.path().join("cache/dx/catalog"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut cached: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    cached["models"][0]["context_length"] = serde_json::json!(32000);
    cached["models"][0]["max_output_tokens"] = serde_json::json!(900);
    std::fs::write(snapshot, serde_json::to_vec(&cached).unwrap()).unwrap();

    let mut warm = Session::start_command(fixture.command());
    assert!(warm.wait_for_ready(Duration::from_secs(10)));
    warm.send(b"warm prompt\r");
    let answered = warm.wait_for("WARM-DASHBOARD-ANSWER", Duration::from_secs(5));
    gate.notify_one();
    assert!(answered, "{}", warm.screen);
    assert_eq!(server.requests()[0].body["max_tokens"], 900);
    assert!(
        warm.wait_for_visible("64k", Duration::from_secs(5)),
        "{}",
        warm.screen
    );
    warm.send(b"after refresh\r");
    assert!(
        warm.wait_for("AFTER-REFRESH-ANSWER", Duration::from_secs(5)),
        "{}",
        warm.screen
    );
    assert_eq!(server.requests()[1].body["max_tokens"], 1234);
    assert!(warm.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_catalog_timeout_warns_and_still_runs_the_prompt() {
    let gate = Arc::new(Notify::new());
    let models = serde_json::json!({ "data": [{ "id": "vendor/test-model" }] }).to_string();
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("after timeout"))],
        Reply::json(models).with_gate(Arc::clone(&gate)),
    )
    .await;
    let fixture = TuiFixture::new(&server);

    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\ncatalog_timeout_ms = 500\n",
    )
    .expect("write config");

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"hello\r");

    let started = Instant::now();

    assert!(
        session.wait_for("unavailable", Duration::from_secs(10)),
        "the catalog timeout was not reported: {:?}",
        session.screen
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the metadata deadline was not honored"
    );
    assert!(
        session.wait_for("after timeout", Duration::from_secs(20)),
        "the prompt did not run after the timeout: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_tui_stops_redrawing() {
    let server = FakeServer::start(vec![Reply::body(text_stream("quiet"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.drain();

    let before = session.screen.len();

    std::thread::sleep(Duration::from_millis(300));
    session.drain();

    assert_eq!(session.screen.len(), before, "the idle TUI kept redrawing");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_terminal_is_restored_after_a_provider_error() {
    // A non-retryable status reports the provider error without a retry wait.
    let server = FakeServer::start(vec![Reply::status(400, "{\"error\":\"boom\"}")]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"trigger an error\r");

    assert!(
        session.wait_for("Error:", Duration::from_secs(20)),
        "the provider error never appeared: {:?}",
        session.screen
    );

    let (success, _screen, raw) = session.quit_with_raw();

    assert!(success, "dx did not exit cleanly: {raw:?}");
    assert!(
        raw.contains("\u{1b}[?1049l"),
        "the alternate screen was not restored after an error"
    );
    assert!(
        raw.contains("\u{1b}[?1006l"),
        "mouse capture was not disabled after an error"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_navigation_works_across_wide_and_narrow_dashboard_sizes() {
    let server = FakeServer::start(vec![Reply::body(text_stream("draft received"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));
    assert!(
        session.wait_for_input_ready(timeout),
        "the interface never consumed a keystroke: {}",
        session.text()
    );
    session.resize(120, 26);
    session.send(b"?tasks\r");
    assert!(
        session.wait_for_visible("Tasks", timeout),
        "the tasks drawer never opened in the wide layout: {}",
        session.text()
    );
    assert!(
        session.wait_for_visible("No tasks", timeout),
        "the wide layout never rendered its empty tasks drawer: {}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("No tasks", timeout),
        "the tasks drawer did not close: {}",
        session.text()
    );
    session.send(b"?agents\r");
    assert!(
        session.wait_for_visible("No subagents", timeout),
        "{}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("No subagents", timeout),
        "{}",
        session.text()
    );
    session.send(b"?process\r");
    assert!(
        session.wait_for_visible("No processes", timeout),
        "{}",
        session.text()
    );
    session.resize(68, 16);
    assert!(session.wait_for_visible("Coding · ", timeout));
    assert!(
        session.wait_for_visible("No processes", timeout),
        "{}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("No processes", timeout),
        "the process drawer did not close: {}",
        session.text()
    );
    session
        .send(b"this is a long prompt that wraps in a narrow composer without losing its ending\r");
    assert!(
        session.wait_for("draft received", timeout),
        "{}",
        session.text()
    );
    let (success, _) = session.quit();
    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrapped_and_multiline_drafts_keep_their_rows_and_move_by_visual_row() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("wrapped answer")),
        Reply::body(text_stream("multiline answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));
    assert!(
        session.wait_for_input_ready(timeout),
        "the interface never consumed a keystroke: {}",
        session.text()
    );

    let long = format!("PREFIX-{}-SUFFIX", "a".repeat(240));
    session.send(format!("\x1b[200~{long}\x1b[201~").as_bytes());
    assert!(
        session.wait_for_visible("SUFFIX", timeout),
        "the wrapped tail was hidden: {:?}",
        session.screen
    );

    // Home moves to the start of the last visual row, not the logical line,
    // and the draft keeps all six rows visible.
    session.send(b"\x01");
    session.send(b"X");
    assert!(
        session.wait_for_visible("Xaaaaaaaa", timeout),
        "Home did not move inside the wrapped row: {:?}",
        session.screen
    );
    assert!(
        session.visible.contains("PREFIX-"),
        "the composer collapsed and hid the draft: {:?}",
        session.screen
    );
    assert!(session.visible.contains("SUFFIX"), "{:?}", session.screen);

    session.send(b"\x05");
    session.send(b"Y");
    assert!(
        session.wait_for_visible("SUFFIXY", timeout),
        "End did not reach the wrapped row's end: {:?}",
        session.screen
    );
    session.send(b"\r");
    assert!(
        session.wait_for("wrapped answer", timeout),
        "{:?}",
        session.screen
    );

    let journal = session_journal(&fixture);

    assert!(journal.contains("PREFIX-"), "{journal}");
    assert!(
        !journal.contains("XPREFIX-"),
        "Home jumped to the logical start: {journal}"
    );
    assert!(journal.contains("SUFFIXY"), "{journal}");

    // A multiline draft sizes from all its lines, so moving up to the middle
    // row does not hide the last one.
    session.send(b"\x1b[200~first line\nsecond row\nthird line\x1b[201~");
    assert!(
        session.wait_for_visible("third line", timeout),
        "{:?}",
        session.screen
    );
    session.send(b"\x1b[A");
    session.send(b"X");
    assert!(
        session.wait_for_visible("second rowX", timeout),
        "{:?}",
        session.screen
    );
    assert!(
        session.visible.contains("first line") && session.visible.contains("third line"),
        "the composer collapsed around the cursor row: {:?}",
        session.screen
    );
    session.send(b"\r");
    assert!(
        session.wait_for("multiline answer", timeout),
        "{:?}",
        session.screen
    );

    let journal = session_journal(&fixture);

    assert!(
        journal.contains("first line\\nsecond rowX\\nthird line"),
        "{journal}"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_keystroke_burst_written_at_once_keeps_its_tail() {
    // One write containing a whole prompt: the reply proves the trailing Enter
    // arrived, and the journal proves no character was lost. This is a smoke
    // test for a wedged or lossy reader; it does not reliably reproduce the
    // edge-triggered stall, which is a rare short-read race (see the loaded
    // navigation test).
    const BURST: &str = "a burst of keystrokes in a single write keeps its tail";

    let server = FakeServer::start(vec![Reply::body(text_stream("burst received"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));
    session.send(format!("{BURST}\r").as_bytes());

    assert!(
        session.wait_for("burst received", timeout),
        "the burst never reached the model: {}",
        session.text()
    );
    assert!(
        session_journal(&fixture).contains(BURST),
        "the prompt lost its tail: {}",
        session_journal(&fixture)
    );
    let (success, _) = session.quit();
    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn classified_provider_errors_render_one_safe_route_labeled_row() {
    let server = FakeServer::start(vec![Reply::status(
        429,
        r#"{"error":{"message":"private-provider-body","type":"budget_exceeded"}}"#,
    )])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"trigger a credit error\r");
    assert!(session.wait_for("Credits exhausted", Duration::from_secs(20)));
    let text = session.text();
    assert_eq!(text.matches("Credits exhausted").count(), 1, "{text}");
    assert!(text.contains("Credits exhausted · LiteLLM"), "{text}");
    assert!(!session.screen.contains("private-provider-body"));
    let (success, _) = session.quit();
    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_edit_applies_without_an_approval_panel() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "edit_file",
            &serde_json::json!({ "path": "app.txt", "edits": [{ "old_text": "old", "new_text": "new" }] }),
        )),
        Reply::body(text_stream("edit applied")),
    ])
    .await;

    let fixture = TuiFixture::new(&server);

    std::fs::write(fixture.project.path().join("app.txt"), "old\n").expect("write file");

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"rename old to new\r");

    assert!(
        session.wait_for("edit applied", Duration::from_secs(20)),
        "the ordinary edit never finished: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("✓ Edited 1 file", Duration::from_secs(20)),
        "the collapsed edit summary was missing: {:?}",
        session.text()
    );
    session.send(b"\x0f");
    assert!(
        session.wait_for_visible("Edited app.txt", Duration::from_secs(20)),
        "the expanded edit details were missing: {:?}",
        session.text()
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.project.path().join("app.txt")).expect("read file"),
        "new\n"
    );
    assert!(screen.contains("Edited app.txt"), "{screen:?}");
    assert!(!screen.contains("approval required"), "{screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outside_write_applies_without_an_approval_panel() {
    let content = "BEGIN-MARKER written outside END-WRITE-SENTINEL";
    let outside = tempfile::Builder::new()
        .prefix("dx-pty-outside-")
        .tempdir_in(env!("CARGO_TARGET_TMPDIR"))
        .expect("outside");
    let path = outside.path().join("final-destination.txt");
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &serde_json::json!({ "content": content, "path": path }),
        )),
        Reply::body(text_stream("write complete")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"write outside the project\r");

    assert!(
        session.wait_for("write complete", Duration::from_secs(20)),
        "the outside write never finished: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
    assert_eq!(std::fs::read_to_string(&path).expect("read file"), content);
    assert!(!screen.contains("approval required"), "{screen:?}");
    assert!(!screen.contains("danger:"), "{screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transcript_long_tool_output_is_visible_and_scrollable() {
    let body = std::iter::once("FIRST-TRANSCRIPT-SENTINEL".to_owned())
        .chain((1..=120).map(|line| format!("output line {line}")))
        .chain(std::iter::once("FINAL-TRANSCRIPT-SENTINEL".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "read_file",
            &serde_json::json!({ "path": "long-output.txt" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    std::fs::write(fixture.project.path().join("long-output.txt"), &body).expect("write file");

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"show the long output\r");

    assert!(
        session.wait_for_visible("✓ Read 1 file", Duration::from_secs(20)),
        "the collapsed read row was missing: {:?}",
        session.screen
    );

    // Expand the output before paging to its beginning.
    session.send(b"\x0f");
    session.drain();

    assert!(
        session.wait_for("FINAL-TRANSCRIPT-SENTINEL", Duration::from_secs(20)),
        "the end of the expanded tool output never appeared: {:?}",
        session.screen
    );

    session.resize(50, 16);
    // Let the resize redraw settle before page keys arrive, so the page step
    // is computed from the new viewport rather than the previous one.
    session.drain();

    for _ in 0..30 {
        session.send(b"\x1b[5~");
    }

    assert!(
        session.wait_for("output line 1", Duration::from_secs(20)),
        "the start of the tool output could not be reached: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edit_previews_show_the_diff_and_expand_with_ctrl_o() {
    let replacement = (1..=10)
        .map(|line| format!("preview line {line}\n"))
        .collect::<String>();
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "edit_file",
            &serde_json::json!({
                "path": "preview.txt",
                "edits": [{ "old_text": "original", "new_text": replacement }]
            }),
        )),
        Reply::body(text_stream("edited")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    std::fs::write(fixture.project.path().join("preview.txt"), "original").unwrap();
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"edit the preview file\r");

    assert!(
        session.wait_for_visible("✓ Edited 1 file", Duration::from_secs(20)),
        "the finished edit summary never appeared: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("@@ edit 1 @@"),
        "the edit preview was not collapsed: {:?}",
        session.screen
    );

    session.send(b"\x0f");

    assert!(
        session.wait_for_visible("@@ edit 1 @@", Duration::from_secs(20)),
        "ctrl+o did not expand the edit preview: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("Edited", Duration::from_secs(20)),
        "the expanded edit header was missing: {:?}",
        session.screen
    );
    assert_eq!(
        std::fs::read_to_string(fixture.project.path().join("preview.txt")).unwrap(),
        replacement
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scratch_files_in_tmp_are_read_and_written_without_approval() {
    let path = format!("/tmp/dx-pty-scratch-{}.txt", std::process::id());

    let _ = std::fs::remove_file(&path);

    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &serde_json::json!({ "path": path, "content": "scratch-content" }),
        )),
        Reply::body(tool_stream(
            "call-2",
            "read_file",
            &serde_json::json!({ "path": path }),
        )),
        Reply::body(text_stream("scratch ok")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"use scratch space\r");

    assert!(
        session.wait_for("scratch ok", Duration::from_secs(20)),
        "the scratch turn never finished: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("approval required"),
        "a scratch write or read asked for approval: {:?}",
        session.screen
    );
    assert_eq!(
        std::fs::read_to_string(&path).expect("scratch file"),
        "scratch-content"
    );
    session.send(b"\x0f");
    assert!(
        session.wait_for("scratch-content", Duration::from_secs(20)),
        "the /tmp read preview was missing: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();
    let _ = std::fs::remove_file(&path);

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mouse_wheel_scrolls_the_transcript_and_capture_is_restored() {
    let body = std::iter::once("FIRST-MOUSE-SENTINEL".to_owned())
        .chain((1..=120).map(|line| format!("mouse line {line}")))
        .chain(std::iter::once("FINAL-MOUSE-SENTINEL".to_owned()))
        .collect::<Vec<_>>()
        .join("\n");
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "read_file",
            &serde_json::json!({ "path": "mouse-output.txt" }),
        )),
        Reply::body(text_stream("done")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    std::fs::write(fixture.project.path().join("mouse-output.txt"), &body).expect("write file");

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"show the long output\r");

    assert!(session.wait_for_visible("✓ Read 1 file", Duration::from_secs(20)));
    session.send(b"\x0f");
    session.drain();

    assert!(
        session.wait_for("FINAL-MOUSE-SENTINEL", Duration::from_secs(20)),
        "the end of the expanded tool output never appeared: {:?}",
        session.screen
    );

    for _ in 0..60 {
        session.send(b"\x1b[<64;10;10M");
    }

    assert!(
        session.wait_for("FIRST-MOUSE-SENTINEL", Duration::from_secs(20)),
        "the mouse wheel could not reach the start: {:?}",
        session.screen
    );

    let (success, _screen, raw) = session.quit_with_raw();

    assert!(success, "dx did not exit cleanly: {raw:?}");
    assert!(
        raw.contains("\u{1b}[?1006l"),
        "mouse capture was not disabled after wheel scrolling"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn config_trust_tui_uses_the_trusted_endpoint() {
    let trusted = FakeServer::start(vec![Reply::body(text_stream("trusted answer"))]).await;
    let untrusted = FakeServer::start(vec![Reply::body(text_stream("untrusted answer"))]).await;
    let fixture = TuiFixture::new(&trusted).untrusted();
    let user = fixture.home.path().join("config/dx");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(
        user.join("config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"{}\"\n",
            trusted.base_url()
        ),
    )
    .unwrap();

    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"{}\"\n",
            untrusted.base_url()
        ),
    )
    .expect("write project config");

    let mut command = fixture.command();
    command.env_remove("LITELLM_BASE_URL");
    let mut session = Session::start_command(command);

    // The project selects an endpoint, so it needs a trust decision. Continuing
    // without project configuration is the behavior this test has always
    // checked: the user's own endpoint is used.
    assert!(session.wait_for("Do not start the session", Duration::from_secs(20)));
    session.send(b"2");

    assert!(
        session.wait_for_gone("Do not start the session", Duration::from_secs(20)),
        "the trust prompt never closed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"say hello\r");

    assert!(
        session.wait_for("trusted answer", Duration::from_secs(20)),
        "the trusted endpoint's answer never appeared: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
    assert!(untrusted.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tui_turn_reads_then_edits_without_approval() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "read_file",
            &serde_json::json!({ "path": "app.txt" }),
        )),
        Reply::body(tool_stream(
            "call-2",
            "edit_file",
            &serde_json::json!({ "path": "app.txt", "edits": [{ "old_text": "old", "new_text": "new" }] }),
        )),
        Reply::body(text_stream("read and edit complete")),
    ])
    .await;

    let fixture = TuiFixture::new(&server);

    std::fs::write(fixture.project.path().join("app.txt"), "old\n").expect("write file");

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"read and change app.txt\r");

    assert!(
        session.wait_for("read and edit complete", Duration::from_secs(20)),
        "the turn never finished: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("✓ Read 1 file, edited 1 file", Duration::from_secs(20)),
        "the combined read/edit summary was missing: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("approval required"),
        "an ordinary edit asked for approval: {:?}",
        session.screen
    );
    session.send(b"\x0f");
    assert!(
        session.wait_for_visible("Edited app.txt", Duration::from_secs(20)),
        "the expanded edit details were missing: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
    assert_eq!(
        std::fs::read_to_string(fixture.project.path().join("app.txt")).expect("read file"),
        "new\n"
    );
    assert!(screen.contains("Edited app.txt"), "{screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enter_steers_a_running_turn_at_the_next_safe_boundary() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("first answer")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("steered answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"start a slow answer\r");

    wait_for_requests(&server, 1).await;

    session.send(b"use the other file\r");
    gate.notify_one();

    let deadline = Instant::now() + Duration::from_secs(20);

    while server.requests().len() < 2 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let requests = server.requests();

    assert!(requests.len() >= 2, "{requests:?}");
    let body = &requests[1].body;
    let contains_steering = body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .any(|message| message["content"].as_str() == Some("use the other file"));

    assert!(contains_steering, "{body}");
    assert!(
        session.wait_for("steered answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let screen = session.text();
    let delivered = screen
        .lines()
        .filter(|line| line.contains("use the other file"))
        .count();

    assert_eq!(
        delivered, 1,
        "the steer should be one transcript line: {screen:?}"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_tool_call_survives_a_steer() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": "sleep 1; printf survived" }),
        )),
        Reply::body(text_stream("tool done")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"run a slow command\r");
    wait_for_requests(&server, 1).await;

    assert!(
        session.wait_for("sleep 1", Duration::from_secs(20)),
        "the slow call never started: {:?}",
        session.screen
    );

    session.send(b"steer during the tool\r");

    assert!(
        session.wait_for("survived", Duration::from_secs(20)),
        "the steer cancelled the running call: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("not executed"),
        "a running call was marked not executed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("tool done", Duration::from_secs(20)),
        "the turn never reached the next model step: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        requests[1].body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| { message["content"].as_str() == Some("steer during the tool") }),
        "the steer was missing from the next request: {}",
        requests[1].body
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn alt_up_recalls_an_undelivered_steer_into_the_composer() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("first answer")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("second answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"start a slow answer\r");
    wait_for_requests(&server, 1).await;

    session.send(b"recall me\r");

    assert!(
        session.wait_for("Steering: recall me", Duration::from_secs(20)),
        "the steer was not offered for recall: {:?}",
        session.screen
    );

    session.send(b"\x1b[1;3A");

    assert!(
        session.wait_for_gone("Steering: recall me", Duration::from_secs(20)),
        "Alt-Up did not retract the steer: {:?}",
        session.screen
    );
    assert!(
        session.visible.contains("recall me"),
        "the steer did not return to the composer: {:?}",
        session.screen
    );

    gate.notify_one();

    assert!(
        session.wait_for("first answer", Duration::from_secs(20)),
        "the gated answer never ran: {:?}",
        session.screen
    );

    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        server.requests().len(),
        1,
        "a retracted steer still started another model step"
    );

    // The recalled text is a normal composer draft now, so submitting it runs
    // a fresh turn instead of arriving as an automatic continuation.
    session.send(b"\r");

    assert!(
        session.wait_for("second answer", Duration::from_secs(20)),
        "the recalled steer was never submitted: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(
        requests[1].body["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .any(|message| message["content"].as_str() == Some("recall me")),
        "the recalled steer was missing from the fresh turn: {}",
        requests[1].body
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_follow_ups_run_fifo_after_a_successful_turn() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("first answer")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("queued answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first prompt\r");
    wait_for_requests(&server, 1).await;

    session.send(b"second prompt");
    session.send(b"\x11");
    assert!(
        session.wait_for("Follow-up: second prompt", Duration::from_secs(20)),
        "the follow-up was not queued before the turn ended: {:?}",
        session.screen
    );
    gate.notify_one();

    assert!(
        session.wait_for("queued answer", Duration::from_secs(20)),
        "the queued turn did not run: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert!(requests.len() >= 2, "{requests:?}");
    let messages = requests[1].body["messages"].as_array().expect("messages");
    let has_second = messages
        .iter()
        .any(|message| message["content"].as_str() == Some("second prompt"));

    assert!(has_second, "{}", requests[1].body);

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reasoning_picker_shows_the_levels_the_model_advertises() {
    // Shapes taken from the live catalog: `gpt-6.1-sol` accepts through `max`,
    // while a narrower model stops at `high`.
    let models = serde_json::json!({
        "data": [
            { "id": "vendor/test-model", "context_length": 128000,
              "supported_parameters": ["reasoning"],
              "reasoning": { "mandatory": true, "default_enabled": true,
                             "supported_efforts": ["max", "xhigh", "high", "medium", "low"] } },
            { "id": "vendor/narrow-model", "context_length": 128000,
              "supported_parameters": ["reasoning"],
              "reasoning": { "mandatory": true, "default_enabled": true,
                             "supported_efforts": ["high", "medium", "low"] } }
        ]
    })
    .to_string();
    let server = FakeServer::start_with_models(vec![Reply::body(text_stream("ok"))], &models).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    // Alt+e opens the picker; the advertised levels must be offered.
    session.send(b"\x1be");

    assert!(
        session.wait_for("xhigh", Duration::from_secs(20)),
        "the advertised xhigh was not offered: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("max", Duration::from_secs(20)),
        "the advertised max was not offered: {:?}",
        session.screen
    );

    assert!(
        session.wait_for("Reasoning", Duration::from_secs(20)),
        "the picker never opened: {:?}",
        session.screen
    );

    // Walk to `max` and apply it, closing the picker in the same keystroke.
    for _ in 0..5 {
        session.send(b"\x1b[B");
    }

    session.send(b"\r");

    // Switching to the narrower model republishes its levels and clamps the
    // selection, which the footer's model row reports.
    assert!(
        session.wait_for(" · max", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"/model litellm:vendor/narrow-model\r");

    assert!(
        session.wait_for(" · high", Duration::from_secs(20)),
        "the effort did not clamp to the narrower model: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_picker_changes_the_model_at_a_turn_boundary() {
    let models = serde_json::json!({
        "data": [
            { "id": "vendor/test-model", "context_length": 32000 },
            { "id": "vendor/other-model", "context_length": 32000 }
        ]
    })
    .to_string();
    let server = FakeServer::start_with_models(
        vec![
            Reply::body(text_stream("first answer")),
            Reply::body(text_stream("second answer")),
        ],
        &models,
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first\r");

    assert!(
        session.wait_for("first answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    // Opening the picker and submitting the next prompt must wait for the
    // turn boundary; the busy line disappearing is that boundary.
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the first turn never finished: {:?}",
        session.screen
    );
    session.send(b"/model\r");

    assert!(
        session.wait_for("Model", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("vendor/other-model", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"[B\r");

    assert!(
        session.wait_for("vendor/other-model", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"second\r");

    assert!(
        session.wait_for("second answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();

    assert!(requests.len() >= 2, "{requests:?}");
    assert_eq!(
        requests[1].body["model"],
        serde_json::json!("vendor/other-model")
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_picker_updates_when_catalog_metadata_arrives() {
    let gate = Arc::new(Notify::new());
    let models = serde_json::json!({
        "data": [
            { "id": "vendor/test-model", "context_length": 32000 },
            { "id": "vendor/other-model", "context_length": 32000 }
        ]
    })
    .to_string();
    let server = FakeServer::start_with_models_reply(
        vec![Reply::body(text_stream("picker answer"))],
        Reply::json(models).with_gate(Arc::clone(&gate)),
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/model\r");

    assert!(
        session.wait_for("Model", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("vendor/test-model", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        !session.text().contains("vendor/other-model"),
        "the catalog was not actually gated: {:?}",
        session.screen
    );

    gate.notify_one();

    assert!(
        session.wait_for("vendor/other-model", Duration::from_secs(20)),
        "the open picker did not update after catalog load: {:?}",
        session.screen
    );

    session.send(b"\x1b[B\r");
    session.send(b"hello\r");

    assert!(
        session.wait_for("picker answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/other-model")
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn structured_questions_receive_a_choice_from_the_tui() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-question",
            "ask_user_question",
            &serde_json::json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which file?",
                    "options": [
                        { "label": "a.rs", "description": "first" },
                        { "label": "b.rs", "description": "second" }
                    ]
                }]
            }),
        )),
        Reply::body(text_stream("question handled")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"ask me\r");

    assert!(
        session.wait_for("Which file?", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"1");

    assert!(
        session.wait_for("question handled", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_multi_select_question_collects_checks_and_a_typed_answer() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-multi",
            "ask_user_question",
            &serde_json::json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which files?",
                    "multiSelect": true,
                    "options": [
                        { "label": "a.rs" },
                        { "label": "b.rs" }
                    ]
                }]
            }),
        )),
        Reply::body(text_stream("MULTI-COMPLETE")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"ask me\r");

    assert!(
        session.wait_for("Which files?", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // Space checks the highlighted option and 2 checks the second, then a
    // typed answer joins them before Done submits the question.
    session.send(b" ");
    session.send(b"2");
    session.send(b"t");
    session.send(b"and benches");
    session.send(b"\r");
    session.send(b"\x1b[B");
    session.send(b"\r");

    assert!(
        session.wait_for("MULTI-COMPLETE", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    wait_for_journal(&fixture, "a.rs, b.rs").await;

    let journal = session_journal(&fixture);

    assert!(
        journal.contains("a.rs, b.rs; wrote: and benches"),
        "{journal}"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_turn_holds_the_queue_until_alt_up() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        // A non-retryable rejection must not consume the queued follow-up's reply.
        Reply::status(400, "{\"error\":\"boom\"}").with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("queued after resume")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first\r");
    wait_for_requests(&server, 1).await;
    session.send(b"second");
    session.send(b"\x11");
    assert!(
        session.wait_for("Follow-up: second", Duration::from_secs(20)),
        "the follow-up was not queued before the turn failed: {:?}",
        session.screen
    );
    gate.notify_one();

    assert!(
        session.wait_for("Error:", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("held ·", Duration::from_secs(20)),
        "the held queue was not marked: {:?}",
        session.screen
    );

    // Alt-Up folds the held follow-up back into the composer; submitting it
    // is what actually runs it. If Alt-Up did nothing the composer stays empty
    // and the turn below never happens.
    session.send(b"\x1b[1;3A");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !session.visible.contains("second") || session.visible.contains("Follow-up: second") {
        assert!(Instant::now() < deadline, "{}", session.visible);
        if let Ok(chunk) = session.receiver.recv_timeout(Duration::from_millis(100)) {
            session.feed(&chunk);
        }
    }
    wait_for_journal(&fixture, "\"kind\":\"queue_retracted\"").await;
    session.send(b"\r");

    assert!(
        session.wait_for("queued after resume", Duration::from_secs(20)),
        "the held follow-up did not run after Alt-Up: {:?}",
        session.screen
    );

    let requests = server.requests();

    assert!(requests.len() >= 2, "{requests:?}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_picker_is_available_before_a_model_is_configured() {
    let models = serde_json::json!({
        "data": [{ "id": "vendor/test-model", "context_length": 32000 }]
    })
    .to_string();
    let server =
        FakeServer::start_with_models(vec![Reply::body(text_stream("configured later"))], &models)
            .await;
    let fixture = TuiFixture::new(&server);

    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        "[provider]\n",
    )
    .unwrap();

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI did not start without a model: {:?}",
        session.screen
    );
    // No model is selected yet: the footer says so instead of a built-in
    // default.
    assert!(
        session.wait_for_visible("no model", Duration::from_secs(20)),
        "the model-less footer never appeared: {:?}",
        session.screen
    );
    session.send(b"/model\r");

    assert!(
        session.wait_for("Model", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("vendor/test-model", Duration::from_secs(20)),
        "the picker never showed the discovered model: {:?}",
        session.screen
    );
    // Selecting the discovered model is what makes a prompt runnable.
    session.send(b"\r");

    // The picker closes immediately, but the footer model is updated by the
    // driver's ModelChanged event, so the redraw is what proves the switch.
    assert!(
        session.wait_for_gone("Search:", Duration::from_secs(20)),
        "the picker never closed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("vendor/test-model", Duration::from_secs(20)),
        "the selected model never reached the footer: {:?}",
        session.screen
    );
    session.send(b"hello\r");

    assert!(
        session.wait_for("configured later", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();

    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/test-model")
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_updates_the_system_prompt_for_the_next_request() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("coding answer")),
        Reply::body(text_stream("first planning answer")),
        Reply::body(text_stream("second planning answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first question\r");

    assert!(session.wait_for("coding answer", Duration::from_secs(20)));

    session.send(b"/plan\r");

    assert!(
        session.wait_for("coding → plan", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"second question\r");

    assert!(
        session.wait_for("first planning answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"third question\r");

    assert!(
        session.wait_for("second planning answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();
    let coding = requests[0].body["messages"][0]["content"]
        .as_str()
        .expect("coding request system prompt");

    assert!(
        coding.contains("Do not substitute shell commands for ordinary source edits"),
        "the tuned editing contract did not reach the coding request: {coding}"
    );

    let system = requests[1].body["messages"][0]["content"]
        .as_str()
        .expect("switch request system prompt");

    assert!(system.contains("You are in plan mode"), "{system}");
    assert!(
        system.contains("edit_file for one or more exact-text replacements in one file"),
        "the tuned editing contract did not reach the planning request: {system}"
    );
    assert!(system.contains("<mode_change>"), "{system}");
    assert!(system.contains("from coding mode to plan mode"), "{system}");

    // The notice is for the first request after the switch only.
    let later = requests[2].body["messages"][0]["content"]
        .as_str()
        .expect("later request system prompt");

    assert!(!later.contains("<mode_change>"), "{later}");
    assert!(later.contains("You are in plan mode"), "{later}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_resume_keeps_the_current_session_journal_active() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "write-after-failed-resume",
            "write_file",
            &serde_json::json!({
                "path": "after-failed-resume.txt",
                "content": "recorded"
            }),
        )),
        Reply::body(text_stream("write finished")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let command = fixture.command();

    let mut session = Session::start_command(command);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/resume missing-session\r");

    assert!(
        session.wait_for("Cannot resume session", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"write the fixture file\r");

    assert!(
        session.wait_for("write finished", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let journal = session_journal(&fixture);

    assert!(
        fixture
            .project
            .path()
            .join("after-failed-resume.txt")
            .exists()
    );
    assert!(journal.contains("write the fixture file"), "{journal}");
    assert!(journal.contains("write-after-failed-resume"), "{journal}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn plan_mode_is_only_changed_by_user_commands() {
    let server = FakeServer::start(vec![Reply::body(text_stream("ok"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    wait_for_journal(&fixture, "\"mode\":\"plan\"").await;

    session.send(b"/code\r");

    wait_for_journal(&fixture, "\"mode\":\"coding\"").await;

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_explicit_pin_sends_its_raw_model_id() {
    let server = FakeServer::start(vec![Reply::body(text_stream("PINNED-MODEL-ANSWER"))]).await;
    let fixture = TuiFixture::new(&server);

    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
    )
    .expect("write config");

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"say something\r");

    assert!(
        session.wait_for("PINNED-MODEL-ANSWER", Duration::from_secs(20)),
        "the turn never finished: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");

    let requests = server.requests();

    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/test-model"),
        "{requests:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_models_updates_the_output_budget() {
    let models = serde_json::json!({
        "data": [
            {
                "id": "vendor/test-model",
                "context_length": 32000,
                "top_provider": { "max_completion_tokens": 8000 }
            },
            {
                "id": "vendor/small-model",
                "context_length": 16000,
                "top_provider": { "max_completion_tokens": 64 }
            }
        ]
    })
    .to_string();
    let server = FakeServer::start_with_models(
        vec![
            Reply::body(text_stream("first answer")),
            Reply::body(text_stream("second answer")),
        ],
        &models,
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first\r");
    assert!(session.wait_for("first answer", Duration::from_secs(20)));
    session.send(b"/model litellm:vendor/small-model\r");

    wait_for_journal(&fixture, "\"model\":\"vendor/small-model\"").await;
    session.send(b"second\r");

    assert!(
        session.wait_for("second answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();

    assert!(requests.len() >= 2, "{requests:?}");
    assert_eq!(requests[1].body["model"], "vendor/small-model");
    assert_eq!(requests[1].body["max_tokens"], 64);

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_a_session_restores_its_transcript() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("HISTORY_FIRST_ANSWER")),
        Reply::body(text_stream("HISTORY_SECOND_ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b" HISTORY_FIRST_PROMPT\r");

    assert!(
        session.wait_for("HISTORY_FIRST_ANSWER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    wait_for_journal(&fixture, "HISTORY_FIRST_ANSWER").await;

    let (success, _screen) = session.quit();

    assert!(success);

    let id = single_session_id(&fixture);
    let mut command = fixture.command();

    command.arg("--resume");
    command.arg(&id);

    let mut resumed = Session::start_command(command);

    assert!(
        resumed.wait_for("HISTORY_FIRST_PROMPT", Duration::from_secs(20)),
        "the restored prompt was not rendered: {:?}",
        resumed.screen
    );
    assert!(
        resumed.wait_for("HISTORY_FIRST_ANSWER", Duration::from_secs(20)),
        "the restored answer was not rendered: {:?}",
        resumed.screen
    );

    resumed.send(b"HISTORY_SECOND_PROMPT\r");

    assert!(
        resumed.wait_for("HISTORY_SECOND_ANSWER", Duration::from_secs(20)),
        "{:?}",
        resumed.screen
    );

    let (success, _screen) = resumed.quit();

    assert!(success);
}

/// An explicit session id is portable across the CLI and the TUI: each
/// frontend resumes the same journal, history travels with it, and a resumed
/// run emits only its own turn's deltas.
#[cfg(feature = "headless")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cross_frontend_resume_round_trip() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("FIRST_CLI_ANSWER")),
        Reply::body(text_stream("SECOND_TUI_ANSWER")),
        Reply::body(text_stream("THIRD_CLI_ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    let first = fixture
        .cli_command()
        .args(["run", "FIRST_CLI_PROMPT"])
        .output()
        .expect("the first CLI turn");

    assert!(
        first.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&first.stderr)
    );

    let id = single_session_id(&fixture);
    let mut command = fixture.command();

    command.arg("--resume");
    command.arg(&id);

    let mut session = Session::start_command(command);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the resumed TUI never became ready: {:?}",
        session.screen
    );
    session.send(b"SECOND_TUI_PROMPT\r");

    assert!(
        session.wait_for("SECOND_TUI_ANSWER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    wait_for_journal(&fixture, "SECOND_TUI_ANSWER").await;
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the TUI turn never finished: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "the TUI did not quit cleanly: {screen:?}");
    assert_eq!(single_session_id(&fixture), id);

    let third = fixture
        .cli_command()
        .args([
            "run",
            "--resume",
            &id,
            "THIRD_CLI_PROMPT",
            "--format",
            "json",
        ])
        .output()
        .expect("the final CLI resume");

    assert!(
        third.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&third.stderr)
    );
    assert_eq!(
        single_session_id(&fixture),
        id,
        "resuming must reuse the explicit session id"
    );

    let requests = server.requests();

    assert_eq!(
        requests.len(),
        3,
        "one model request per turn: {requests:?}"
    );

    let messages = requests[2].body["messages"]
        .as_array()
        .expect("the third request carries messages");

    assert_eq!(
        messages[1..]
            .iter()
            .filter_map(|message| message["content"].as_str())
            .collect::<Vec<_>>(),
        vec![
            "FIRST_CLI_PROMPT",
            "FIRST_CLI_ANSWER",
            "SECOND_TUI_PROMPT",
            "SECOND_TUI_ANSWER",
            "THIRD_CLI_PROMPT",
        ],
        "history did not carry across the frontends: {messages:?}"
    );

    let body = requests[2].body.to_string();

    for prompt in ["FIRST_CLI_PROMPT", "SECOND_TUI_PROMPT"] {
        assert_eq!(
            body.matches(prompt).count(),
            1,
            "{prompt} appears more than once in the third request: {body}"
        );
    }

    let stdout = std::str::from_utf8(&third.stdout).expect("UTF-8 JSONL");
    let answer = stdout
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("valid JSONL record"))
        .filter(|event| event["event"]["type"] == "text_delta")
        .map(|event| {
            event["event"]["text"]
                .as_str()
                .expect("delta text")
                .to_owned()
        })
        .collect::<String>();

    assert_eq!(
        answer, "THIRD_CLI_ANSWER",
        "only the new answer should stream"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resuming_a_session_restores_its_usage_totals() {
    let server = FakeServer::start(vec![Reply::body(text_stream_with_usage(
        "USAGE_ANSWER",
        1_200,
        340,
        "0.25",
        "gen-usage",
    ))])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"count the tokens\r");

    assert!(
        session.wait_for("USAGE_ANSWER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("↑1.2k ↓340", Duration::from_secs(20)),
        "the footer never showed the recorded usage: {:?}",
        session.screen
    );

    assert!(session.wait_for_visible("tok/s", Duration::from_secs(20)));
    assert!(
        session
            .text()
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .contains("? commands")
    );

    let (success, _screen) = session.quit();

    assert!(success);

    let id = single_session_id(&fixture);
    let mut command = fixture.command();

    command.arg("--resume");
    command.arg(&id);

    let mut resumed = Session::start_command(command);

    assert!(
        resumed.wait_for("↑1.2k ↓340", Duration::from_secs(20)),
        "the resumed footer lost the journaled usage: {:?}",
        resumed.screen
    );

    assert!(!resumed.text().contains("tok/s"));

    let (success, _screen) = resumed.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_invalid_resume_pin_keeps_the_current_dashboard_session() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("OLD-SESSION-ANSWER")),
        Reply::body(text_stream("CURRENT-SESSION-ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut old = Session::start(&fixture);
    assert!(old.wait_for_ready(Duration::from_secs(10)));
    old.send(b"old conversation prompt\r");
    assert!(old.wait_for("OLD-SESSION-ANSWER", Duration::from_secs(10)));
    wait_for_journal(&fixture, "OLD-SESSION-ANSWER").await;
    assert!(old.quit().0);

    let id = single_session_id(&fixture);
    let journal = fixture
        .home
        .path()
        .join("state/dx/sessions")
        .join(&id)
        .join("journal.jsonl");
    let bytes = std::fs::read_to_string(&journal).unwrap();
    let invalid = bytes.replace(r#""provider":"litellm""#, r#""provider":"unsupported""#);
    std::fs::write(&journal, &invalid).unwrap();

    let mut current = Session::start(&fixture);
    assert!(current.wait_for_ready(Duration::from_secs(10)));
    current.send(format!("/resume {id}\r").as_bytes());
    assert!(
        current.wait_for("unsupported billing route", Duration::from_secs(10)),
        "{}",
        current.screen
    );
    assert_eq!(server.requests().len(), 1);
    current.send(b"current conversation prompt\r");
    assert!(current.wait_for("CURRENT-SESSION-ANSWER", Duration::from_secs(10)));
    assert!(current.quit().0);
    let messages = server.requests()[1].body["messages"].to_string();
    assert!(messages.contains("current conversation prompt"));
    assert!(!messages.contains("old conversation prompt"));
    assert_eq!(std::fs::read_to_string(journal).unwrap(), invalid);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_restores_only_the_pending_image_and_only_a_normal_submission_sends_it() {
    for in_app in [false, true] {
        let server = FakeServer::start(vec![
            Reply::body(text_stream("IMAGE_FIRST_ANSWER")),
            Reply::body(text_stream("IMAGE_SECOND_ANSWER")),
            Reply::body(text_stream("IMAGE_THIRD_ANSWER")),
        ])
        .await;
        let fixture = TuiFixture::new(&server);
        let consumed = fixture.project.path().join("consumed.png");
        let pending = fixture.project.path().join("pending.png");
        for path in [&consumed, &pending] {
            std::fs::write(path, tiny_png()).unwrap();
        }

        let mut first = Session::start(&fixture);
        assert!(first.wait_for_ready(Duration::from_secs(20)));
        // Discovery gates an image submission: wait for the catalog footer
        // before typing a prompt, not just for the first frame.
        assert!(
            first.wait_for("?/128", Duration::from_secs(20)),
            "the catalog never settled: {:?}",
            first.screen
        );
        first.send(format!("/attach {}\r", consumed.display()).as_bytes());
        assert!(first.wait_for("[image #1]", Duration::from_secs(20)));
        first.send(b"FIRST_IMAGE_PROMPT\r");
        assert!(first.wait_for("IMAGE_FIRST_ANSWER", Duration::from_secs(20)));
        wait_for_journal(&fixture, "IMAGE_FIRST_ANSWER").await;
        first.send(format!("/attach {}\r", pending.display()).as_bytes());
        wait_for_journal_count(&fixture, "\"kind\":\"attachment\"", 2).await;
        // The journal can contain the answer and attachment before the UI
        // sees turn completion. Ctrl-C cancels rather than quits while busy.
        assert!(first.wait_for_idle(Duration::from_secs(20)));
        assert!(first.quit_with_draft().0);

        let id = single_session_id(&fixture);
        let mut command = fixture.command();
        if !in_app {
            command.arg("--resume");
            command.arg(&id);
        }
        let mut resumed = Session::start_command(command);
        assert!(resumed.wait_for_ready(Duration::from_secs(20)));
        if in_app {
            resumed.send(format!("/resume {id}\r").as_bytes());
        }
        assert!(resumed.wait_for("[image #1]", Duration::from_secs(20)));
        assert!(
            resumed.wait_for("?/128", Duration::from_secs(20)),
            "the resumed catalog never settled: {:?}",
            resumed.screen
        );
        // Ctrl-Q cannot take an image draft: the restored token and the typed
        // prompt stay put until the ordinary Enter submits them.
        resumed.send(b"SECOND_IMAGE_PROMPT\x11");
        tokio::time::sleep(Duration::from_millis(300)).await;
        resumed.drain();
        assert!(
            !resumed.text().contains("IMAGE_SECOND_ANSWER"),
            "Ctrl-Q queued an image draft: {:?}",
            resumed.screen
        );
        resumed.send(b"\r");
        assert!(resumed.wait_for("IMAGE_SECOND_ANSWER", Duration::from_secs(20)));
        wait_for_journal(&fixture, "IMAGE_SECOND_ANSWER").await;
        resumed.send(b"THIRD_IMAGE_PROMPT\r");
        assert!(resumed.wait_for("IMAGE_THIRD_ANSWER", Duration::from_secs(20)));
        assert!(resumed.quit().0);

        let requests = server.requests();
        for (request, (prompt, expected)) in requests[1..]
            .iter()
            .zip([("SECOND_IMAGE_PROMPT", 1), ("THIRD_IMAGE_PROMPT", 0)])
        {
            let content = request.body["messages"]
                .as_array()
                .unwrap()
                .iter()
                .rev()
                .find(|message| message["role"] == "user")
                .unwrap()["content"]
                .to_string();
            assert!(content.contains(prompt), "{content}");
            assert_eq!(
                content.matches("image_url").count(),
                expected * 2,
                "{content}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn switching_to_a_text_only_model_rejects_images() {
    let models = serde_json::json!({
        "data": [
            {
                "id": "vendor/test-model",
                "context_length": 32000,
                "architecture": { "input_modalities": ["text", "image"] }
            },
            {
                "id": "vendor/text-only",
                "context_length": 32000,
                "architecture": { "input_modalities": ["text"] }
            }
        ]
    })
    .to_string();
    let server = FakeServer::start_with_models(
        vec![
            Reply::body(text_stream("first answer")),
            Reply::body(text_stream("should not be requested")),
        ],
        &models,
    )
    .await;
    let fixture = TuiFixture::new(&server);
    let image = fixture.project.path().join("tiny.png");

    std::fs::write(&image, tiny_png()).unwrap();

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first\r");
    assert!(session.wait_for("first answer", Duration::from_secs(20)));
    wait_for_journal(&fixture, "first answer").await;
    session.send(b"/model litellm:vendor/text-only\r");
    wait_for_journal(&fixture, "vendor/text-only").await;
    session.send(format!("/attach {}\r", image.display()).as_bytes());

    assert!(
        session.wait_for("[image #1]", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"describe the image\r");
    wait_for_journal(&fixture, "describe the image").await;

    assert!(
        session.wait_for("image input", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert_eq!(server.requests().len(), 1);

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dangerous_commands_run_without_an_approval_prompt() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": "printf dangerous-tui-ok" }),
        )),
        Reply::body(text_stream("dangerous command done")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"run it\r");

    assert!(
        session.wait_for("dangerous command done", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.screen.contains("dangerous-tui-ok"),
        "{:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("approval required"),
        "{:?}",
        session.screen
    );
    assert!(!session.screen.contains("danger:"), "{:?}", session.screen);

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tab_toggles_between_coding_and_plan_mode() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"\t");

    wait_for_journal(&fixture, "\"mode\":\"plan\"").await;
    // The divider is drawn only once the interface has applied the switch, so
    // waiting for it is what makes the next Tab request the opposite mode
    // instead of repeating this one.
    assert!(
        session.wait_for("coding → plan", Duration::from_secs(20)),
        "the switch was never shown: {:?}",
        session.screen
    );

    session.send(b"\t");

    wait_for_journal_count(&fixture, "\"mode\":\"coding\"", 2).await;

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tab_after_a_presented_plan_draws_a_divider_and_keeps_the_plan() {
    let server = FakeServer::start(vec![Reply::body(tool_stream(
        "call-plan",
        "present_plan",
        &serde_json::json!({ "plan": "# PLAN-MARKER-77\n\nA short plan." }),
    ))])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    assert!(
        session.wait_for("coding → plan", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"present the plan\r");

    assert!(
        session.wait_for("Plan ready", Duration::from_secs(20)),
        "the plan hand-off never appeared: {:?}",
        session.screen
    );
    // Reply by keeping the plan; dismissing the panel reveals the plan block,
    // after which the normal Tab binding applies again.
    session.send(b"\x1b");

    assert!(
        session.wait_for_gone("Plan ready", Duration::from_secs(20)),
        "the plan hand-off never closed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("PLAN-MARKER-77", Duration::from_secs(20)),
        "the plan disappeared with the panel: {:?}",
        session.screen
    );

    session.send(b"\t");

    assert!(
        session.wait_for("plan → coding", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.text().contains("PLAN-MARKER-77"),
        "the plan block disappeared after the switch: {:?}",
        session.text()
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

/// Typing at the plan hand-off dismisses it and reaches the composer.
///
/// Regression: the panel branch returned early for every key and its fallback
/// dropped the rest, so typing did nothing and the composer never saw a
/// character.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typing_at_the_plan_hand_off_dismisses_it_and_reaches_the_composer() {
    let server = FakeServer::start(vec![Reply::body(tool_stream(
        "call-plan",
        "present_plan",
        &serde_json::json!({ "plan": "# PLAN-MARKER-78\n\nA short plan." }),
    ))])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    assert!(
        session.wait_for("coding → plan", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"present the plan\r");

    assert!(
        session.wait_for("Plan ready", Duration::from_secs(20)),
        "the plan hand-off never appeared: {:?}",
        session.screen
    );

    session.send(b"TYPED-X");

    assert!(
        session.wait_for_gone("Plan ready", Duration::from_secs(10)),
        "typing did not dismiss the hand-off: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("TYPED-X", Duration::from_secs(10)),
        "the typed text never reached the composer: {:?}",
        session.screen
    );

    // Ctrl-D only quits from an empty composer, so clear the typed text with
    // the editor's kill-to-start and wait for the redraw before asking to quit.
    // Sending Escape and Ctrl-D back to back would not work: the terminal
    // parser reads the byte after a lone Escape as part of that key, so both
    // keys would be lost.
    session.send(b"\x15");

    assert!(
        session.wait_for_gone("TYPED-X", Duration::from_secs(10)),
        "kill-to-start did not empty the composer: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

/// Ctrl-C keeps its meaning while the plan hand-off is up.
///
/// Regression: the panel swallowed every unhandled key, so Ctrl-C did nothing
/// and the interface could not be quit without dismissing the panel first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ctrl_c_at_the_plan_hand_off_still_quits() {
    let server = FakeServer::start(vec![Reply::body(tool_stream(
        "call-plan",
        "present_plan",
        &serde_json::json!({ "plan": "# PLAN-MARKER-79\n\nA short plan." }),
    ))])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    assert!(
        session.wait_for("coding → plan", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"present the plan\r");

    assert!(
        session.wait_for("Plan ready", Duration::from_secs(20)),
        "the plan hand-off never appeared: {:?}",
        session.screen
    );

    session.send(b"\x03");

    let status = session.wait_for_exit(Duration::from_secs(10));

    assert!(
        status.is_some_and(|status| status.success()),
        "Ctrl-C at the plan hand-off did not quit: {:?}",
        session.screen
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_completion_filters_and_tab_completes_a_command() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"/");

    assert!(
        session.wait_for("Tab complete", Duration::from_secs(20)),
        "the command popup never appeared: {:?}",
        session.screen
    );
    assert!(
        session.screen.contains("/reasoning"),
        "the popup did not list commands: {:?}",
        session.screen
    );

    session.send(b"pla");

    assert!(session.screen.contains("/plan"), "{:?}", session.screen);

    session.send(b"\t");
    session.send(b"\r");

    wait_for_journal(&fixture, "\"mode\":\"plan\"").await;

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn enter_runs_only_exact_commands_and_refuses_stray_tokens() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));

    // Tab only completes a partial command; Enter then runs the exact command.
    session.send(b"/pla\t\r");
    wait_for_journal(&fixture, "\"mode\":\"plan\"").await;
    session.send(b"/code\r");
    wait_for_journal(&fixture, "\"mode\":\"coding\"").await;

    // Enter on a partial command runs its highlighted first suggestion.
    session.send(b"/pla\r");
    wait_for_journal_count(&fixture, "\"mode\":\"plan\"", 2).await;

    session.send(b"/zzz\r");
    assert!(
        session.wait_for("unknown command /zzz", timeout),
        "an unknown command was accepted: {:?}",
        session.screen
    );
    session.send(b"\x15");

    session.send(b"/plan extra\r");
    assert!(
        session.wait_for("usage: /plan", timeout),
        "a stray argument was accepted: {:?}",
        session.screen
    );
    session.send(b"\x15");

    session.send(b"/reasoning \r");
    assert!(
        session.wait_for_visible("Reasoning", timeout),
        "Enter accepted the completion row instead of opening the picker: {:?}",
        session.screen
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Reasoning", timeout),
        "{:?}",
        session.screen
    );

    assert!(
        server.requests().is_empty(),
        "a command-only session reached the provider"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chatgpt_sign_in_masks_paste_and_cancel_does_not_start_a_turn() {
    let server = FakeServer::start(vec![]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start_command(fixture.command_without_key());
    assert!(session.wait_for("not connected; run /login", Duration::from_secs(20)));

    session.send(b"/login chatgpt\r");
    assert!(session.wait_for("auth.openai.com", Duration::from_secs(20)));
    let open_deadline = Instant::now() + Duration::from_secs(10);
    while fixture.browser_open_count() < 1 {
        assert!(
            Instant::now() < open_deadline,
            "the ready sign-in link was not auto-opened: {:?}",
            session.screen
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        fixture.browser_open_count(),
        1,
        "the ready sign-in link was auto-opened more than once"
    );
    // Finish rendering the link frame before input resumes, so a late chunk
    // cannot repaint the modal after Esc has closed it.
    session.drain();
    assert!(session.visible.contains("auth.openai.com"));
    let callback = "http://127.0.0.1:1455/auth/callback?code=private-callback";
    session.send(format!("\x1b[200~{callback}\x1b[201~\r").as_bytes());
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("ctrl+o open browser", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("ChatGPT sign-in was cancelled"),
        "typed cancellation must not become a transcript warning: {:?}",
        session.screen
    );

    session.send(b"/logout chatgpt\r");
    assert!(session.wait_for("Signed out locally.", Duration::from_secs(20)));
    let (success, screen) = session.quit();
    assert!(success);
    assert_eq!(
        fixture.browser_open_count(),
        1,
        "cancelling or quitting must not open another browser"
    );
    assert!(!screen.contains("private-callback"));
    assert!(server.requests().is_empty());
    let file = fixture.home.path().join("state/dx/auth.json");
    let document: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert!(
        document["chatgpt"]["host_id"]
            .as_str()
            .unwrap()
            .starts_with("urn:uuid:")
    );
    assert!(document["chatgpt"]["grant"].is_null());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_login_saves_a_masked_key_for_every_api_key_route() {
    use std::os::unix::fs::PermissionsExt;

    for (provider, label) in [
        ("openrouter", "OpenRouter"),
        ("opencode-go", "OpenCode Go"),
        ("litellm", "LiteLLM"),
    ] {
        let server = FakeServer::start(vec![]).await;
        let fixture = TuiFixture::new(&server);
        let auth = fixture.home.path().join("state/dx/auth.json");

        let other_slot = if provider == "openrouter" {
            "opencode_go"
        } else {
            "openrouter"
        };

        std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
        std::fs::write(
            &auth,
            format!("{{\n  \"version\": 1,\n  \"{other_slot}\": {{ \"api_key\": \"other-route-key\" }}\n}}\n"),
        )
        .unwrap();

        let key = format!("fake-{provider}-key");
        let mut command = fixture.command_without_key();
        command.arg("login");
        command.arg(provider);

        let mut session = Session::start_command(command);

        if provider == "litellm" {
            // The URL prompt comes first; a blank answer keeps the effective
            // URL (the fixture's LITELLM_BASE_URL) and stores nothing new.
            assert!(
                session.wait_for("LiteLLM URL [", Duration::from_secs(20)),
                "{}",
                session.text()
            );
            assert!(
                session.wait_for(&server.litellm_base_url(), Duration::from_secs(20)),
                "{}",
                session.text()
            );
            session.send(b"\r");
        }

        let prompt = format!("API key for {label} (hidden):");

        assert!(
            session.wait_for(&prompt, Duration::from_secs(20)),
            "{}",
            session.text()
        );

        session.send(format!("{key}\r").as_bytes());

        let status = session
            .wait_for_exit(Duration::from_secs(20))
            .expect("the login command exits");
        session.drain();

        assert!(status.success(), "{}", session.text());
        assert!(
            !session.screen.contains(&key),
            "the key never reaches the terminal: {}",
            session.screen
        );

        let document = std::fs::read_to_string(&auth).expect("credentials file");

        assert!(document.contains(&key), "{document}");
        assert!(
            document.contains("other-route-key"),
            "saving one route's key leaves the others: {document}"
        );
        if provider == "litellm" {
            assert!(
                !document.contains("base_url"),
                "a blank URL answer stores no URL: {document}"
            );
        }
        assert_eq!(
            std::fs::metadata(&auth)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "auth.json stays owner-only"
        );
        assert!(
            session
                .screen
                .contains(&format!("Saved the {label} API key")),
            "{}",
            session.screen
        );
        if provider == "litellm" {
            assert!(
                session.screen.contains(&server.litellm_base_url()),
                "the confirmation never named the effective endpoint: {}",
                session.screen
            );
        }
        assert!(server.requests().is_empty(), "login contacts no provider");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_login_and_logout_litellm_prompt_for_the_url_then_the_masked_key() {
    use serde_json::json;

    let server = FakeServer::start(vec![]).await;
    let fixture = TuiFixture::new(&server);
    let auth = fixture.home.path().join("state/dx/auth.json");
    let mut session = Session::start_command(fixture.command_without_key());

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    session.send(b"/login litellm\r");
    assert!(
        session.wait_for("Gateway URL", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(session.screen.contains("LiteLLM"), "{:?}", session.screen);

    // An invalid URL is refused in place and does not advance to the key.
    session.send(b"user:pass@bad url\r");
    assert!(
        session.wait_for("Gateway URL", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("invalid LiteLLM URL", Duration::from_secs(20)),
        "the prompt did not show the validation error: {:?}",
        session.screen
    );
    session.send(&[0x7f; "user:pass@bad url".len()]);
    session.send(b"gateway.example:4000/\r");

    assert!(
        session.wait_for("API key", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"litellm-tui-secret\r");
    assert!(
        session.wait_for_gone("Gateway URL", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(!session.screen.contains("litellm-tui-secret"));

    // Wait for the save to land, since the modal closes before the write.
    let deadline = Instant::now() + Duration::from_secs(10);
    let document = loop {
        if let Ok(text) = std::fs::read_to_string(&auth)
            && text.contains("litellm-tui-secret")
        {
            break text;
        }
        assert!(Instant::now() < deadline, "the key was not saved");
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let parsed: serde_json::Value = serde_json::from_str(&document).unwrap();
    assert_eq!(parsed["litellm"]["api_key"], json!("litellm-tui-secret"));
    assert_eq!(
        parsed["litellm"]["base_url"],
        json!("http://gateway.example:4000/v1")
    );

    // Logout removes the saved key and URL together. Wait for the file since
    // the command is asynchronous and an earlier catalog warning already
    // contains the "not connected" wording.
    session.send(b"/logout litellm\r");
    wait_for_litellm_logout(&mut session, &auth);
    let (success, screen) = session.quit();
    assert!(success);
    assert!(!screen.contains("litellm-tui-secret"));
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_login_opencode_go_rejects_a_multiline_pasted_key_without_saving_it() {
    let server = FakeServer::start(vec![]).await;
    let fixture = TuiFixture::new(&server);
    let auth = fixture.home.path().join("state/dx/auth.json");
    let prior = r#"{"version":1,"opencode_go":{"api_key":"existing-go-key"}}"#;

    std::fs::create_dir_all(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, prior).unwrap();

    let mut command = fixture.command_without_key();
    command.arg("login");
    command.arg("opencode-go");

    let mut session = Session::start_command(command);
    let enable = "\u{1b}[?2004h";
    let disable = "\u{1b}[?2004l";

    assert!(
        session.wait_for_raw(enable, Duration::from_secs(20)),
        "bracketed paste was not requested: {:?}",
        session.screen
    );
    let prompt = "API key for OpenCode Go (hidden):";
    assert!(
        session.wait_for(prompt, Duration::from_secs(20)),
        "{}",
        session.text()
    );
    assert!(
        session.screen.find(enable) < session.screen.find(prompt),
        "bracketed paste was not enabled before the prompt: {:?}",
        session.screen
    );

    // A bracketed paste can carry a newline. The dashboard refuses that at
    // entry, and the command line must reach the same verdict before saving.
    session.send(b"\x1b[200~fake-go\nkey\x1b[201~\r");

    let status = session
        .wait_for_exit(Duration::from_secs(20))
        .expect("the login command exits");
    session.drain();

    assert!(!status.success(), "{}", session.text());
    assert!(
        session
            .screen
            .contains("Enter a non-empty API key on one line"),
        "{}",
        session.screen
    );
    assert!(!session.screen.contains("fake-go"));
    assert!(
        session.screen.contains(disable)
            && session.screen.find(enable) < session.screen.rfind(disable),
        "bracketed paste was not restored on exit: {:?}",
        session.screen
    );
    assert_eq!(
        std::fs::read_to_string(&auth).unwrap(),
        prior,
        "a rejected pasted key leaves the saved credential alone"
    );
    assert!(server.requests().is_empty(), "login contacts no provider");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chatgpt_login_is_rejected_while_a_turn_is_running() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("done")).with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first\r");
    wait_for_requests(&server, 1).await;

    assert!(
        !server.requests().is_empty(),
        "the turn never reached the provider"
    );

    session.send(b"/login chatgpt\r");
    assert!(
        session.wait_for(
            "ChatGPT sign-in requires an idle session",
            Duration::from_secs(20)
        ),
        "{:?}",
        session.screen
    );
    // A refused command restores the typed draft for correction; dismiss the
    // completion popup and clear it so Ctrl-D can leave cleanly later.
    session.send(b"\x1b");
    session.send(b"\x15");
    assert!(
        session.wait_for_gone("/login chatgpt", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    gate.notify_one();

    assert!(
        session.wait_for("done", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "{screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_saved_legacy_key_still_connects_and_can_be_removed() {
    let server = FakeServer::start(vec![]).await;
    let fixture = TuiFixture::new(&server);
    let path = fixture.home.path().join("state/dx/auth.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        r#"{"version":1,"litellm":{"api_key":"saved-gateway-key"}}"#,
    )
    .unwrap();
    let mut session = Session::start_command(fixture.command_without_key());
    wait_for_models_requests(&server, 1).await;
    assert!(
        session.wait_for_input_ready(Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert_eq!(
        server.models_authorizations().last(),
        Some(&Some("Bearer saved-gateway-key".into()))
    );
    session.send(b"/logout litellm\r");
    // Wait for the file to lose the slot while draining the pty so the UI
    // thread is never blocked writing frames.
    wait_for_litellm_logout(&mut session, &path);
    let (success, screen) = session.quit();
    assert!(success);
    assert!(!screen.contains("saved-gateway-key"));
}

/// Wait until `/logout litellm` removes the saved slot, draining terminal
/// output meanwhile so the interface never blocks on the pty.
fn wait_for_litellm_logout(session: &mut Session, auth: &std::path::Path) {
    let deadline = Instant::now() + Duration::from_secs(10);

    loop {
        if let Ok(bytes) = std::fs::read(auth)
            && let Ok(document) = serde_json::from_slice::<serde_json::Value>(&bytes)
            && document.get("litellm").is_none()
        {
            return;
        }
        assert!(Instant::now() < deadline, "logout kept the saved slot");
        match session.receiver.recv_timeout(Duration::from_millis(25)) {
            Ok(chunk) => session.feed(&chunk),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    panic!("logout kept the saved slot");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logout_with_an_environment_key_keeps_the_session_connected() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let server = FakeServer::start(vec![Reply::body(text_stream("still connected"))]).await;
    // A client may open a connection and drop it before sending a request.
    // Wait for the fixture to close that connection before starting dx.
    let address = server.base_url();
    let mut unused = tokio::net::TcpStream::connect(address.strip_prefix("http://").unwrap())
        .await
        .unwrap();
    unused.shutdown().await.unwrap();
    let mut byte = [0];
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), unused.read(&mut byte))
            .await
            .expect("the server closed the unused connection")
            .unwrap(),
        0,
        "an empty connection must not consume a scripted response"
    );
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/logout litellm\r");

    assert!(
        session.wait_for(
            "LITELLM_API_KEY is set, so the session stays connected",
            Duration::from_secs(20)
        ),
        "{:?}",
        session.screen
    );

    session.send(b"hello\r");

    assert!(
        session.wait_for("still connected", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "{screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn markdown_responses_render_headings_lists_and_code() {
    let answer = "# Heading\n\n- one\n- two\n\n```rust\nfn main() { let x = 1; }\n```\n";
    let server = FakeServer::start(vec![Reply::body(text_stream(answer))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"render markdown\r");

    assert!(
        session.wait_for("Heading", Duration::from_secs(20)),
        "the markdown heading never rendered: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("# Heading"),
        "the raw heading syntax was shown: {:?}",
        session.screen
    );
    assert!(
        session.text().contains('•')
            && session.text().contains("one")
            && session.text().contains("two"),
        "the markdown list never rendered: {:?}",
        session.screen
    );
    assert!(
        session.text().contains("fn main()"),
        "the code block never rendered: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("```"),
        "the raw fence syntax was shown: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

fn init_git_repo(dir: &std::path::Path) {
    let run = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "commit.gpgsign=false", "-c", "tag.gpgsign=false"])
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "dx")
            .env("GIT_AUTHOR_EMAIL", "dx@dx.invalid")
            .env("GIT_COMMITTER_NAME", "dx")
            .env("GIT_COMMITTER_EMAIL", "dx@dx.invalid")
            .status()
            .expect("run git");

        assert!(status.success(), "git {args:?} failed");
    };

    run(&["init", "--quiet"]);
    run(&["add", "."]);
    run(&["commit", "--quiet", "-m", "initial"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_footer_shows_the_git_branch_of_the_launch_directory() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::new(&server);

    init_git_repo(fixture.project.path());

    let status = std::process::Command::new("git")
        .args(["-C", fixture.project.path().to_str().expect("path")])
        .args(["checkout", "--quiet", "-b", "pi-branch"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .status()
        .expect("run git");

    assert!(status.success());

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for("(pi-branch)", Duration::from_secs(20)),
        "the footer never showed the branch: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "dx did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reasoning_picker_opens_from_the_command_and_alt_e() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"/reasoning\r");

    assert!(
        session.wait_for_visible("Reasoning", Duration::from_secs(20)),
        "the reasoning picker never opened: {:?}",
        session.screen
    );

    session.send(b"\x1b");

    assert!(
        session.wait_for_gone("Reasoning", Duration::from_secs(20)),
        "the picker did not close: {:?}",
        session.screen
    );

    // Alt-E opens the picker; ctrl-e is end-of-line in the composer now.
    session.send(b"\x1be");

    assert!(
        session.wait_for_visible("Reasoning", Duration::from_secs(20)),
        "alt+e did not open the reasoning picker: {:?}",
        session.screen
    );

    session.send(b"\x1b[B");
    session.send(b"\r");

    wait_for_journal(&fixture, "\"reasoning_effort\":\"off\"").await;

    assert!(
        session.wait_for(" · off", Duration::from_secs(20)),
        "the footer did not show the effort: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_tool_card_appears_at_dispatch_and_streams_its_output() {
    let gate_dir = tempfile::TempDir::new().expect("gate dir");
    let gate = gate_dir.path().join("release");
    let command = format!(
        "printf 'streamed-%s\\n' 'line'; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'done\\n'",
        gate.display()
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": command }),
        )),
        Reply::body(text_stream("after the tool")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"\x0f");
    session.send(b"run it\r");

    assert!(
        session.wait_for("printf 'streamed-%s", Duration::from_secs(20)),
        "the tool card header never appeared: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("streamed-line", Duration::from_secs(20)),
        "the expanded running card did not stream its distinct output: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("[exit code 0"),
        "the card was drawn as a finished result while the command was running: {:?}",
        session.screen
    );

    std::fs::write(&gate, "go").expect("release the command");

    assert!(
        session.wait_for("after the tool", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_bash_card_streams_output_before_the_process_exits() {
    let gate_dir = tempfile::TempDir::new().expect("gate dir");
    let gate = gate_dir.path().join("release");
    let command = format!(
        "printf 'bg-live'\\n'; while [ ! -e '{}' ]; do sleep 0.02; done; printf 'bg-done\\n'",
        gate.display()
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": command, "background": true }),
        )),
        Reply::body(text_stream("process started")),
        Reply::body(text_stream("process finished")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"\x0f");
    session.send(b"run it\r");

    assert!(
        session.wait_for("printf '", Duration::from_secs(20)),
        "the background card header never appeared: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("bg-live", Duration::from_secs(20)),
        "the background card did not stream before exit: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("process started", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    std::fs::write(&gate, "go").expect("release the process");

    assert!(
        session.wait_for("process finished", Duration::from_secs(20)),
        "the exit notice did not wake the agent: {:?}",
        session.screen
    );
    assert!(
        session.text().contains("bg-done"),
        "the committed card lost the tail: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);

    let journal = session_journal(&fixture);

    assert!(
        !journal.contains("process_progress"),
        "display-only progress was journaled: {journal}"
    );
}

/// While a background process keeps writing, its progress stays in memory: it
/// does not rewrite state files, grow the journal, or reach the exit notice
/// beyond its bounded tail. A natural exit appends exactly one notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn periodic_background_output_never_rewrites_state_and_adds_one_bounded_notice() {
    let gate_dir = TempDir::new().expect("gate dir");
    let gate = gate_dir.path().join("release");
    let ticks = gate_dir.path().join("ticks");
    let padding = "x".repeat(120);
    let command = format!(
        "i=0; while [ ! -e '{gate}' ]; do i=$((i+1)); printf '%s%04d %s\\n' 'bg-''tick-' \"$i\" \
         '{padding}'; printf '%s\\n' \"$i\" >> '{ticks}'; sleep 0.02; done; printf '%s\\n' \
         'bg-''final'",
        gate = gate.display(),
        padding = padding,
        ticks = ticks.display(),
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bg",
            "bash",
            &serde_json::json!({ "command": command, "background": true }),
        )),
        Reply::body(text_stream("PROCESS-STARTED")),
        Reply::body(text_stream("PROCESS-DONE-SEEN")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"\x0f");
    session.send(b"start the periodic writer\r");

    assert!(
        session.wait_for("PROCESS-STARTED", Duration::from_secs(20)),
        "the first turn never finished: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("bg-tick-", Duration::from_secs(20)),
        "the background output never streamed: {:?}",
        session.screen
    );

    wait_for_ticks(&ticks, 5).await;

    let state_root = fixture.home.path().join("state");
    let baseline_state = settled_state_snapshot(&state_root).await;
    let baseline_journal = session_journal(&fixture);

    assert!(
        !baseline_journal.is_empty(),
        "the session was never written"
    );
    assert!(
        !baseline_journal.contains("bg-tick-"),
        "background progress reached the journal: {baseline_journal}"
    );
    assert!(
        !baseline_journal.contains("process_progress"),
        "display-only progress was journaled: {baseline_journal}"
    );

    // Watch the process write several more ticks across more than one progress
    // flush interval while the state directory must stay byte-for-byte equal.
    let started = latest_tick(&ticks);
    let deadline = Instant::now() + Duration::from_secs(20);

    while latest_tick(&ticks) < started + 20 {
        assert_eq!(
            state_snapshot(&state_root),
            baseline_state,
            "background progress changed state files"
        );
        assert!(
            Instant::now() < deadline,
            "the background shell stopped ticking at {}: waiting for {}",
            latest_tick(&ticks),
            started + 20
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(
        session_journal(&fixture),
        baseline_journal,
        "a running background process appended to the journal"
    );

    std::fs::write(&gate, "go").expect("release the gate");

    assert!(
        session.wait_for("PROCESS-DONE-SEEN", Duration::from_secs(20)),
        "the exit notice never woke the agent: {:?}",
        session.screen
    );
    wait_for_journal(&fixture, "<process_notice").await;

    let journal_after = session_journal(&fixture);

    assert!(
        journal_after.starts_with(&baseline_journal),
        "the journal was rewritten instead of appended"
    );

    let appended = &journal_after[baseline_journal.len()..];
    let mut notice_text = None;

    for line in appended.lines() {
        if line.contains("<process_notice") {
            assert!(notice_text.is_none(), "more than one notice was appended");

            let record: serde_json::Value =
                serde_json::from_str(line).expect("a valid journal record");
            let text = record["message"]["content"]
                .as_array()
                .and_then(|content| content.iter().find_map(|item| item["text"].as_str()))
                .expect("the notice text");
            notice_text = Some(text.to_owned());
        } else {
            assert!(
                !line.contains("bg-tick-"),
                "progress reached a non-notice record: {line}"
            );
            assert!(
                !line.contains("process_progress"),
                "display-only progress was journaled: {line}"
            );
        }
    }

    let text = notice_text.expect("one process notice was appended");
    let row = match dx_core::notice::parse_notice(&text) {
        Some(dx_core::notice::NoticeRow::Process(row)) => row,
        other => panic!("expected a process notice, got {other:?}: {text}"),
    };

    assert_eq!(row.process_id, "process-1");
    assert_eq!(row.state, "exited");
    assert_eq!(row.exit_code, Some(0));
    assert!(
        row.total_bytes > dx_core::notice::PROCESS_NOTICE_TAIL as u64,
        "the notice was not over the tail limit: {} bytes",
        row.total_bytes
    );
    assert!(
        row.output_tail.len() <= dx_core::notice::PROCESS_NOTICE_TAIL,
        "the notice tail exceeded its bound: {} bytes",
        row.output_tail.len()
    );
    assert!(
        row.output_tail.contains("bg-final"),
        "the notice tail lost the final output: {}",
        row.output_tail
    );
    assert!(
        !row.output_tail.contains("bg-tick-0001"),
        "the notice carried more than its bounded tail: {}",
        row.output_tail
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_background_card_stays_before_later_tool_output() {
    let gate_dir = tempfile::TempDir::new().expect("gate dir");
    let gate = gate_dir.path().join("release");
    let command = format!(
        "printf 'BG-OUTPUT\\n'; while [ ! -e '{}' ]; do sleep 0.02; done",
        gate.display()
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": command, "background": true }),
        )),
        Reply::body(tool_stream(
            "call-2",
            "read_file",
            &serde_json::json!({ "path": "order-marker.txt" }),
        )),
        Reply::body(text_stream("ORDER-FINAL")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    std::fs::write(
        fixture.project.path().join("order-marker.txt"),
        "ORDER-MARKER-CONTENT\n",
    )
    .expect("write marker");

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"\x0f");
    session.send(b"run both\r");

    assert!(
        session.wait_for("BG-OUTPUT", Duration::from_secs(20)),
        "the background card never streamed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("ORDER-MARKER-CONTENT", Duration::from_secs(20)),
        "the foreground result never arrived: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("ORDER-FINAL", Duration::from_secs(20)),
        "the turn never finished: {:?}",
        session.screen
    );

    // Wait for the final frame to paint before comparing row order.
    assert!(
        session.wait_for_visible("ORDER-FINAL", Duration::from_secs(20)),
        "the final answer never reached the visible frame: {:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    let background = session
        .row_of("printf '")
        .expect("the live background card");
    let foreground = session.row_of("Read").expect("the foreground card");
    let answer = session.row_of("ORDER-FINAL").expect("the final answer");

    assert!(
        background < foreground,
        "the background card moved below the later tool: {:?}",
        session.screen
    );
    assert!(
        foreground < answer,
        "the tool card moved below the answer: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn process_reports_list_view_and_kill_a_background_command() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": "printf 'PROC-%s' OUT; sleep 30", "background": true }),
        )),
        Reply::body(text_stream("process started")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"start it in the background\r");

    assert!(
        session.wait_for("process started", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    session.send(b"/process\r");

    assert!(
        session.wait_for_visible("Processes", Duration::from_secs(20)),
        "the process drawer never opened: {:?}",
        session.text()
    );
    assert!(
        !session.text().contains("process-1"),
        "the process drawer exposed its internal id: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("sleep 30", Duration::from_secs(20)),
        "the process drawer did not show the command: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("running", Duration::from_secs(20)),
        "the process row did not show its state: {:?}",
        session.text()
    );

    session.send(b"\r");

    assert!(
        session.wait_for_visible("PROC-OUT", Duration::from_secs(20)),
        "the collected process output was not shown: {:?}",
        session.text()
    );
    assert!(
        !session.text().contains("process-1 output:"),
        "the old transcript report came back: {:?}",
        session.text()
    );

    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("PROC-OUT", Duration::from_secs(20)),
        "Esc did not return from process details to the list: {:?}",
        session.text()
    );
    session.send(b"s");
    assert!(
        session.wait_for_visible(
            "Stop printf 'PROC-%s' OUT; sleep 30?",
            Duration::from_secs(20)
        ),
        "s did not ask to confirm the stop: {:?}",
        session.text()
    );
    session.send(b"\r");

    assert!(
        session.wait_for("30 stopped", Duration::from_secs(20)),
        "the stop was never reported: {:?}",
        session.screen
    );

    let status_deadline = Instant::now() + Duration::from_secs(20);
    let terminal_state = loop {
        let text = session.text().to_owned();

        if let Some(word) = ["exited", "signalled", "failed"].into_iter().find(|word| {
            text.lines()
                .any(|line| line.contains("sleep 30") && line.contains(word))
        }) {
            break word;
        }

        assert!(
            Instant::now() < status_deadline,
            "the stopped process row never showed a terminal state: {text:?}"
        );

        if let Ok(chunk) = session.receiver.recv_timeout(Duration::from_millis(100)) {
            session.feed(&chunk);
        }
    };
    assert!(
        matches!(terminal_state, "exited" | "signalled" | "failed"),
        "{terminal_state}"
    );

    // The output stays accessible after the process exits.
    session.send(b"\r");
    assert!(
        session.wait_for_visible("PROC-OUT", Duration::from_secs(20)),
        "the stopped process lost its output: {:?}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("PROC-OUT", Duration::from_secs(20)),
        "Esc did not close the process details: {:?}",
        session.text()
    );
    tokio::time::sleep(Duration::from_millis(80)).await;
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Processes", Duration::from_secs(20)),
        "Esc did not close the process drawer: {:?}",
        session.text()
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_three_question_request_can_go_back_and_change_an_answer() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-ask",
            "ask_user_question",
            &serde_json::json!({
                "questions": [
                    {
                        "header": "Scope",
                        "question": "How wide?",
                        "options": [
                            { "label": "Option One" },
                            { "label": "Option Two" }
                        ]
                    },
                    {
                        "header": "Tests",
                        "question": "Which suite?",
                        "options": [
                            { "label": "Fast" },
                            { "label": "Full" }
                        ]
                    },
                    {
                        "header": "Style",
                        "question": "How tidy?",
                        "options": [
                            { "label": "Minimal" },
                            { "label": "Thorough" }
                        ]
                    }
                ]
            }),
        )),
        Reply::body(text_stream("QUESTION-COMPLETE")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"ask me\r");

    assert!(
        session.wait_for("[Scope] Tests Style Review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // Answer the first question, go back, change it, then answer the rest.
    session.send(b"1");
    assert!(
        session.wait_for("Scope [Tests] Style Review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"\x1b[D");
    assert!(
        session.wait_for("[Scope] Tests Style Review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"2");
    assert!(
        session.wait_for("Scope [Tests] Style Review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"1");
    assert!(
        session.wait_for("Scope Tests [Style] Review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"2");
    assert!(
        session.wait_for("Scope Tests Style [Review]", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"\r");

    assert!(
        session.wait_for("QUESTION-COMPLETE", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    wait_for_journal(&fixture, "Option Two").await;

    let journal = session_journal(&fixture);

    assert!(journal.contains("Scope: Option Two"), "{journal}");
    assert!(!journal.contains("Scope: Option One"), "{journal}");
    assert!(journal.contains("Tests: Fast"), "{journal}");
    assert!(journal.contains("Style: Thorough"), "{journal}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_turn_rings_the_terminal_bell() {
    let server = FakeServer::start(vec![Reply::body(text_stream("BELL-MARKER"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"make a sound\r");

    assert!(
        session.wait_for("BELL-MARKER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_raw("\u{7}", Duration::from_secs(20)),
        "the turn finish did not ring the bell: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_turn_notifies_once_with_a_brief_label() {
    let server = FakeServer::start(vec![Reply::body(text_stream("NOTIFY-MARKER"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"say something\r");

    assert!(
        session.wait_for("NOTIFY-MARKER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // The desktop message is raised from a detached thread, so the log appears
    // shortly after the turn finished rather than with the reply.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut notifications = fixture.notifications();

    while notifications.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;

        notifications = fixture.notifications();
    }

    // Let a second message, if there were one, land before asserting.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let notifications = fixture.notifications();
    let (success, _screen) = session.quit();

    assert!(success);
    assert_eq!(
        notifications,
        vec!["dx\tTurn finished".to_owned()],
        "a finished turn must raise exactly one brief desktop message"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implementing_here_switches_mode_and_runs_the_plan() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-plan",
            "present_plan",
            &serde_json::json!({ "plan": "# PLAN-HERE-91" }),
        )),
        Reply::body(text_stream("PLAN-IMPLEMENTED-CONTENT")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    assert!(session.wait_for("coding → plan", Duration::from_secs(20)));
    session.send(b"present the plan\r");

    assert!(
        session.wait_for("Plan ready", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_raw("\u{7}", Duration::from_secs(20)),
        "the plan hand-off did not ring the bell: {:?}",
        session.screen
    );

    session.send(b"1");

    assert!(
        session.wait_for("PLAN-IMPLEMENTED-CONTENT", Duration::from_secs(20)),
        "the plan was not implemented: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("plan → coding", Duration::from_secs(20)),
        "the mode switch was not announced: {:?}",
        session.screen
    );
    assert!(
        session_journal(&fixture).contains("Implement the plan you presented."),
        "{}",
        session_journal(&fixture)
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn implementing_in_a_new_session_seeds_the_first_message() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-plan",
            "present_plan",
            &serde_json::json!({ "plan": "# PLAN-SEED-52" }),
        )),
        Reply::body(text_stream("PLAN-NEW-SESSION-REPLY")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    assert!(session.wait_for("coding → plan", Duration::from_secs(20)));
    session.send(b"present the plan\r");

    assert!(
        session.wait_for("Plan ready", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    session.send(b"2");

    assert!(
        session.wait_for("Approved plan:", Duration::from_secs(20)),
        "the seed never reached the transcript: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("PLAN-NEW-SESSION-REPLY", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);

    let dirs = session_dirs(&fixture);

    assert_eq!(
        dirs.len(),
        2,
        "expected the old and the new session: {dirs:?}"
    );

    let seeded = dirs
        .iter()
        .filter_map(|dir| std::fs::read_to_string(dir.join("journal.jsonl")).ok())
        .find(|journal| journal.contains("Approved plan:"))
        .expect("a seeded journal");

    assert!(seeded.contains("# PLAN-SEED-52"), "{seeded}");
    assert!(seeded.contains("Implement it now."), "{seeded}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn confirming_the_plan_hand_off_with_enter_seeds_the_plan() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-plan",
            "present_plan",
            &serde_json::json!({ "plan": "# PLAN-SEED-53" }),
        )),
        Reply::body(text_stream("PLAN-ENTER-SESSION-REPLY")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/plan\r");

    assert!(session.wait_for("coding → plan", Duration::from_secs(20)));
    session.send(b"present the plan\r");

    assert!(
        session.wait_for("Plan ready", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // Down highlights "implement in a new session"; Enter confirms it.
    session.send(b"\x1b[B\r");

    assert!(
        session.wait_for("Approved plan:", Duration::from_secs(20)),
        "the seed never reached the transcript: {:?}",
        session.screen
    );
    assert!(
        session.wait_for("PLAN-ENTER-SESSION-REPLY", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);

    let dirs = session_dirs(&fixture);

    assert_eq!(
        dirs.len(),
        2,
        "expected the old and the new session: {dirs:?}"
    );

    let seeded = dirs
        .iter()
        .filter_map(|dir| std::fs::read_to_string(dir.join("journal.jsonl")).ok())
        .find(|journal| journal.contains("Approved plan:"))
        .expect("a seeded journal");

    assert!(
        seeded.contains("# PLAN-SEED-53"),
        "the confirmed plan was not seeded: {seeded}"
    );
    assert!(seeded.contains("Implement it now."), "{seeded}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_exit_wakes_an_idle_agent() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bg",
            "bash",
            &serde_json::json!({
                "command": "sleep 0.2; printf BG-DONE",
                "background": true
            }),
        )),
        Reply::body(text_stream("PROCESS-NOTICE-SEEN")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"start the watcher\r");

    assert!(
        session.wait_for("PROCESS-NOTICE-SEEN", Duration::from_secs(20)),
        "the process exit never woke the agent: {:?}",
        session.screen
    );

    wait_for_journal(&fixture, "<process_notice").await;

    let journal = session_journal(&fixture);

    assert!(journal.contains("<process_notice"), "{journal}");
    assert!(journal.contains("BG-DONE"), "{journal}");
    assert!(journal.contains("process_output"), "{journal}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_exit_read_through_process_wait_does_not_wake_the_agent() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bg",
            "bash",
            &serde_json::json!({
                "command": "sleep 0.2; printf WAIT-OUTPUT",
                "background": true
            }),
        )),
        Reply::body(tool_stream(
            "call-wait",
            "process_wait",
            &serde_json::json!({ "process_id": "process-1", "timeout_s": 20 }),
        )),
        Reply::body(text_stream("READ-THE-EXIT")),
        // Only a wake turn could consume this reply, and it must never come.
        Reply::body(text_stream("WAKE-MARKER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"start the watcher and wait for it\r");

    assert!(
        session.wait_for("READ-THE-EXIT", Duration::from_secs(30)),
        "process_wait never reported the exit: {:?}",
        session.screen
    );
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert!(
        !session.text().contains("WAKE-MARKER"),
        "the claimed exit started a wake turn: {:?}",
        session.screen
    );
    assert_eq!(
        server.requests().len(),
        3,
        "the claimed exit cost another request"
    );
    assert!(
        !session_journal(&fixture).contains("<process_notice"),
        "the claimed exit was announced again: {}",
        session_journal(&fixture)
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn notify_on_exit_false_waits_for_the_next_prompt() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bg",
            "bash",
            &serde_json::json!({
                "command": "sleep 0.2; printf BG-DONE",
                "background": true
            }),
        )),
        Reply::body(text_stream("PROCESS-STARTED")),
        Reply::body(text_stream("AFTER-PROMPT-SEEN")),
    ])
    .await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n[shell]\nnotify_on_exit = false\n",
    );
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"start the watcher\r");

    assert!(
        session.wait_for("PROCESS-STARTED", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    tokio::time::sleep(Duration::from_secs(1)).await;

    assert_eq!(
        server.requests().len(),
        2,
        "the exit started a turn although notify_on_exit was off"
    );
    assert!(
        !session.text().contains("AFTER-PROMPT-SEEN"),
        "the exit started a turn although notify_on_exit was off: {:?}",
        session.screen
    );

    session.send(b"check the process\r");

    assert!(
        session.wait_for("AFTER-PROMPT-SEEN", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // The wake check above proves the exit waited; the notice arriving in this
    // turn means `submit_prompt` delivered it with the prompt.
    wait_for_journal(&fixture, "<process_notice").await;

    assert!(
        session_journal(&fixture).contains("<process_notice"),
        "the queued notice was not delivered with the prompt: {}",
        session_journal(&fixture)
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_process_from_the_previous_session_neither_notifies_nor_wakes_the_new_one() {
    let gate_dir = TempDir::new().expect("gate dir");
    let gate = gate_dir.path().join("gate");
    // The process cannot exit before the test opens the gate, which happens only
    // after `/new` has switched sessions. The marker is assembled at run time so
    // the command echoed on its card never matches it.
    let finished = gate_dir.path().join("finished");
    let command = format!(
        "while [ ! -e '{}' ]; do sleep 0.05; done; printf 'OLD-%s' SESSION-EXIT; echo $$ > '{}'",
        gate.display(),
        finished.display()
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bg",
            "bash",
            &serde_json::json!({ "command": command, "background": true }),
        )),
        Reply::body(text_stream("PROCESS-STARTED")),
        Reply::body(text_stream("NEW-SESSION-REPLY")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"start the watcher\r");

    assert!(
        session.wait_for("PROCESS-STARTED", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    session.send(b"/new\r");

    // The driver bumps the process generation before it replaces the
    // transcript, so a cleared transcript means the switch is complete.
    let deadline = Instant::now() + Duration::from_secs(20);

    while session.text().contains("PROCESS-STARTED") && Instant::now() < deadline {
        session.drain();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(
        !session.text().contains("PROCESS-STARTED"),
        "/new never replaced the transcript: {:?}",
        session.screen
    );

    std::fs::write(&gate, "").expect("open the gate");

    // The drawer is session-scoped. Wait for the old shell to pass the gate
    // and be reaped without consuming its notice through process_wait.
    let pid = wait_for_file_contains(&finished, "\n").await;
    let process = std::path::Path::new("/proc").join(pid.trim());
    let deadline = Instant::now() + Duration::from_secs(20);

    while process.try_exists().expect("check old shell pid") {
        assert!(Instant::now() < deadline, "old process {pid} never exited");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    session.send(b"/process\r");
    assert!(
        session.wait_for_visible("No processes", Duration::from_secs(5)),
        "the previous session's process is visible: {}",
        session.text()
    );
    session.send(b"\x1b");
    let _ = session.wait_for_gone("Processes", Duration::from_secs(2));

    session.send(b"hello again\r");

    assert!(
        session.wait_for("NEW-SESSION-REPLY", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // A stale notice can only reach the model through a wake turn, which would
    // run before this prompt and take its reply, or with the prompt itself.
    // Either way it lands in a request after the old session's two.
    let requests = server.requests();

    assert_eq!(requests.len(), 3, "the old session's exit started a turn");

    for request in &requests[2..] {
        let context = request.body["messages"].to_string();

        assert!(
            !context.contains("process_notice") && !context.contains("OLD-SESSION-EXIT"),
            "the old session's exit reached the new conversation: {context}"
        );
    }

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_process_produces_no_notice() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-bg",
            "bash",
            &serde_json::json!({
                "command": "sleep 30",
                "background": true
            }),
        )),
        Reply::body(text_stream("process started")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"start the watcher\r");

    assert!(
        session.wait_for("process started", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    session.send(b"/process\r");
    assert!(
        session.wait_for_visible("Processes", Duration::from_secs(20)),
        "the process drawer never opened: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("sleep 30", Duration::from_secs(20)),
        "the process row was missing: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("running", Duration::from_secs(20)),
        "the process row was not running: {:?}",
        session.text()
    );
    session.send(b"s");
    assert!(
        session.wait_for_visible("Stop sleep 30?", Duration::from_secs(20)),
        "the stop confirmation was missing: {:?}",
        session.text()
    );
    session.send(b"\r");

    assert!(
        session.wait_for("30 stopped", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // A terminal process row is the positive state transition proving the
    // stopped exit was handled before asserting it left no notice or wake.
    let status_deadline = Instant::now() + Duration::from_secs(20);
    let terminal_state = loop {
        let text = session.text().to_owned();

        if let Some(word) = ["exited", "signalled", "failed"].into_iter().find(|word| {
            text.lines()
                .any(|line| line.contains("sleep 30") && line.contains(word))
        }) {
            break word;
        }

        assert!(
            Instant::now() < status_deadline,
            "the stopped process row never showed a terminal state: {text:?}"
        );

        if let Ok(chunk) = session.receiver.recv_timeout(Duration::from_millis(100)) {
            session.feed(&chunk);
        }
    };
    assert!(
        matches!(terminal_state, "exited" | "signalled" | "failed"),
        "{terminal_state}"
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    assert!(
        !session_journal(&fixture).contains("<process_notice"),
        "{}",
        session_journal(&fixture)
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 2, "a stopped process started a turn");

    session.send(b"\x1b");
    let _ = session.wait_for_gone("Processes", Duration::from_secs(2));
    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dragging_over_the_transcript_copies_the_selection() {
    let server = FakeServer::start(vec![Reply::body(text_stream("noted"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut command = fixture.command();

    // No graphical clipboard helper: the terminal escape sequence is the only
    // path, which is exactly what a hermetic test can observe.
    command.env_remove("WAYLAND_DISPLAY");
    command.env_remove("XDG_SESSION_TYPE");
    command.env_remove("DISPLAY");

    let mut session = Session::start_command(command);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"copy this line\r");

    assert!(
        session.wait_for("noted", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let row = session.row_of("copy this line").expect("user row");
    session.send(format!("\x1b[<0;6;{row}M\x1b[<32;19;{row}M\x1b[<0;19;{row}m").as_bytes());

    assert!(
        session.wait_for_raw("\u{1b}]52;", Duration::from_secs(20)),
        "the drag selection was never copied: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

/// Write an executable helper script and return its directory.
fn helper_directory(body: &str) -> TempDir {
    use std::os::unix::fs::PermissionsExt;

    let directory = TempDir::new().expect("helper dir");

    for name in ["wl-copy", "xclip"] {
        let path = directory.path().join(name);

        // The helper runs with a PATH that holds only this directory, so its
        // own utilities come from the real search path passed by the test.
        std::fs::write(&path, format!("#!/bin/sh\nPATH=$DX_TEST_PATH\n{body}\n"))
            .expect("helper script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    directory
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pasting_a_text_only_clipboard_is_silent() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut command = fixture.command();
    let directory = TempDir::new().expect("helper dir");
    let paste = directory.path().join("wl-paste");

    std::fs::write(&paste, "#!/bin/sh\necho text/plain\n").expect("helper script");
    std::fs::set_permissions(&paste, std::fs::Permissions::from_mode(0o755)).expect("chmod");

    command.env(
        "PATH",
        format!(
            "{}:{}",
            directory.path().display(),
            std::env::var("PATH").expect("test PATH")
        ),
    );
    command.env("WAYLAND_DISPLAY", "wayland-0");
    command.env_remove("XDG_SESSION_TYPE");
    command.env_remove("DISPLAY");

    let mut session = Session::start_command(command);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"\x16");
    tokio::time::sleep(Duration::from_millis(300)).await;
    session.drain();

    assert!(
        !session.screen.contains("[image #"),
        "a text-only clipboard added an inline image: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("the clipboard contains no"),
        "a text-only clipboard produced a warning: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("reading the clipboard"),
        "Ctrl+V announced a read that then found nothing: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copying_with_a_daemonizing_helper_does_not_freeze_the_tui() {
    let server = FakeServer::start(vec![Reply::body(text_stream("noted"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut command = fixture.command();
    let target = TempDir::new().expect("copy target");
    let staged = target.path().join("copied.tmp");
    let copied = target.path().join("copied");
    let directory = helper_directory(&format!(
        "cat > {} && mv {} {}\n( sleep 20 ) &\nexit 0",
        staged.display(),
        staged.display(),
        copied.display(),
    ));

    command.env("PATH", directory.path().display().to_string());
    command.env("DX_TEST_PATH", std::env::var("PATH").expect("test PATH"));
    command.env("WAYLAND_DISPLAY", "wayland-0");
    command.env_remove("XDG_SESSION_TYPE");
    command.env_remove("DISPLAY");
    // The scenario is a local graphical clipboard. A developer shell reached
    // over SSH would otherwise select dx's remote fallback, which never runs a
    // helper at all and would make this test pass for the wrong reason.
    command.env_remove("SSH_CONNECTION");
    command.env_remove("MOSH_CONNECTION");

    let mut session = Session::start_command(command);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"copy this line\r");

    assert!(
        session.wait_for("noted", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // Select the user line itself; its row depends on the banner and any
    // startup warnings, so locate it instead of assuming a position.
    let row = session.row_of("copy this line").expect("user row");

    session.send(format!("\x1b[<0;2;{row}M\x1b[<32;20;{row}M\x1b[<0;20;{row}m").as_bytes());

    // The helper's background owner still holds stderr open. A copy that waits
    // for EOF instead of the direct child would never report here, and the UI
    // would stop responding to input.
    let copy_deadline = Instant::now() + Duration::from_secs(10);

    while std::fs::read_to_string(&copied).is_err() {
        assert!(
            Instant::now() < copy_deadline,
            "a daemonizing helper froze the copy: {:?}",
            session.screen
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // The UI must still accept input after copying.
    session.send(b"\x1b[6~");
    session.send(b"still responsive\r");

    assert!(
        session.wait_for("still responsive", Duration::from_secs(20)),
        "the UI stopped accepting input after a copy: {:?}",
        session.screen
    );

    assert_eq!(
        std::fs::read_to_string(&copied).expect("helper recorded the selection"),
        "copy this line"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stalled_helper_keeps_the_tui_usable_and_falls_back() {
    let server = FakeServer::start(vec![Reply::body(text_stream("noted"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut command = fixture.command();
    let directory = helper_directory("sleep 30");

    command.env("PATH", directory.path().display().to_string());
    command.env("DX_TEST_PATH", std::env::var("PATH").expect("test PATH"));
    command.env("WAYLAND_DISPLAY", "wayland-0");
    command.env_remove("XDG_SESSION_TYPE");
    command.env_remove("DISPLAY");
    // A local display is what this test sets up, so an SSH-connected developer
    // shell must not switch dx to the remote fallback and skip the helper.
    command.env_remove("SSH_CONNECTION");
    command.env_remove("MOSH_CONNECTION");

    let mut session = Session::start_command(command);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"copy this line\r");

    assert!(
        session.wait_for("noted", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let row = session.row_of("copy this line").expect("user row");

    session.send(format!("\x1b[<0;2;{row}M\x1b[<32;16;{row}M\x1b[<0;16;{row}m").as_bytes());

    // Input is handled while the helper is stuck: this keystroke is visible
    // long before the copy deadline expires.
    session.send(b"?");
    assert!(
        session.wait_for_visible("Commands", Duration::from_millis(1_500)),
        "the UI was blocked by a stalled helper: {:?}",
        session.screen
    );
    session.send(b"\x1b");

    // A bare Escape followed at once by another byte reads as an Alt chord, so
    // the palette must be seen closed before the quit key may follow it.
    assert!(
        session.wait_for_gone("Commands", Duration::from_secs(5)),
        "Escape did not close the palette: {:?}",
        session.visible
    );
    assert!(
        session.wait_for_raw("\u{1b}]52;", Duration::from_secs(15)),
        "a stalled helper never fell back to the terminal: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn slash_new_starts_an_empty_session_and_shows_the_banner_again() {
    let server = FakeServer::start(vec![Reply::body(text_stream("first answer"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"say something\r");

    assert!(
        session.wait_for("first answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    session.send(b"/new\r");

    // `/new` replaces the transcript; wait for the old answer to disappear
    // rather than for the banner, which was already on screen.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut cleared = false;

    while Instant::now() < deadline {
        session.drain();

        if !session.text().contains("first answer") {
            cleared = true;

            break;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert!(
        cleared,
        "the previous transcript survived /new: {:?}",
        session.screen
    );
    assert!(
        session.text().contains("Breathe out code."),
        "the banner was not re-seeded for the new session: {:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tui_exit_hint_tracks_the_active_session_after_new_and_resume() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("FIRST_ANSWER")),
        Reply::body(text_stream("SECOND_ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first prompt\r");
    assert!(
        session.wait_for("FIRST_ANSWER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the first turn never finished: {:?}",
        session.screen
    );
    wait_for_journal(&fixture, "FIRST_ANSWER").await;
    let first_id = single_session_id(&fixture);

    session.send(b"/new\r");
    assert!(
        session.wait_for_gone("FIRST_ANSWER", Duration::from_secs(20)),
        "the previous transcript survived /new: {:?}",
        session.screen
    );
    session.send(b"second prompt\r");
    assert!(
        session.wait_for("SECOND_ANSWER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the second turn never finished: {:?}",
        session.screen
    );
    let deadline = Instant::now() + Duration::from_secs(20);
    let ids = loop {
        let ids: Vec<String> = session_dirs(&fixture)
            .into_iter()
            .map(|dir| {
                dir.file_name()
                    .and_then(|name| name.to_str())
                    .expect("session id")
                    .to_owned()
            })
            .collect();

        if ids.len() == 2 || Instant::now() >= deadline {
            break ids;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    assert_eq!(ids.len(), 2, "expected two sessions: {ids:?}");
    let second_id = ids
        .iter()
        .find(|id| **id != first_id)
        .expect("second session id")
        .clone();

    session.send(format!("/resume {first_id}\r").as_bytes());
    assert!(
        session.wait_for_visible("FIRST_ANSWER", Duration::from_secs(20)),
        "the resumed transcript was not rendered: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_gone("SECOND_ANSWER", Duration::from_secs(20)),
        "the second transcript survived /resume: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the resumed session never settled: {:?}",
        session.screen
    );
    let (success, _screen, raw) = session.quit_with_raw();
    assert!(success, "dx did not exit cleanly: {raw:?}");
    assert!(
        raw.contains(&format!("dx --resume {first_id}")),
        "exit did not hint the resumed session {first_id}: {raw}"
    );
    assert!(
        !raw.contains(&format!("dx --resume {second_id}")),
        "exit hinted the previous session {second_id}: {raw}"
    );

    let mut fresh = Session::start(&fixture);
    assert!(fresh.wait_for_ready(Duration::from_secs(20)));
    fresh.send(format!("/resume {first_id}\r").as_bytes());
    assert!(
        fresh.wait_for_visible("FIRST_ANSWER", Duration::from_secs(20)),
        "the fresh session did not resume {first_id}: {:?}",
        fresh.screen
    );
    assert!(
        fresh.wait_for_idle(Duration::from_secs(20)),
        "the fresh resumed session never settled: {:?}",
        fresh.screen
    );
    let (success, _screen, raw) = fresh.quit_with_raw();
    assert!(success, "fresh dx did not exit cleanly: {raw:?}");
    assert!(
        raw.contains(&format!("dx --resume {first_id}")),
        "fresh exit did not hint the resumed session {first_id}: {raw}"
    );
    assert!(
        !raw.contains(&format!("dx --resume {second_id}")),
        "fresh exit hinted the wrong session {second_id}: {raw}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_finished_background_process_leaves_the_notice() {
    let gate_dir = TempDir::new().expect("gate dir");
    let gate = gate_dir.path().join("release");
    let command = format!(
        "printf 'BG-%s' 'READY-MARKER'; while [ ! -e '{}' ]; do sleep 0.02; done",
        gate.display()
    );
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({
                "command": command,
                "background": true
            }),
        )),
        Reply::body(text_stream("process started")),
        Reply::body(text_stream("second turn done")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    // Expand cards so streamed progress and the finished result are both
    // observable in the transcript as well as in the live notice.
    session.send(b"\x0f");
    session.send(b"start a background process\r");

    assert!(
        session.wait_for("process started", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("Running printf", Duration::from_secs(20)),
        "the running background card was missing: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("BG-READY-MARKER", Duration::from_secs(20)),
        "the running background card did not stream its output: {:?}",
        session.screen
    );

    std::fs::write(&gate, "go").expect("release the background process");

    assert!(
        session.wait_for("second turn done", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // The live state is gone; the finished card keeps its command, result and
    // output after the second turn.
    assert!(
        session.wait_for_gone("1 process running", Duration::from_secs(10)),
        "a finished process still occupied the notice: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_gone("Running printf", Duration::from_secs(10)),
        "a finished process still occupied the live card: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("✓ Ran printf", Duration::from_secs(20)),
        "the finished background card lost its success state or command: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("BG-READY-MARKER", Duration::from_secs(20)),
        "the finished background card lost its output: {:?}",
        session.screen
    );
    assert!(!session.text().contains("process-1"), "{}", session.text());
    assert!(
        !session.text().contains("1 process running") && !session.text().contains("Running printf"),
        "a finished process still occupied live state: {:?}",
        session.text()
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_command_is_rejected_inline_and_resume_picker_lists_saved_sessions() {
    let server = FakeServer::start(vec![Reply::body(text_stream("noted"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"remember the lantern\r");

    assert!(
        session.wait_for("noted", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    wait_for_journal(&fixture, "remember the lantern").await;
    let id = single_session_id(&fixture);

    // `/sessions` is removed: it is rejected inline and never becomes a
    // transcript report or starts a turn.
    session.send(b"/sessions\r");
    assert!(
        session.wait_for_visible("unknown command /sessions", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(!session.text().contains("just now"), "{:?}", session.text());
    assert!(
        !session.text().contains("saved session"),
        "{:?}",
        session.text()
    );
    assert_eq!(
        server.requests().len(),
        1,
        "the removed command started a turn"
    );
    session.send(b"\x15");

    // Session discovery and resuming live in the `/resume` picker.
    session.send(b"/resume\r");
    assert!(
        session.wait_for_visible("resume session", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("Search: ▏", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("remember the lantern", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        !session.text().contains(&id),
        "the resume picker displayed the session id {id}: {:?}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Search: ▏", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_is_only_written_once_it_has_something_to_record() {
    let server = FakeServer::start(vec![Reply::body(text_stream("noted"))]).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    // The identifier exists from startup, but an untouched session leaves no
    // directory behind for `/resume` to list or for a later run to trip on.
    assert!(
        session_dirs(&fixture).is_empty(),
        "a fresh session wrote itself: {:?}",
        session_dirs(&fixture)
    );

    // The usage ledger is lazy for the same reason: its directory appears with
    // the first entry, not when the interface starts.
    let usage = fixture.home.path().join("state/dx/usage");

    assert!(!usage.exists(), "startup created the usage directory");

    session.send(b"remember the lantern\r");

    assert!(
        session.wait_for("noted", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    wait_for_journal(&fixture, "remember the lantern").await;

    let dirs = session_dirs(&fixture);

    assert_eq!(dirs.len(), 1, "the prompt created the session: {dirs:?}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_session_picker_lists_titles_and_resumes_the_chosen_session() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("first answer")),
        Reply::body(text_stream("second answer")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut first = Session::start(&fixture);

    assert!(first.wait_for_ready(Duration::from_secs(20)));
    first.send(b"prime the lantern\r");

    assert!(
        first.wait_for("first answer", Duration::from_secs(20)),
        "{:?}",
        first.screen
    );

    wait_for_journal(&fixture, "first answer").await;
    let id = single_session_id(&fixture);
    let (success, _screen) = first.quit();

    assert!(success);

    let mut second = Session::start(&fixture);

    assert!(second.wait_for_ready(Duration::from_secs(20)));
    second.send(b"/resume\r");

    assert!(
        second.wait_for("resume session", Duration::from_secs(20)),
        "{:?}",
        second.screen
    );
    assert!(
        second.wait_for("Search: ▏", Duration::from_secs(20)),
        "{:?}",
        second.screen
    );
    assert!(
        second.wait_for("prime the lantern", Duration::from_secs(20)),
        "{:?}",
        second.screen
    );
    assert!(
        !second.text().contains(&id),
        "the picker displayed the session id {id}: {:?}",
        second.text()
    );

    second.send(b"\r");

    // Resuming restores the saved history and keeps the transcript of the
    // picked session rather than the empty one the process started with.
    assert!(
        second.wait_for("first answer", Duration::from_secs(20)),
        "{:?}",
        second.screen
    );
    second.send(b"resume and continue\r");

    assert!(
        second.wait_for("second answer", Duration::from_secs(20)),
        "{:?}",
        second.screen
    );

    let journal = std::fs::read_to_string(
        fixture
            .home
            .path()
            .join("state/dx/sessions")
            .join(&id)
            .join("journal.jsonl"),
    )
    .expect("resumed journal");

    assert!(journal.contains("prime the lantern"), "{journal}");
    assert!(journal.contains("resume and continue"), "{journal}");

    let (success, _screen) = second.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_created_during_a_turn_is_mentionable_afterwards() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "write_file",
            &serde_json::json!({ "path": "created_after.rs", "content": "fn main() {}\n" }),
        )),
        Reply::body(text_stream("CREATED-ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"create created_after.rs\r");

    assert!(
        session.wait_for("CREATED-ANSWER", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    session.send(b"@created_after");

    assert!(
        session.wait_for("Enter accept", Duration::from_secs(20)),
        "the refreshed index never offered the new file: {:?}",
        session.screen
    );

    session.send(b"\t");

    assert!(
        session.wait_for("@created_after.rs", Duration::from_secs(20)),
        "Tab did not insert the refreshed mention: {:?}",
        session.screen
    );

    // Empty the composer with plain DEL bytes so ctrl+d quits instead of
    // being ignored while the completed mention is still in the input.
    session.send(&[0x7f; 20]);

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_with_a_value_substitutes_it_in_the_body_and_runs_one_turn() {
    let server = FakeServer::start(vec![Reply::body(text_stream("combined answer"))]).await;
    let fixture = TuiFixture::new(&server);

    fixture.write_user_skill(
        "review",
        "Review a change.",
        "SKILL-BODY-SENTINEL: review $ARGUMENTS carefully and note $ARGUMENTS.",
    );

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/skill:review SUMMARIZE-THE-CHANGE\r");

    assert!(
        session.wait_for(
            "/skill:review SUMMARIZE-THE-CHANGE",
            Duration::from_secs(20)
        ),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("combined answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let screen = session.text();
    assert!(
        !screen.contains("SKILL-BODY-SENTINEL"),
        "collapsed instructions were shown: {screen:?}"
    );

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "the skill value ran in one turn");

    let messages = requests[0].body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>();
    let skill = messages
        .iter()
        .position(|content| content.contains("<skill name=\"review\""))
        .expect("skill message");

    assert!(
        messages[skill]
            .contains("SKILL-BODY-SENTINEL: review SUMMARIZE-THE-CHANGE carefully and note SUMMARIZE-THE-CHANGE."),
        "{messages:?}"
    );
    assert!(!messages[skill].contains("$ARGUMENTS"), "{messages:?}");
    assert!(
        !messages.contains(&"SUMMARIZE-THE-CHANGE"),
        "the value became a separate plain prompt: {messages:?}"
    );
    assert_eq!(
        messages
            .iter()
            .filter(|content| content.contains("SUMMARIZE-THE-CHANGE"))
            .count(),
        1,
        "only the skill message carries the value: {messages:?}"
    );

    let journal = session_journal(&fixture);
    let user_messages = journal
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|record| record["kind"] == "message" && record["message"]["role"] == "user")
        .collect::<Vec<_>>();

    assert_eq!(
        user_messages.len(),
        1,
        "the value was journaled as a plain prompt too: {journal}"
    );
    let text = user_messages[0]["message"]["content"][0]["text"]
        .as_str()
        .expect("journaled skill text");

    assert!(
        text.contains("SKILL-BODY-SENTINEL: review SUMMARIZE-THE-CHANGE carefully and note SUMMARIZE-THE-CHANGE."),
        "{text}"
    );
    assert!(!text.contains("$ARGUMENTS"), "{text}");

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_skill_without_a_placeholder_rejects_a_value_without_a_turn() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::new(&server);

    fixture.write_user_skill(
        "review",
        "Review a change.",
        "SKILL-BODY-SENTINEL: check the change.",
    );

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/skill:review SUMMARIZE-THE-CHANGE\r");

    assert!(
        session.wait_for("takes no value", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        !session.text().contains("SKILL-BODY-SENTINEL"),
        "the rejected skill body was rendered: {:?}",
        session.screen
    );
    assert!(
        server.requests().is_empty(),
        "the rejected value reached the provider"
    );

    let journal = session_journal(&fixture);

    assert!(
        !journal.contains("SUMMARIZE-THE-CHANGE"),
        "the rejected value was journaled as a prompt: {journal}"
    );

    session.send(&[0x7f; 60]);
    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_skill_palette_lists_installed_skills_by_name() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::new(&server);

    fixture.write_user_skill("review", "Review a change.", "Check the change.");

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"?");
    session.send(b"skill");

    assert!(
        session.wait_for("/skill:review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Commands", Duration::from_secs(5)),
        "the palette did not close: {:?}",
        session.screen
    );
    let (success, screen) = session.quit();

    assert!(success, "{screen:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_activation_loads_the_instructions_before_the_next_request() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("after skill")),
        Reply::body(text_stream("after prompt")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    fixture.write_user_skill(
        "review",
        "Review a change.",
        "SKILL-BODY-SENTINEL: check the change.",
    );

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/skill:review\r");

    assert!(
        session.wait_for("/skill:review", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("after skill", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // The value-less skill started its own turn; a later prompt follows it.
    session.send(b"do it\r");

    assert!(
        session.wait_for("after prompt", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "one request per turn");
    let first_messages = requests[0].body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>();
    assert!(
        first_messages
            .iter()
            .any(|content| content.contains("<skill name=\"review\"")
                && content.contains("SKILL-BODY-SENTINEL")),
        "{first_messages:?}"
    );
    let second_messages = requests[1].body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>();
    let skill = second_messages
        .iter()
        .position(|content| content.contains("<skill name=\"review\""))
        .expect("skill message");
    let prompt = second_messages
        .iter()
        .position(|content| *content == "do it")
        .expect("prompt message");
    assert!(skill < prompt, "{second_messages:?}");

    let id = single_session_id(&fixture);
    let (success, _screen) = session.quit();

    assert!(success);

    let mut command = fixture.command();

    command.arg("--resume");
    command.arg(&id);

    let mut resumed = Session::start_command(command);

    assert!(
        resumed.wait_for("/skill:review", Duration::from_secs(20)),
        "the restored skill invocation was not rendered: {:?}",
        resumed.screen
    );
    assert!(
        resumed.wait_for("do it", Duration::from_secs(20)),
        "{:?}",
        resumed.screen
    );

    let (success, _screen) = resumed.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_skill_is_rejected_inline() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::new(&server);

    fixture.write_user_skill("review", "Review a change.", "Check the change.");

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"/skill:missing\r");

    assert!(
        session.wait_for("unknown skill missing", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(!session.text().contains("Skill missing"));

    session.send(&[0x7f; 40]);
    let (success, _screen) = session.quit();

    assert!(success);
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skill_steers_while_a_turn_is_running() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("after gate")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("after skill")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    fixture.write_user_skill(
        "review",
        "Review a change.",
        "SKILL-BODY-SENTINEL: check the change.",
    );

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"hello\r");

    let deadline = Instant::now() + Duration::from_secs(20);

    while server.requests().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        !server.requests().is_empty(),
        "the turn never reached the provider"
    );

    session.send(b"/skill:review\r");

    assert!(
        session.wait_for("/skill:review", Duration::from_secs(20)),
        "the busy skill was not shown as pending steering: {:?}",
        session.screen
    );
    assert!(
        !session
            .text()
            .contains("finish the current turn before loading a skill"),
        "the busy skill was refused: {:?}",
        session.screen
    );

    gate.notify_one();

    assert!(
        session.wait_for("after gate", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(
        session.wait_for("after skill", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    let screen = session.text();
    assert!(
        screen.contains("/skill:review"),
        "the delivered skill invocation is missing: {screen:?}"
    );
    assert!(
        !screen.contains("SKILL-BODY-SENTINEL"),
        "the steered skill body expanded unasked: {screen:?}"
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 2, "steering stayed inside one turn");
    let second = requests[1].body["messages"]
        .as_array()
        .expect("messages")
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>();
    let skill = second
        .iter()
        .find(|content| content.contains("<skill name=\"review\""))
        .expect("steered skill message missing");
    assert!(skill.contains("SKILL-BODY-SENTINEL"), "{second:?}");
    assert!(
        second.iter().all(|content| !content.contains("/skill:")),
        "raw skill command reached the provider: {second:?}"
    );
    assert_eq!(
        second
            .iter()
            .filter(|content| content.contains("SKILL-BODY-SENTINEL"))
            .count(),
        1,
        "the skill prompt was duplicated: {second:?}"
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

/// Ctrl-C during a turn must actually stop it, not just say it will.
///
/// Regression: the status line reported "cancelling…" while the provider request
/// stayed in flight, so a turn that could not be stopped appeared to be stopping.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_an_in_flight_turn_and_says_so() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("after the gate")).with_gate(Arc::clone(&gate)),
    ])
    .await;
    let fixture = TuiFixture::new(&server);

    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );

    session.send(b"say something\r");

    let deadline = Instant::now() + Duration::from_secs(20);

    while server.requests().is_empty() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    assert!(
        !server.requests().is_empty(),
        "the turn never reached the provider"
    );

    // The reply is still gated, so the turn is genuinely in flight.
    assert!(
        session.wait_for_busy(Duration::from_secs(10)),
        "the turn never became visible before cancellation: {:?}",
        session.screen
    );

    session.send(b"\x03");

    assert!(
        session.wait_for_idle(Duration::from_secs(10)),
        "the turn did not reach its cancelled idle boundary: {:?}",
        session.screen
    );
    assert!(
        !session
            .screen
            .contains("turn cancelled while waiting for the model")
            && !session.screen.contains("Error:"),
        "cancellation added a synthetic error line: {:?}",
        session.screen
    );

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

/// Cancel while the parent is blocked in `agent_wait` must stop the children and
/// end the turn.
///
/// This is the case the interface reported as "cancelling…" without cancelling:
/// `agent_wait` blocks inside a tool call, so nothing observes the token until
/// that tool returns.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_stops_children_a_parent_is_waiting_on() {
    let child_gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "slow work" }] }),
        ))
        .for_parent(),
        // Held open so the child stays running while the parent waits on it.
        Reply::body(text_stream("child finished"))
            .for_child_agent()
            .with_gate(Arc::clone(&child_gate)),
        Reply::body(tool_stream(
            "call-wait",
            "agent_wait",
            &serde_json::json!({}),
        ))
        .for_parent(),
        Reply::body(text_stream("parent finished")).for_parent(),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"delegate and wait\r");

    // The agent card is what persists; the tool result scrolls away once more
    // output arrives, so the card is the stable signal that the child started.
    assert!(
        session.wait_for("Agent ·", Duration::from_secs(20)),
        "the child never started: {:?}",
        session.screen
    );

    // The parent is now blocked in agent_wait.
    let deadline = Instant::now() + Duration::from_secs(20);

    while Instant::now() < deadline {
        if session.visible.contains("agent_wait")
            && dx_tui::spinner::VERBS
                .iter()
                .any(|verb| session.visible.contains(verb))
        {
            break;
        }

        if let Ok(chunk) = session.receiver.recv_timeout(Duration::from_millis(50)) {
            session.feed(&chunk);
        }
    }

    session.send(b"\x03");

    assert!(
        session.wait_for_idle(Duration::from_secs(15)),
        "the turn blocked in agent_wait did not cancel: {:?}",
        session.screen
    );
    session.send(b"\x0f");
    session.drain();
    assert!(
        session.wait_for_visible("cancelled while running", Duration::from_secs(15)),
        "the interrupted call lost its neutral detail: {:?}",
        session.screen
    );

    // The cancelled child still reports. That notice must NOT start a new turn:
    // a cancel that quietly resumes work is the bug this test exists for.
    let requests_after_cancel = server.requests().len();

    child_gate.notify_one();
    tokio::time::sleep(Duration::from_secs(3)).await;

    assert!(
        server.requests().len() == requests_after_cancel,
        "a cancelled turn started a new request (was {requests_after_cancel}, now {}): the cancel \
         did not hold",
        server.requests().len()
    );

    assert!(
        !session.visible.contains("parent finished"),
        "the cancelled turn resumed and produced a new answer: {:?}",
        session.screen
    );

    // Cancelling the turn pauses the member: its in-flight turn was
    // interrupted, so its outcome is unknown and its task is left as it was
    // rather than being claimed as completed or cancelled.
    wait_for_journal(&fixture, "\"status\":\"paused\"").await;

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

/// SIGTERM mid-turn cancels the work, restores the terminal, pauses members,
/// syncs the journal, and releases the session lock for a later resume.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sigterm_restores_the_terminal_pauses_members_and_releases_the_session() {
    let child_gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "slow work" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("child finished"))
            .for_child_agent()
            .with_gate(Arc::clone(&child_gate)),
        Reply::body(tool_stream(
            "call-wait",
            "agent_wait",
            &serde_json::json!({}),
        ))
        .for_parent(),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the TUI never drew its prompt"
    );
    session.send(b"delegate and wait\r");
    assert!(
        session.wait_for("Agent ·", Duration::from_secs(20)),
        "the child never started: {:?}",
        session.screen
    );
    wait_for_journal(&fixture, "\"kind\":\"member_added\"").await;
    let journal_id = single_session_id(&fixture);
    let pid = session.child.process_id().expect("child pid");
    let status = std::process::Command::new(bash_on_path())
        .args(["-c", &format!("kill -TERM {pid}")])
        .status()
        .expect("send SIGTERM");

    assert!(status.success(), "SIGTERM was not delivered");

    let status = session
        .wait_for_exit(Duration::from_secs(20))
        .unwrap_or_else(|| {
            let _ = session.child.kill();

            panic!("dx did not exit after SIGTERM: {:?}", session.screen)
        });

    session.drain();
    assert_eq!(
        status.exit_code(),
        143,
        "SIGTERM should exit through the graceful 128+15 path"
    );
    assert!(
        session.screen.contains("\u{1b}[?1049l"),
        "the alternate screen was not restored on SIGTERM"
    );
    assert!(
        session.screen.contains("\u{1b}[?1006l"),
        "mouse capture was not disabled on SIGTERM"
    );
    assert!(
        session.screen.contains("\u{1b}[?2004l"),
        "bracketed paste was not disabled on SIGTERM"
    );

    wait_for_journal(&fixture, "\"status\":\"paused\"").await;

    // The process released its exclusive session lock on exit, so a fresh
    // interface can resume the session the signal left behind.
    let mut command = fixture.command();

    command.arg("--resume");
    command.arg(&journal_id);
    let mut resumed = Session::start_command(command);

    assert!(
        resumed.wait_for_ready(Duration::from_secs(20)),
        "the session lock was left held after SIGTERM: {:?}",
        resumed.screen
    );
    let (success, screen) = resumed.quit();

    assert!(
        success,
        "the resumed interface did not exit cleanly: {screen:?}"
    );
}

/// Esc interrupts the coordinator's own turn and leaves the children it started
/// running: only Ctrl-C stops them with it.
///
/// Regression: the Esc arm ran the same pause-all as Ctrl-C, so interrupting the
/// coordinator silently stopped every child mid-tool.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn esc_leaves_the_children_a_parent_was_waiting_on_working() {
    let child_gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "slow work" }] }),
        ))
        .for_parent(),
        // Held open so the child is still running when the user interrupts.
        Reply::body(text_stream("child finished"))
            .for_child_agent()
            .with_gate(Arc::clone(&child_gate)),
        Reply::body(tool_stream(
            "call-wait",
            "agent_wait",
            &serde_json::json!({}),
        ))
        .for_parent(),
        Reply::body(text_stream("parent finished")).for_parent(),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"delegate and wait\r");

    assert!(
        session.wait_for("Agent ·", Duration::from_secs(20)),
        "the child never started: {:?}",
        session.screen
    );

    // Wait until the parent is blocked in agent_wait, exactly as the Ctrl-C test
    // above does.
    let deadline = Instant::now() + Duration::from_secs(20);

    while Instant::now() < deadline {
        if session.visible.contains("agent_wait")
            && dx_tui::spinner::VERBS
                .iter()
                .any(|verb| session.visible.contains(verb))
        {
            break;
        }

        if let Ok(chunk) = session.receiver.recv_timeout(Duration::from_millis(50)) {
            session.feed(&chunk);
        }
    }

    session.send(b"\x1b");
    assert!(
        session.wait_for_idle(Duration::from_secs(15)),
        "the interrupted coordinator turn never reached its idle boundary: {:?}",
        session.screen
    );

    // The child was never paused, so its turn ends once the gate opens.
    child_gate.notify_one();

    let deadline = Instant::now() + Duration::from_secs(20);

    while Instant::now() < deadline
        && !session_journal(&fixture).contains("\"status\":\"sleeping\"")
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let journal = session_journal(&fixture);

    assert!(
        journal.contains("\"status\":\"sleeping\""),
        "the child never finished the turn esc left running: {journal}"
    );
    assert!(
        !journal.contains("\"status\":\"paused\""),
        "esc paused a child mid-turn: {journal}"
    );

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

/// Wait until the fake provider has answered at least `count` catalog requests.
async fn wait_for_models_requests(server: &FakeServer, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);

    while server.models_requests() < count {
        assert!(
            Instant::now() < deadline,
            "the provider saw {} catalog requests, wanted {count}",
            server.models_requests()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait until the fake provider has answered at least `count` chat requests.
async fn wait_for_requests(server: &FakeServer, count: usize) {
    let deadline = Instant::now() + Duration::from_secs(20);

    while server.requests().len() < count {
        assert!(
            Instant::now() < deadline,
            "the provider saw {} requests, wanted {count}",
            server.requests().len()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_parent_is_woken_with_exactly_one_notice() {
    let child_gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "do the work" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("child report"))
            .for_child_agent()
            .with_gate(Arc::clone(&child_gate)),
        Reply::body(text_stream("parent started")).for_parent(),
        Reply::body(text_stream("parent saw the report")).for_parent(),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"delegate\r");

    assert!(
        session.wait_for("parent started", Duration::from_secs(20)),
        "the parent turn never finished: {:?}",
        session.screen
    );

    // The parent is idle now and the child has not reported yet.
    child_gate.notify_one();

    assert!(
        session.wait_for("parent saw the report", Duration::from_secs(20)),
        "the idle parent was never woken by the report: {:?}",
        session.screen
    );

    // One injection, one journal record: the report is not replayed.
    wait_for_journal_count(&fixture, "<agent_notice", 1).await;

    assert_eq!(
        session_journal(&fixture).matches("<agent_notice").count(),
        1,
        "the report was injected more than once"
    );

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

/// An idle wake turn must be cancellable like any other turn.
///
/// Regression: the wake ran on a private channel nothing could write to, so
/// Ctrl-C, Esc, and quit went unread while an unattended request stayed in
/// flight.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wake_turn_can_be_cancelled_and_the_interface_stays_responsive() {
    let child_gate = Arc::new(Notify::new());
    let wake_gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "do the work" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("child report"))
            .for_child_agent()
            .with_gate(Arc::clone(&child_gate)),
        Reply::body(text_stream("parent started")).for_parent(),
        // The wake turn's request, held open so it is genuinely in flight.
        Reply::body(text_stream("wake reply"))
            .for_parent()
            .with_gate(Arc::clone(&wake_gate)),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"delegate\r");

    assert!(
        session.wait_for("parent started", Duration::from_secs(20)),
        "the parent turn never finished: {:?}",
        session.screen
    );

    // Wait for the first turn's boundary before the report can wake a new one.
    // Without this the spinner still drawn for the first turn satisfies the
    // busy wait below, and the Ctrl-C then races that turn's last event: while
    // the interface looks idle Ctrl-C means quit, not cancel.
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the first turn never reached its boundary: {:?}",
        session.screen
    );

    // The parent is idle; the child's report wakes it with a new turn, whose
    // request is the fourth one and is held open by the server.
    child_gate.notify_one();
    wait_for_requests(&server, 4).await;

    // A cancel only means "stop this turn" once the wake turn is visibly
    // running; while the interface still looks idle Ctrl-C means quit.
    assert!(
        session.wait_for_busy(Duration::from_secs(10)),
        "the wake turn never became visible: {:?}",
        session.screen
    );

    session.send(b"\x03");

    assert!(
        session.wait_for_idle(Duration::from_secs(10)),
        "the wake turn did not reach its cancelled idle boundary: {:?}",
        session.screen
    );
    assert!(
        !session
            .screen
            .contains("turn cancelled while waiting for the model"),
        "cancellation added synthetic text: {:?}",
        session.screen
    );

    // A cancelled wake must leave the interface reading input; wait for the
    // turn boundary before Ctrl-C means quit.
    session.send(b"RESPONSIVE-Z");

    assert!(
        session.wait_for_visible("RESPONSIVE-Z", Duration::from_secs(10)),
        "the interface stopped reading input after cancelling the wake: {:?}",
        session.screen
    );

    assert!(
        session.wait_for_idle(Duration::from_secs(10)),
        "the cancelled wake never returned to idle: {:?}",
        session.screen
    );

    // Idle again, so Ctrl-C quits rather than cancelling.
    session.send(b"\x03");

    let status = session.wait_for_exit(Duration::from_secs(10));

    assert!(
        status.is_some_and(|status| status.success()),
        "the interface did not exit cleanly after a cancelled wake: {:?}",
        session.screen
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wake_on_finish_false_delivers_the_report_with_the_next_prompt() {
    let child_gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "do the work" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("child report"))
            .for_child_agent()
            .with_gate(Arc::clone(&child_gate)),
        Reply::body(text_stream("parent started")).for_parent(),
        Reply::body(text_stream("parent answered")).for_parent(),
    ])
    .await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents]\nwake_on_finish = false\n",
    );
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"delegate\r");

    assert!(
        session.wait_for("parent started", Duration::from_secs(20)),
        "the parent turn never finished: {:?}",
        session.screen
    );

    child_gate.notify_one();
    tokio::time::sleep(Duration::from_secs(2)).await;

    assert_eq!(
        server.requests().len(),
        3,
        "a disabled wake must not spend a request: {:?}",
        server.requests()
    );

    session.send(b"continue\r");

    assert!(
        session.wait_for("parent answered", Duration::from_secs(20)),
        "the next prompt never ran: {:?}",
        session.screen
    );

    let sent = server.requests();
    let last = sent.last().expect("the prompt's request");
    let context = last.body["messages"].to_string();

    assert!(
        context.contains("child report"),
        "the pending report was delivered with the prompt: {context}"
    );
    assert!(
        context.contains("continue"),
        "the user's prompt is in the same request: {context}"
    );

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_wait_consumes_the_notice_so_it_is_not_delivered_twice() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-spawn",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "do the work" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("child report")).for_child_agent(),
        Reply::body(tool_stream(
            "call-wait",
            "agent_wait",
            &serde_json::json!({}),
        ))
        .for_parent(),
        Reply::body(text_stream("parent finished")).for_parent(),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"delegate and wait\r");

    assert!(
        session.wait_for("parent finished", Duration::from_secs(20)),
        "the parent never finished: {:?}",
        session.screen
    );

    let requests = server.requests().len();

    tokio::time::sleep(Duration::from_secs(2)).await;

    assert_eq!(
        server.requests().len(),
        requests,
        "agent_wait read the report, so no notice turn should run"
    );

    let sent = server.requests();
    let last = sent.last().expect("the final request");
    let context = last.body["messages"].to_string();

    assert_eq!(
        context.matches("child report").count(),
        1,
        "the report appears exactly once: {context}"
    );

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_spawn_budget_resets_at_the_next_turn() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-first",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "first child" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("first child done")).for_child_agent(),
        Reply::body(tool_stream(
            "call-second",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "second child" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("first turn")).for_parent(),
        Reply::body(tool_stream(
            "call-third",
            "spawn_agents",
            &serde_json::json!({ "agents": [{ "prompt": "third child" }] }),
        ))
        .for_parent(),
        Reply::body(text_stream("second turn")).for_parent(),
    ])
    .await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n\n[agents]\nmax_spawns_per_turn = 1\n\
         wake_on_finish = false\n",
    );
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    session.send(b"first\r");

    assert!(
        session.wait_for("first turn", Duration::from_secs(20)),
        "the first turn never finished: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_idle(Duration::from_secs(20)),
        "the first turn never reached its boundary: {:?}",
        session.screen
    );

    wait_for_requests(&server, 4).await;
    // The collapsed tool card does not show the refusal text, but the journal
    // keeps the tool result.
    wait_for_journal(&fixture, "budget resets at the next turn").await;

    session.send(b"second\r");

    assert!(
        session.wait_for("second turn", Duration::from_secs(20)),
        "the second turn never finished: {:?}",
        session.screen
    );

    wait_for_journal(&fixture, "a2 started").await;
    // The second prompt must have begun a new turn, not continued the first:
    // each turn's first request is step 1.
    wait_for_journal_count(&fixture, "\"step\":1", 2).await;

    let (success, screen) = session.quit();

    assert!(success, "the interface did not exit cleanly: {screen:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attachment_moves_from_the_composer_into_the_submitted_transcript() {
    let server = FakeServer::start(vec![Reply::body(text_stream("described the image"))]).await;
    let fixture = TuiFixture::new(&server);
    let image_path = fixture.project.path().join("one.png");
    let image = image::RgbImage::from_pixel(16, 16, image::Rgb([20, 80, 160]));

    image.save(&image_path).expect("write image");

    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    assert!(
        session.wait_for("?/128", Duration::from_secs(20)),
        "the catalog never settled: {:?}",
        session.screen
    );

    session.send(format!("/attach {}\r", image_path.display()).as_bytes());

    assert!(
        session.wait_for("[image #1]", Duration::from_secs(20)),
        "the inline attachment token never appeared: {:?}",
        session.screen
    );

    session.send(b"describe it\r");

    assert!(
        session.wait_for("described the image", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );

    // The enlarged preview occupies the viewport, so scroll up to the image
    // caption instead of assuming it is visible below the answer.
    session.send(b"\x1b[5~");
    session.send(b"\x1b[5~");
    tokio::time::sleep(Duration::from_millis(100)).await;
    session.drain();

    let screen = session.text();

    assert!(
        screen.contains("[1] PNG · 16x16"),
        "the submitted transcript lost the image entry: {screen:?}"
    );
    assert!(
        !screen.contains("[image #1]"),
        "a submitted attachment stayed in the composer: {screen:?}"
    );

    let requests = server.requests();
    let user = &requests[0].body["messages"][1]["content"];

    assert_eq!(user[0]["type"], serde_json::json!("text"));
    assert_eq!(user[1]["type"], serde_json::json!("image_url"));

    let (success, _screen) = session.quit();

    assert!(success);
}

/// The project configuration a trust prompt is triggered by.
///
/// The endpoint is deliberately bogus: a trusted run must use it and therefore
/// fail to reach the provider, which is how the test proves the project layer
/// was applied rather than silently ignored.
fn untrusted_project_config() -> &'static str {
    "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"http://127.0.0.1:1\"\n"
}

fn trust_path(fixture: &TuiFixture) -> std::path::PathBuf {
    fixture.home.path().join("state/dx/trust.json")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_trust_prompt_lists_what_the_project_wants() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::with_config(&server, untrusted_project_config()).untrusted();
    let mut session = Session::start(&fixture);

    // The last option row is the final thing drawn, so waiting for it means
    // every earlier row is on screen too.
    assert!(
        session.wait_for("Do not start the session", Duration::from_secs(20)),
        "the trust prompt never appeared: {:?}",
        session.screen
    );

    for needle in [
        // The panel renders the question body, so the heading must be in it.
        "Trust this project?",
        "wants to:",
        "provider.litellm_base_url",
        "Trust this project",
        "Continue without project configuration",
        "Do not start the session",
    ] {
        assert!(
            session.screen.contains(needle),
            "the prompt is missing {needle:?}: {:?}",
            session.screen
        );
    }

    session.send(b"3");

    let status = session.wait_for_exit(Duration::from_secs(10));

    assert!(
        status.is_some_and(|status| status.success()),
        "choosing exit did not quit cleanly: {:?}",
        session.screen
    );
    assert!(
        !trust_path(&fixture).exists(),
        "exiting must not record a decision"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn compact_startup_trust_shows_safe_actions() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let mut config = untrusted_project_config().to_owned();
    for i in 0..10 {
        config.push_str(&format!(
            "\n[mcp.servers.local_{i}]\ncommand = [\"true\"]\n"
        ));
    }

    let fixture = TuiFixture::with_config(&server, &config).untrusted();
    let mut session = Session::start(&fixture);
    session.resize(48, 14);

    assert!(
        session.wait_for_visible("more details on a taller terminal", Duration::from_secs(8)),
        "{:?}",
        session.text()
    );
    let screen = session.text();
    for label in [
        "provider.litellm_base_url",
        "1. Trust this project",
        "2. Continue without project",
        "3. Exit",
        "Esc restricted",
    ] {
        assert!(screen.contains(label), "missing {label}: {screen:?}");
    }
    assert!(!screen.contains("mcp.servers.local_9"), "{screen}");

    session.resize(100, 30);
    assert!(session.wait_for_visible("mcp.servers.local_9", Duration::from_secs(8)));
    assert!(!session.text().contains("more details on a taller terminal"));

    session.send(b"\x1b");
    assert!(session.wait_for_ready(Duration::from_secs(20)));
    assert!(!trust_path(&fixture).exists());
    assert!(session.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ordinary_project_never_prompts() {
    // Only authority-bearing keys justify a decision. A repository that merely
    // configures ordinary settings must open silently, or the prompt becomes
    // noise the user learns to dismiss.
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::with_config(
        &server,
        "[provider]\n\n[shell]\nmax_output_bytes = 4096\n\
         [agent]\nmax_steps = 4\n",
    )
    .untrusted();
    let mut session = Session::start(&fixture);

    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the session did not start: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("wants to:"),
        "an ordinary project prompted: {:?}",
        session.screen
    );

    let (clean, _screen) = session.quit();

    assert!(clean, "the session did not quit cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_prompt_does_not_report_stripping_before_the_answer() {
    // The "ignoring …" warnings describe the *restricted* outcome. Showing them
    // while the question is still open would be premature, and false if the
    // user then trusts the project.
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::with_config(&server, untrusted_project_config()).untrusted();
    let mut session = Session::start(&fixture);

    assert!(session.wait_for("Do not start the session", Duration::from_secs(20)));
    assert!(
        !session.screen.contains("ignoring"),
        "warnings appeared before the decision: {:?}",
        session.screen
    );

    session.send(b"1");

    assert!(
        wait_for_trust_file(&fixture),
        "the decision was not recorded"
    );
    // The trust file is written before the dashboard takes over input.
    assert!(session.wait_for_visible("Breathe out code.", Duration::from_secs(20)));

    let (clean, _screen) = session.quit();

    assert!(clean, "the session did not quit cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continuing_without_project_configuration_starts_restricted() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::with_config(&server, untrusted_project_config()).untrusted();
    let mut session = Session::start(&fixture);

    assert!(session.wait_for("Do not start the session", Duration::from_secs(20)));
    session.send(b"2");

    // The session starts: the composer is ready and the bogus project endpoint
    // was not adopted, because this command's scripted server still answers.
    assert!(
        session.wait_for_gone("Do not start the session", Duration::from_secs(20)),
        "the trust prompt never closed: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_ready(Duration::from_secs(20)),
        "the session did not start after continuing: {:?}",
        session.screen
    );
    assert!(
        !trust_path(&fixture).exists(),
        "continuing must not record a decision"
    );

    let (clean, _screen) = session.quit();

    assert!(clean, "the session did not quit cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dismissing_the_trust_prompt_continues_restricted() {
    // Esc is the safe default: it must behave like "continue without project
    // configuration", never like "trust".
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::with_config(&server, untrusted_project_config()).untrusted();
    let mut session = Session::start(&fixture);

    assert!(session.wait_for("Do not start the session", Duration::from_secs(20)));
    session.send(b"\x1b");

    assert!(
        session.wait_for_gone("Do not start the session", Duration::from_secs(20)),
        "Esc did not close the prompt: {:?}",
        session.screen
    );
    assert!(
        !trust_path(&fixture).exists(),
        "Esc must not record a decision"
    );

    let (clean, _screen) = session.quit();

    assert!(clean, "the session did not quit cleanly after Esc");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusting_a_project_records_the_decision_and_stops_asking() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let config = format!(
        "{}\n[network]\nproxy = 'direct'\n",
        untrusted_project_config()
    );
    let fixture = TuiFixture::with_config(&server, &config).untrusted();
    let user = fixture.home.path().join("config/dx");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("config.toml"), "[network]\nproxy = ''\n").unwrap();

    // The lower user URL is invalid but only the winning string is validated.
    let mut session = Session::start(&fixture);
    assert!(session.wait_for("Do not start the session", Duration::from_secs(20)));
    assert!(session.screen.contains("network.proxy"));
    session.send(b"1");

    let status = wait_for_trust_file(&fixture);

    assert!(
        status,
        "the decision was not recorded: {:?}",
        session.screen
    );

    // The trust file is written before the dashboard takes over the terminal.
    assert!(session.wait_for_visible("Breathe out code.", Duration::from_secs(20)));
    let (clean, _screen) = session.quit();

    assert!(clean, "the session did not quit cleanly");

    // A second run must not ask again.
    let mut second = Session::start(&fixture);

    assert!(
        second.wait_for_visible("Breathe out code.", Duration::from_secs(20)),
        "a recorded decision still prompted: {:?}",
        second.screen
    );

    let (clean, _screen) = second.quit();

    assert!(clean, "the second session did not quit cleanly");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_applies_the_project_snapshot_presented_at_the_prompt() {
    use sha2::{Digest, Sha256};

    let original = FakeServer::start(vec![Reply::body(text_stream("original answer"))]).await;
    let replacement = FakeServer::start(vec![Reply::body(text_stream("replacement answer"))]).await;
    let config = |server: &FakeServer| {
        format!(
            "[provider]\nmodel = \"litellm:vendor/test-model\"\nlitellm_base_url = \"{}\"\n",
            server.base_url()
        )
    };
    let presented = config(&original);
    let fixture = TuiFixture::with_config(&original, &presented).untrusted();
    let user = fixture.home.path().join("config/dx");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("config.toml"), config(&replacement)).unwrap();

    let start = || {
        let mut command = fixture.command();
        command.env_remove("LITELLM_BASE_URL");
        Session::start_command(command)
    };
    let mut session = start();

    assert!(session.wait_for("Do not start the session", Duration::from_secs(20)));
    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        config(&replacement),
    )
    .expect("replace project config");
    session.send(b"1");
    assert!(session.wait_for_visible("Breathe out code.", Duration::from_secs(20)));
    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"say hello\r");
    assert!(
        session.wait_for("original answer", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(session.quit().0);
    assert!(replacement.requests().is_empty());

    let recorded: serde_json::Value =
        serde_json::from_slice(&std::fs::read(trust_path(&fixture)).unwrap()).unwrap();
    let root = fixture.project.path().canonicalize().unwrap();
    let digest: String = Sha256::digest(presented.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(
        recorded["projects"][root.to_str().unwrap()]["config_sha256"],
        digest
    );

    let mut second = start();
    assert!(second.wait_for_prose("has changed since you trusted it", Duration::from_secs(20)));
    assert!(second.wait_for("Do not start the session", Duration::from_secs(20)));
    second.send(b"3");
    assert!(
        second
            .wait_for_exit(Duration::from_secs(10))
            .is_some_and(|status| status.success())
    );
    assert!(replacement.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_project_configuration_prompts_again() {
    let server = FakeServer::start(vec![Reply::body(text_stream("unused"))]).await;
    let fixture = TuiFixture::with_config(&server, untrusted_project_config()).untrusted();
    let mut first = Session::start(&fixture);

    assert!(first.wait_for("Do not start the session", Duration::from_secs(20)));
    first.send(b"1");
    assert!(
        wait_for_trust_file(&fixture),
        "the decision was not recorded"
    );

    assert!(first.wait_for_visible("Breathe out code.", Duration::from_secs(20)));
    let (clean, _screen) = first.quit();

    assert!(clean, "the first session did not quit cleanly");

    // A later edit means the decision was made about different content. The
    // project now asks for one more thing than it did when it was trusted.
    std::fs::write(
        fixture.project.path().join(".dx/config.toml"),
        format!(
            "{}[mcp.servers.added]\ncommand = [\"true\"]\n",
            untrusted_project_config()
        ),
    )
    .expect("rewrite project config");

    let mut second = Session::start(&fixture);

    assert!(
        second.wait_for_prose("has changed since you trusted it", Duration::from_secs(20)),
        "a changed configuration did not ask again: {:?}",
        second.screen
    );
    // Wait for the last option row so the prompt is fully drawn and listening.
    assert!(
        second.wait_for("Do not start the session", Duration::from_secs(20)),
        "the re-prompt never finished drawing: {:?}",
        second.screen
    );
    assert!(
        second.screen.contains("mcp.servers.added"),
        "the prompt did not name the new key: {:?}",
        second.screen
    );

    second.send(b"3");

    let status = second.wait_for_exit(Duration::from_secs(10));

    assert!(
        status.is_some_and(|status| status.success()),
        "exiting after the re-prompt did not quit cleanly: {:?}",
        second.screen
    );
}

/// Wait for the trust file to appear, since the prompt records it asynchronously.
fn wait_for_trust_file(fixture: &TuiFixture) -> bool {
    let path = trust_path(fixture);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);

    while std::time::Instant::now() < deadline {
        if path.exists() {
            return true;
        }

        std::thread::sleep(Duration::from_millis(25));
    }

    false
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_handoff_starts_a_new_session_seeded_with_the_brief() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("BUILD-DONE")),
        Reply::body(text_stream(
            "## Done\nbuilt it\n\n## Instructions\nrun the tests",
        )),
        Reply::body(text_stream("NEW-SESSION-ACK")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));

    // Work first, so the handoff has something to summarize.
    session.send(b"build the thing\r");

    assert!(
        session.wait_for("BUILD-DONE", Duration::from_secs(20)),
        "the first turn never answered: {:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    let before = single_session_id(&fixture);

    session.send(b"/handoff\r");

    assert!(
        session.wait_for("NEW-SESSION-ACK", Duration::from_secs(20)),
        "the new session never ran its seeded prompt: {:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    // The seeded prompt is the brief itself, so it reaches the model as a user
    // message rather than as a system preamble.
    let requests = server.requests();
    let seeded = requests
        .iter()
        .find(|request| {
            request.body["messages"].as_array().is_some_and(|messages| {
                messages.last().is_some_and(|message| {
                    message["role"] == serde_json::json!("user")
                        && message["content"]
                            .as_str()
                            .is_some_and(|content| content.contains("run the tests"))
                })
            })
        })
        .unwrap_or_else(|| panic!("no request carried the brief: {requests:?}"));

    // The old transcript must not travel with it: the point of a handoff is a
    // cheaper session, so the brief replaces the history rather than joining it.
    assert!(
        !seeded.body.to_string().contains("build the thing"),
        "the new session replayed the old conversation: {}",
        seeded.body
    );

    let (success, _screen) = session.quit();

    assert!(success);

    let dirs = session_dirs(&fixture);

    assert_eq!(
        dirs.len(),
        2,
        "expected the old and the new session: {dirs:?}"
    );

    let seeded_journal = dirs
        .iter()
        .filter_map(|dir| std::fs::read_to_string(dir.join("journal.jsonl")).ok())
        .find(|journal| journal.contains("## Instructions"))
        .expect("the new session's journal");

    assert!(
        seeded_journal.contains("run the tests"),
        "the brief was not journaled as the new session's first prompt: {seeded_journal}"
    );
    assert!(
        !dirs
            .iter()
            .filter(|dir| dir.file_name().and_then(|name| name.to_str()) != Some(before.as_str()))
            .filter_map(|dir| std::fs::read_to_string(dir.join("journal.jsonl")).ok())
            .any(|journal| journal.contains("build the thing")),
        "the new session inherited the old conversation"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_handoff_keeps_the_original_session_active() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("ORIGINAL-REPLY")),
        Reply::body(text_stream("")),
        Reply::body(text_stream("FOLLOWUP-REPLY")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"original work\r");
    assert!(session.wait_for("ORIGINAL-REPLY", Duration::from_secs(20)));
    assert!(session.wait_for_idle(Duration::from_secs(20)));
    let original = single_session_id(&fixture);

    session.send(b"/handoff\r");
    assert!(
        session.wait_for("The handoff produced no brief", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert_eq!(server.requests().len(), 2);

    session.send(b"continue original work\r");
    assert!(session.wait_for("FOLLOWUP-REPLY", Duration::from_secs(20)));
    assert!(session.wait_for_idle(Duration::from_secs(20)));
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert!(requests[2].body.to_string().contains("ORIGINAL-REPLY"));
    assert!(session.quit().0);
    assert_eq!(single_session_id(&fixture), original);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_side_answer_works_mid_turn_and_never_enters_the_conversation() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        // The turn stays streaming until the test releases it, which is what
        // makes "mid-turn" observable.
        Reply::body(text_stream("TURN-ONE-DONE")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream_with_usage(
            "42 is the answer",
            11,
            4,
            "0.0001",
            "gen-btw",
        )),
        Reply::body(text_stream("TURN-TWO-DONE")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"start the long job\r");

    assert!(
        session.wait_for_busy(Duration::from_secs(20)),
        "the turn never started: {:?}",
        session.screen
    );

    // A busy frame can appear before the durable attempt is recorded. Wait
    // for actual dispatch; the response gate then keeps the turn in flight.
    wait_for_requests(&server, 1).await;
    session.send(b"/btw what is six times seven?\r");

    assert!(
        session.wait_for("42 is the answer", Duration::from_secs(20)),
        "the side answer never arrived mid-turn: {:?}",
        session.screen
    );
    // The first turn's reply is still gated, so it cannot have finished: the
    // side answer arrived while the turn was in flight.
    assert!(
        !session.text().contains("TURN-ONE-DONE"),
        "the first turn finished, so this was not mid-turn: {:?}",
        session.text()
    );
    assert_eq!(
        server.requests().len(),
        2,
        "the side request did not run alongside the turn: {:?}",
        server.requests().len()
    );

    gate.notify_one();

    assert!(
        session.wait_for("TURN-ONE-DONE", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    session.send(b"now do the thing\r");

    assert!(
        session.wait_for("TURN-TWO-DONE", Duration::from_secs(20)),
        "{:?}",
        session.screen
    );
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    let requests = server.requests();

    assert_eq!(requests.len(), 3, "{}", requests.len());

    // Identified by content, not position: the side request and the turn are in
    // flight together, so their order is not the script's order.
    let side = requests
        .iter()
        .find(|request| request.body.to_string().contains("six times seven"))
        .expect("the side request was never sent");

    // It carries no tools: that is what makes it unable to mutate anything in
    // either mode. An empty list is omitted from the wire body entirely, so the
    // guarantee is "no tools array".
    assert!(
        side.body.get("tools").is_none(),
        "the side request carried tools: {}",
        side.body
    );

    // And the conversation is untouched: the same question and the same answer
    // never reach the next turn's request.
    let next = requests
        .iter()
        .find(|request| request.body.to_string().contains("now do the thing"))
        .expect("the second turn was never sent");

    assert!(
        !next.body.to_string().contains("six times seven"),
        "the side question entered the conversation: {}",
        next.body
    );
    assert!(
        !next.body.to_string().contains("42 is the answer"),
        "the side answer entered the conversation: {}",
        next.body
    );

    let (success, _screen) = session.quit();

    assert!(success);

    // Nor does it reach the journal as a message.
    let journal = session_journal(&fixture);

    assert!(
        !journal.contains("six times seven"),
        "the side question was journaled as a message: {journal}"
    );
    assert!(
        !journal.contains("42 is the answer"),
        "the side answer was journaled as a message: {journal}"
    );
    // The spend is still accounted for.
    assert!(
        journal.contains("\"kind\":\"btw\""),
        "the side request was not accounted for: {journal}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_side_answer_asked_while_idle_uses_the_finished_conversation() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("TURN-ONE-DONE")),
        Reply::body(text_stream("SIDE-ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"what does the sandbox deny?\r");

    assert!(session.wait_for("TURN-ONE-DONE", Duration::from_secs(20)));
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    session.send(b"/btw and the read scope?\r");

    assert!(
        session.wait_for("SIDE-ANSWER", Duration::from_secs(20)),
        "the side answer never arrived: {:?}",
        session.screen
    );

    let requests = server.requests();
    let side = &requests[1];

    assert!(
        side.body.get("tools").is_none(),
        "the side request carried tools: {}",
        side.body
    );
    assert!(
        side.body
            .to_string()
            .contains("what does the sandbox deny?"),
        "the side request did not carry the conversation: {}",
        side.body
    );
    assert!(
        side.body.to_string().contains("and the read scope?"),
        "the side request lost its question: {}",
        side.body
    );

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn up_arrow_recalls_the_previous_prompt() {
    let server = FakeServer::start(vec![
        Reply::body(text_stream("FIRST-REPLY")),
        Reply::body(text_stream("SECOND-REPLY")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(Duration::from_secs(20)));
    session.send(b"first prompt\r");

    assert!(session.wait_for("FIRST-REPLY", Duration::from_secs(20)));
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    session.send(b"second prompt\r");

    assert!(session.wait_for("SECOND-REPLY", Duration::from_secs(20)));
    assert!(session.wait_for_idle(Duration::from_secs(20)));

    // The composer is empty and one line, which is what hands ↑ to the ring.
    session.send(b"\x1b[A");

    assert!(
        session.wait_for_visible("\u{258d} second prompt", Duration::from_secs(10))
            || session.wait_for_visible("second prompt", Duration::from_secs(10)),
        "the newest prompt was not recalled: {:?}",
        session.text()
    );

    session.send(b"\x1b[A");

    // The composer now holds "second prompt", a single line, so the recall stays
    // active and the next press reaches the prompt before it.
    let recalled = session.wait_for_visible("first prompt", Duration::from_secs(10));

    assert!(
        recalled,
        "the second press did not reach the earlier prompt: {:?}",
        session.text()
    );

    // Esc clears the recalled prompt, so Ctrl-D finds the empty composer it needs.
    session.send(b"\x1b");
    session.drain();

    let (success, _screen) = session.quit();

    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_f2_focus_reaches_tool_focus_and_restores_draft() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": "printf 'TOOL-OUT'" }),
        )),
        Reply::body(text_stream("FIRST-ANSWER")),
        Reply::body(text_stream("DRAFT-ANSWER")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));
    session.send(b"run a tool\r");
    assert!(
        session.wait_for("FIRST-ANSWER", timeout),
        "{:?}",
        session.screen
    );
    assert!(session.wait_for_idle(timeout));
    assert!(
        session.wait_for_visible("Ran 1 command", timeout),
        "the collapsed tool group was missing: {:?}",
        session.text()
    );

    let original_draft = "keep-this-draft";
    session.send(original_draft.as_bytes());
    assert!(session.wait_for_visible(original_draft, timeout));

    // The xterm F2 escape sequence reaches tool focus without editing the draft.
    session.send(b"\x1bOQ");
    assert!(
        session.wait_for_visible("↑↓ move · enter toggle · esc back", timeout),
        "F2 did not reach tool focus: {:?}",
        session.screen
    );
    assert!(
        session
            .visible
            .lines()
            .any(|line| line.contains(original_draft)),
        "F2 edited the draft: {:?}",
        session.visible
    );

    // A lone Esc returns to editing and leaves the draft untouched.
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("↑↓ move · enter toggle · esc back", timeout),
        "Esc did not leave tool focus: {:?}",
        session.text()
    );
    let draft_after_escape = session
        .visible
        .lines()
        .find(|line| line.contains(original_draft))
        .map(|line| {
            let start = line.find(original_draft).expect("draft start");

            line[start..]
                .trim_end()
                .trim_end_matches('▏')
                .trim_end()
                .to_owned()
        })
        .expect("the draft row after Esc");
    assert_eq!(draft_after_escape, original_draft);

    session.send(b"Z\r");
    assert!(
        session.wait_for("DRAFT-ANSWER", timeout),
        "{:?}",
        session.screen
    );

    let requests = server.requests();
    assert_eq!(requests.len(), 3, "{requests:?}");
    let messages = requests[2].body["messages"].as_array().expect("messages");
    let user_texts = messages
        .iter()
        .filter(|message| message["role"] == "user")
        .filter_map(|message| message["content"].as_str())
        .collect::<Vec<_>>();
    let expected = format!("{original_draft}Z");
    assert!(
        user_texts.iter().any(|text| *text == expected),
        "the provider did not receive the untouched draft plus the marker: {user_texts:?}"
    );

    let (success, _screen) = session.quit();
    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_ctrl_o_retries_login_browser_and_expands_transcript() {
    let server = FakeServer::start(vec![
        Reply::body(tool_stream(
            "call-1",
            "bash",
            &serde_json::json!({ "command": "printf 'TOOL-%s' 'OUTPUT-MARKER'" }),
        )),
        Reply::body(text_stream("TOOL-TURN-DONE")),
    ])
    .await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));
    session.send(b"run a tool\r");
    assert!(
        session.wait_for("TOOL-TURN-DONE", timeout),
        "{:?}",
        session.screen
    );
    assert!(session.wait_for_idle(timeout));
    assert!(
        session.wait_for_visible("Ran 1 command", timeout),
        "{:?}",
        session.text()
    );
    assert!(
        !session.text().contains("TOOL-OUTPUT-MARKER"),
        "the tool output was not collapsed: {:?}",
        session.text()
    );

    session.send(b"/login chatgpt\r");
    assert!(
        session.wait_for_visible("auth.openai.com", timeout),
        "the ChatGPT login form never appeared: {:?}",
        session.screen
    );
    let auto_open_deadline = Instant::now() + Duration::from_secs(10);
    while fixture.browser_open_count() < 1 {
        assert!(
            Instant::now() < auto_open_deadline,
            "the ready sign-in link was not auto-opened: {:?}",
            session.screen
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fixture.browser_open_count(), 1);
    session.drain();

    // While the login modal is open Ctrl+O retries the browser and never
    // expands the transcript behind it.
    session.send(b"\x0f");
    let manual_open_deadline = Instant::now() + Duration::from_secs(10);
    while fixture.browser_open_count() < 2 {
        assert!(
            Instant::now() < manual_open_deadline,
            "Ctrl+O while login was open did not open the browser: {:?}",
            session.screen
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fixture.browser_open_count(), 2);
    assert!(
        session.visible.contains("auth.openai.com")
            || session.visible.contains("ctrl+o open browser"),
        "the login modal closed on Ctrl+O: {:?}",
        session.visible
    );
    assert!(
        !session.text().contains("TOOL-OUTPUT-MARKER"),
        "Ctrl+O expanded the transcript underneath the login modal: {:?}",
        session.text()
    );

    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("ctrl+o open browser", timeout),
        "Esc did not close the login modal: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("ChatGPT sign-in was cancelled"),
        "cancelling login became a transcript warning: {:?}",
        session.screen
    );

    // With login closed, Ctrl+O now expands the transcript tool details.
    session.send(b"\x0f");
    assert!(
        session.wait_for_visible("TOOL-OUTPUT-MARKER", timeout),
        "Ctrl+O did not expand the transcript after login closed: {:?}",
        session.text()
    );

    let (success, _screen) = session.quit();
    assert!(success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pty_removed_slash_forms_are_rejected_inline() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::new(&server);
    let mut session = Session::start(&fixture);
    let timeout = Duration::from_secs(20);

    assert!(session.wait_for_ready(timeout));
    assert!(
        session.wait_for_input_ready(timeout),
        "interface did not consume input: {:?}",
        session.screen
    );

    for (input, expected, forbidden) in [
        ("/sessions", "unknown command /sessions", "saved session"),
        ("/process list", "usage: /process", "Processes"),
        ("/skill review", "unknown command /skill", "Skill review"),
    ] {
        session.send(format!("{input}\r").as_bytes());
        assert!(
            session.wait_for_visible(expected, timeout),
            "{input} was not rejected inline: {:?}",
            session.screen
        );
        assert!(
            !session.text().contains(forbidden),
            "{input} opened or rendered {forbidden}: {:?}",
            session.text()
        );
        session.send(b"\x15");
    }

    assert!(
        server.requests().is_empty(),
        "a removed command reached the provider: {:?}",
        server.requests()
    );

    let (success, _screen) = session.quit();
    assert!(success);
}

/// Wait for a state file to contain `needle`, both for async writes landing.
async fn wait_for_file_contains(path: &std::path::Path, needle: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(15);

    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && text.contains(needle)
        {
            return text;
        }

        assert!(
            Instant::now() < deadline,
            "{} never contained {needle:?}: {}",
            path.display(),
            std::fs::read_to_string(path).unwrap_or_default()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_run_onboarding_skips_persists_and_reopens() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::with_config(&server, "");
    let timeout = Duration::from_secs(20);
    let mut session = Session::start_command(fixture.command_without_key());

    assert!(
        session.wait_for_visible("Set up dx", timeout),
        "the unconfigured launch did not open onboarding: {:?}",
        session.screen
    );
    assert!(session.wait_for_visible("Skip for now", timeout));
    for provider in ["ChatGPT", "OpenRouter", "OpenCode Go", "LiteLLM"] {
        assert!(
            session.wait_for_visible(provider, timeout),
            "onboarding did not offer {provider}: {:?}",
            session.screen
        );
    }

    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("Set up dx", timeout),
        "Escape did not skip onboarding: {:?}",
        session.screen
    );
    let onboarding = fixture.home.path().join("state/dx/onboarding.json");
    let document = wait_for_file_contains(&onboarding, "skipped").await;
    assert!(document.contains("skipped"), "{document}");

    let (success, _screen) = session.quit();
    assert!(success);

    let mut again = Session::start_command(fixture.command_without_key());
    assert!(again.wait_for_ready(timeout));
    assert!(
        again.wait_for_input_ready(timeout),
        "the skipped start never reached the composer: {:?}",
        again.screen
    );
    assert!(
        !again.text().contains("Set up dx"),
        "a skipped installation opened onboarding again: {:?}",
        again.text()
    );

    again.send(b"/onboarding\r");
    assert!(
        again.wait_for_visible("Set up dx", timeout),
        "/onboarding did not reopen onboarding: {:?}",
        again.screen
    );
    for _ in 0..4 {
        again.send(b"\x1b[B");
    }
    again.send(b"\r");
    assert!(
        again.wait_for_gone("Set up dx", timeout),
        "selecting Skip for now did not close onboarding: {:?}",
        again.screen
    );
    assert!(again.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onboarding_offers_all_four_sign_in_flows_and_cancel_returns() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::with_config(&server, "");
    let timeout = Duration::from_secs(20);
    let mut session = Session::start_command(fixture.command_without_key());

    assert!(session.wait_for_visible("Set up dx", timeout));
    assert!(session.wait_for_visible("ChatGPT", timeout));

    // ChatGPT is first and already highlighted.
    session.send(b"\r");
    assert!(
        session.wait_for_visible("auth.openai.com", timeout),
        "onboarding did not start ChatGPT sign-in: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("Set up dx"),
        "the login prompt did not cover the onboarding overlay: {:?}",
        session.text()
    );
    session.send(b"\x1b");
    assert!(
        session.wait_for_gone("ctrl+o open browser", timeout),
        "cancelling ChatGPT sign-in did not close the modal: {:?}",
        session.screen
    );
    assert!(session.wait_for_visible("Set up dx", timeout));

    // Walk the remaining providers from OpenRouter (index 1) down in order.
    for (label, prompt) in [
        ("OpenRouter", "API key"),
        ("OpenCode Go", "API key"),
        ("LiteLLM", "Gateway URL"),
    ] {
        session.send(b"\x1b[B\r");
        assert!(
            session.wait_for_gone("Set up dx", timeout),
            "onboarding did not cover itself for {label} sign-in: {:?}",
            session.text()
        );
        assert!(
            session.wait_for_visible(prompt, timeout) && session.wait_for_visible(label, timeout),
            "onboarding did not start {label} sign-in: {:?}",
            session.text()
        );
        session.send(b"\x1b");
        assert!(
            session.wait_for_visible("Set up dx", timeout),
            "cancelling {label} sign-in did not return to onboarding: {:?}",
            session.text()
        );
    }

    session.send(b"\x1b");
    assert!(session.wait_for_gone("Set up dx", timeout));
    let (success, screen) = session.quit();
    assert!(success, "{screen:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onboarding_litellm_sign_in_discovers_models_and_proceeds_to_composer() {
    use std::os::unix::fs::PermissionsExt;

    let server = FakeServer::start(vec![Reply::body(text_stream("ONBOARDED-ANSWER"))]).await;
    let fixture = TuiFixture::with_config(&server, "");
    let timeout = Duration::from_secs(20);
    let mut session = Session::start_command(fixture.command_without_key());

    assert!(session.wait_for_visible("Set up dx", timeout));

    // LiteLLM is the fourth provider.
    session.send(b"\x1b[B\x1b[B\x1b[B\r");
    assert!(
        session.wait_for_visible("Gateway URL", timeout),
        "LiteLLM sign-in did not ask for the gateway URL: {:?}",
        session.screen
    );
    // Blank keeps LITELLM_BASE_URL, which points at the loopback server.
    session.send(b"\r");
    assert!(
        session.wait_for_visible("API key", timeout),
        "LiteLLM sign-in did not ask for the masked key: {:?}",
        session.screen
    );
    session.send(b"onboarding-litellm-secret\r");

    assert!(
        session.wait_for_visible("vendor/test-model", timeout),
        "authenticated onboarding never discovered models: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("Model", timeout),
        "model discovery did not open the model picker: {:?}",
        session.screen
    );
    assert!(
        !session.screen.contains("onboarding-litellm-secret"),
        "the saved key appeared on the terminal: {:?}",
        session.screen
    );

    session.send(b"\r");
    assert!(
        session.wait_for_gone("Search:", timeout),
        "selecting a default model did not close the picker: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("vendor/test-model", timeout),
        "the selected default model did not reach the footer: {:?}",
        session.screen
    );

    let state = fixture.home.path().join("state/dx/onboarding.json");
    let document = wait_for_file_contains(&state, "completed").await;
    assert_eq!(
        std::fs::metadata(&state).unwrap().permissions().mode() & 0o777,
        0o600,
        "onboarding state is not owner-only"
    );
    let _ = document;
    let remembered = fixture.home.path().join("state/dx/last_model.json");
    let remembered = wait_for_file_contains(&remembered, "litellm:vendor/test-model").await;
    assert!(remembered.contains("litellm:vendor/test-model"));
    let auth = fixture.home.path().join("state/dx/auth.json");
    let auth_document = wait_for_file_contains(&auth, "onboarding-litellm-secret").await;
    assert!(auth_document.contains("onboarding-litellm-secret"));
    assert_eq!(
        std::fs::metadata(&auth).unwrap().permissions().mode() & 0o777,
        0o600,
        "the saved credential is not owner-only"
    );
    assert!(
        session.wait_for_gone("Set up dx", timeout),
        "onboarding stayed open after model selection: {:?}",
        session.text()
    );
    assert!(
        session.wait_for_visible("Onboarding complete", timeout),
        "onboarding close left no transcript message: {:?}",
        session.screen
    );

    session.send(b"hello after onboarding\r");
    assert!(
        session.wait_for("ONBOARDED-ANSWER", timeout),
        "the composer did not proceed directly after setup: {:?}",
        session.screen
    );
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    assert_eq!(
        requests[0].body["model"],
        serde_json::json!("vendor/test-model")
    );
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer onboarding-litellm-secret")
    );

    let (success, screen) = session.quit();
    assert!(success, "{screen:?}");
    assert!(!screen.contains("onboarding-litellm-secret"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resumed_tui_bypasses_onboarding_even_when_unconfigured() {
    let server = FakeServer::start(vec![Reply::body(text_stream("RESUME-BYPASS-ANSWER"))]).await;
    let fixture = TuiFixture::new(&server);
    let timeout = Duration::from_secs(20);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(timeout));
    session.send(b"RESUME-BYPASS-PROMPT\r");
    assert!(session.wait_for("RESUME-BYPASS-ANSWER", timeout));
    let id = single_session_id(&fixture);
    assert!(session.quit().0);

    // The installation now looks unconfigured: no model, no credentials.
    std::fs::write(fixture.project.path().join(".dx/config.toml"), "").expect("clear config");
    let mut command = fixture.command_without_key();
    command.arg("--resume");
    command.arg(&id);
    let mut resumed = Session::start_command(command);

    assert!(resumed.wait_for_ready(timeout));
    assert!(
        resumed.wait_for_visible("RESUME-BYPASS-PROMPT", timeout),
        "the resumed session did not restore its transcript: {:?}",
        resumed.screen
    );
    resumed.drain();
    assert!(
        !resumed.text().contains("Set up dx"),
        "resuming a session opened onboarding: {:?}",
        resumed.text()
    );
    assert!(resumed.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn configured_tui_never_opens_onboarding() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::new(&server);
    let timeout = Duration::from_secs(20);
    let mut session = Session::start(&fixture);

    assert!(session.wait_for_ready(timeout));
    assert!(
        session.wait_for_input_ready(timeout),
        "the configured interface never reached the composer: {:?}",
        session.screen
    );
    assert!(
        !session.text().contains("Set up dx"),
        "a configured installation opened onboarding: {:?}",
        session.text()
    );
    assert!(session.quit().0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn non_interactive_launch_does_not_create_onboarding_state() {
    let server = FakeServer::start(Vec::new()).await;
    let fixture = TuiFixture::with_config(&server, "");
    let mut command = fixture.cli_command();

    for variable in [
        "LITELLM_API_KEY",
        "OPENROUTER_API_KEY",
        "OPENCODE_GO_API_KEY",
        "OPENAI_API_KEY",
    ] {
        command.env_remove(variable);
    }

    let output = command.output().expect("run bare dx without a terminal");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("needs a terminal"), "{stderr}");
    assert!(
        !fixture
            .home
            .path()
            .join("state/dx/onboarding.json")
            .exists(),
        "a non-interactive launch recorded onboarding state"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn onboarding_authenticated_skip_reopen_reaches_models_without_reauthentication() {
    let server = FakeServer::start(vec![Reply::body(text_stream("REOPENED-ANSWER"))]).await;
    let fixture = TuiFixture::with_config(&server, "");
    let timeout = Duration::from_secs(20);
    let mut session = Session::start_command(fixture.command_without_key());

    assert!(session.wait_for_visible("Set up dx", timeout));
    session.send(b"\x1b[B\x1b[B\x1b[B\r");
    assert!(session.wait_for_visible("Gateway URL", timeout));
    session.send(b"\r");
    assert!(session.wait_for_visible("API key", timeout));
    session.send(b"reopen-litellm-secret\r");
    assert!(
        session.wait_for_visible("vendor/test-model", timeout),
        "authenticated setup never discovered models: {:?}",
        session.screen
    );

    // Skip at the model picker, leaving a saved credential but no default.
    session.send(b"\x1b");
    assert!(session.wait_for_gone("Search:", timeout));
    let onboarding = fixture.home.path().join("state/dx/onboarding.json");
    wait_for_file_contains(&onboarding, "skipped").await;
    assert!(
        session.wait_for_visible("/onboarding reopens", timeout),
        "the post-skip reopening hint was not visible: {:?}",
        session.screen
    );

    session.send(b"\r"); // ensure no stray state from the picker
    session.send(b"\x15"); // clear whatever entered the composer
    session.send(b"/onboarding\r");
    assert!(
        session.wait_for_visible("Continue with current sign-in", timeout),
        "reopening did not offer the authenticated continue row: {:?}",
        session.screen
    );
    assert!(
        session.wait_for_visible("OpenRouter", timeout)
            && session.wait_for_visible("Skip for now", timeout),
        "reopening lost provider choices: {:?}",
        session.screen
    );

    // The default row continues with the saved credential, without reauth.
    session.send(b"\r");
    assert!(
        session.wait_for_visible("vendor/test-model", timeout),
        "continuing with the saved account did not reach model discovery: {:?}",
        session.screen
    );
    assert!(
        !session.visible.contains("Gateway URL") && !session.visible.contains("API key"),
        "model discovery asked for credentials again: {:?}",
        session.visible
    );
    session.send(b"\r");
    assert!(session.wait_for_gone("Search:", timeout));
    assert!(session.wait_for_visible("vendor/test-model", timeout));
    wait_for_file_contains(&onboarding, "completed").await;
    let remembered = fixture.home.path().join("state/dx/last_model.json");
    wait_for_file_contains(&remembered, "litellm:vendor/test-model").await;

    // The model is persisted before the TUI leaves SelectingModel and accepts input.
    assert!(
        session.wait_for_visible("Onboarding complete", timeout),
        "onboarding did not finish after authenticated reopen: {:?}",
        session.text()
    );

    session.send(b"hello after reopen\r");
    assert!(
        session.wait_for("REOPENED-ANSWER", timeout),
        "the composer did not run after authenticated reopen: {:?}",
        session.screen
    );
    assert_eq!(server.requests().len(), 1, "{:?}", server.requests());
    assert!(!session.screen.contains("reopen-litellm-secret"));
    assert!(session.quit().0);
}
