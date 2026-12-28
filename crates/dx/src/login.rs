//! Interactive and piped CLI credential entry.
use dx_core::Secret;
use dx_http::ProxyPolicy;
use dx_session::auth::{self, AuthError, MAX_API_KEY_LEN};
use dx_session::browser::open_browser;
use dx_session::chatgpt_auth::{Error, MAX_CALLBACK, begin};
use std::path::{Path, PathBuf};
use tokio::sync::mpsc;

/// Read one API key without echoing it.
///
/// A terminal gets the same masked prompt as `/login <provider>`: nothing typed
/// appears on screen, and Escape or Ctrl-C cancel. Any other stdin is read as
/// one line, which is how a headless `dx login <route>` is fed. Either way the
/// key never enters argv, the environment, a log line, or the terminal.
pub fn masked_api_key(provider: &'static str) -> Result<Secret, AuthError> {
    use std::io::IsTerminal;

    if std::io::stdin().is_terminal() {
        masked_terminal_key(provider)
    } else {
        stdin_api_key()
    }
}

/// Read one line from stdin for a login that has no terminal to prompt on.
///
/// The newline comes off and the line moves into the secret, so this keeps no
/// second copy of the key.
fn stdin_api_key() -> Result<Secret, AuthError> {
    use std::io::{BufRead, Read};

    // Bounded before the read: a login fed a stream instead of a line stops at
    // the longest key `validate_api_key` accepts (plus CRLF).
    const READ_LIMIT: usize = MAX_API_KEY_LEN + 2;
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .take(READ_LIMIT as u64)
        .read_line(&mut line)
        .map_err(|source| AuthError::Read {
            path: PathBuf::from("stdin"),
            source,
        })?;

    if read == 0 {
        return Err(AuthError::InvalidKey);
    }

    // Reaching the bound without a newline means more input may be unread;
    // trimming a truncated line could accept a prefix of an oversized key.
    if read == READ_LIMIT && !line.ends_with('\n') {
        return Err(AuthError::KeyTooLong);
    }

    let end = line.trim_end_matches(&['\r', '\n'][..]).len();
    line.truncate(end);

    if line.trim().is_empty() {
        return Err(AuthError::InvalidKey);
    }

    Ok(Secret::new(line))
}

/// Read one API key from an interactive terminal without echoing it.
fn masked_terminal_key(provider: &'static str) -> Result<Secret, AuthError> {
    use crossterm::event::{
        DisableBracketedPaste, EnableBracketedPaste, Event, KeyCode, KeyEventKind, KeyModifiers,
        read,
    };
    use crossterm::execute;
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use std::io::Write;

    let label =
        crate::providers::Route::from_id(provider).map_or(provider, crate::providers::Route::label);

    struct RawMode;
    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = execute!(std::io::stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
        }
    }

    // Echo goes off before the prompt exists, so no keystroke can be echoed
    // between the prompt appearing and the read loop starting.
    enable_raw_mode().map_err(|_| AuthError::Terminal)?;
    let _raw = RawMode;
    execute!(std::io::stdout(), EnableBracketedPaste).map_err(|_| AuthError::Terminal)?;
    print!("API key for {label} (hidden): ");

    std::io::stdout()
        .flush()
        .map_err(|source| AuthError::Write {
            path: PathBuf::from("stdout"),
            source,
        })?;
    let mut key = Secret::default();
    let result = loop {
        match read() {
            Ok(Event::Key(key_event)) if key_event.kind == KeyEventKind::Press => {
                match key_event.code {
                    KeyCode::Enter if !key.expose().trim().is_empty() => {
                        break Ok(std::mem::take(&mut key));
                    }
                    KeyCode::Esc => break Err(AuthError::Cancelled),
                    KeyCode::Char('c') if key_event.modifiers.contains(KeyModifiers::CONTROL) => {
                        break Err(AuthError::Cancelled);
                    }
                    KeyCode::Backspace => {
                        key.pop();
                    }
                    KeyCode::Char(character)
                        if !key_event.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        key.push_str(character.encode_utf8(&mut [0; 4]));
                    }
                    _ => {}
                }
            }
            Ok(Event::Paste(value)) => key.push_str(&value),
            Ok(_) => {}
            Err(_) => break Err(AuthError::Terminal),
        }
    };
    drop(_raw);
    println!();

    result
}

/// Normalize one LiteLLM gateway URL for storage.
fn normalized_litellm_url(raw: &str) -> Result<String, String> {
    dx_litellm::url::LiteLlmUrl::parse(raw)
        .map(|url| url.canonical())
        .map_err(|error| error.to_string())
}

/// Longest URL the interactive prompt accepts, matching the API key bound.
const MAX_URL_LEN: usize = 4096;

/// Save a LiteLLM API key, and optionally its gateway URL, from the command
/// line.
///
/// A terminal is prompted for the URL first (blank keeps the current effective
/// URL and stores nothing new) and then for the masked key. `--url` skips the
/// URL prompt and stores the normalized URL beside the key. Piped stdin reads
/// only the key; the URL then stays whatever `LITELLM_BASE_URL`, a saved URL,
/// configuration or the default resolves to.
pub fn litellm_login(
    path: &Path,
    url: Option<&str>,
    current_url: &str,
) -> Result<auth::LiteLlmStored, String> {
    use std::io::{BufRead, IsTerminal, Read, Write};

    let typed_url = match url {
        Some(raw) => Some(normalized_litellm_url(raw)?),
        None if std::io::stdin().is_terminal() => {
            print!("LiteLLM URL [{current_url}]: ");

            std::io::stdout()
                .flush()
                .map_err(|error| error.to_string())?;

            // Bound the read so a pasted stream cannot grow unbounded before
            // the URL is validated.
            let mut line = String::new();

            std::io::stdin()
                .lock()
                .take(MAX_URL_LEN as u64 + 1)
                .read_line(&mut line)
                .map_err(|error| error.to_string())?;

            if line.len() > MAX_URL_LEN {
                return Err(format!(
                    "the LiteLLM URL is longer than {MAX_URL_LEN} bytes"
                ));
            }

            let trimmed = line.trim();

            if trimmed.is_empty() {
                None
            } else {
                Some(normalized_litellm_url(trimmed)?)
            }
        }
        None => None,
    };

    let key = masked_api_key(dx_session::providers::LITELLM).map_err(|error| error.to_string())?;
    let key = auth::validate_api_key(key.expose()).map_err(|error| error.to_string())?;

    auth::save_litellm(path, key, typed_url.as_deref()).map_err(|error| error.to_string())
}

pub async fn terminal_login(path: PathBuf, proxy: &ProxyPolicy) -> Result<(), Error> {
    use crossterm::{
        event::{DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyEventKind},
        execute,
        terminal::{disable_raw_mode, enable_raw_mode},
    };
    use futures_util::StreamExt;
    use std::io::{IsTerminal, stdout};

    if !std::io::stdin().is_terminal() || !stdout().is_terminal() {
        return Err(Error::Terminal);
    }
    struct Terminal;
    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = execute!(stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
        }
    }
    enable_raw_mode().map_err(|_| Error::Terminal)?;
    let _terminal = Terminal;
    execute!(stdout(), EnableBracketedPaste).map_err(|_| Error::Terminal)?;
    let attempt = begin(path.clone()).await?;
    let url = attempt.url.to_string();
    print!(
        "Continue with ChatGPT\r\n{url}\r\nCtrl+O: open browser · Paste the full callback URL (hidden) then press Enter · Esc: cancel\r\n"
    );
    std::io::Write::flush(&mut stdout()).map_err(|_| Error::Terminal)?;
    let (paste, receive) = mpsc::channel(1);
    let finish = attempt.finish(path, receive, proxy);
    tokio::pin!(finish);
    let mut input = Secret::default();
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            result = &mut finish => return result,
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                    match press(&key, &mut input) {
                        KeyAction::Cancel => return Err(Error::Cancelled),
                        KeyAction::Browser => launch_browser(&url).await,
                        KeyAction::Paste => {
                            let _ = paste.try_send(std::mem::take(&mut input));
                        }
                        KeyAction::Ignore => {}
                    }
                }
                Some(Ok(Event::Paste(value))) => push_bounded(&mut input, &value),
                Some(Ok(_)) => {}
                _ => return Err(Error::Terminal),
            }
        }
    }
}

/// What one key press asks the terminal sign-in to do.
enum KeyAction {
    Cancel,
    Browser,
    Paste,
    Ignore,
}

/// Apply one key press to the hidden callback buffer.
fn press(key: &crossterm::event::KeyEvent, input: &mut Secret) -> KeyAction {
    use crossterm::event::{KeyCode, KeyModifiers};

    let control = key.modifiers.contains(KeyModifiers::CONTROL);

    match key.code {
        KeyCode::Esc => KeyAction::Cancel,
        KeyCode::Char('c') if control => KeyAction::Cancel,
        KeyCode::Char('o') if control => KeyAction::Browser,
        KeyCode::Enter if !input.expose().is_empty() => KeyAction::Paste,
        KeyCode::Backspace => {
            input.pop();

            KeyAction::Ignore
        }
        KeyCode::Char(ch) if !control => {
            let mut buffer = [0; 4];
            push_bounded(input, ch.encode_utf8(&mut buffer));

            KeyAction::Ignore
        }
        _ => KeyAction::Ignore,
    }
}

/// Append text while the callback buffer still has room for it.
fn push_bounded(input: &mut Secret, text: &str) {
    if input.expose().len() + text.len() <= MAX_CALLBACK {
        input.push_str(text);
    }
}

/// Open the sign-in link, telling the terminal when no helper is available.
async fn launch_browser(url: &str) {
    if open_browser(url).await.is_err() {
        println!("could not launch the browser; open the sign-in link manually.\r");
    }
}
