//! One tray per session: a Unix socket in `$XDG_RUNTIME_DIR`.
//!
//! The first `fts-patchbay --tray` binds it and listens; a later launch
//! connects, writes one line ([`Ask`]) and ends. A plain `fts-patchbay`
//! asks the running tray to open its window instead of opening a second
//! one. A socket file nobody listens on (the tray crashed) is removed and
//! taken.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::Duration;

/// What a later launch asks of the running tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    /// Open (or raise) the window.
    Show,
    /// Nothing: a second tray launch (a login race) just ends.
    Nothing,
}

impl Ask {
    const fn word(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Nothing => "nothing",
        }
    }

    fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "show" => Some(Self::Show),
            "nothing" => Some(Self::Nothing),
            _ => None,
        }
    }
}

/// The socket's path: `$XDG_RUNTIME_DIR/fts-patchbay-tray.sock`, else the
/// temp dir with the user's id in the name.
#[must_use]
pub fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map_or_else(
        || {
            // SAFETY: getuid has no preconditions and cannot fail.
            let uid = unsafe { libc_getuid() };
            std::env::temp_dir().join(format!("fts-patchbay-tray-{uid}.sock"))
        },
        |dir| PathBuf::from(dir).join("fts-patchbay-tray.sock"),
    )
}

unsafe extern "C" {
    #[link_name = "getuid"]
    fn libc_getuid() -> u32;
}

/// Hands `ask` to a running tray; whether one took it.
#[must_use]
pub fn hand_off(ask: Ask) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path()) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    writeln!(stream, "{}", ask.word()).is_ok()
}

/// Becomes the session's one tray: binds the socket (taking over a stale
/// one) and calls `heard` for every ask a later launch sends, on a thread
/// of its own.
///
/// # Errors
/// Another tray holds the socket, or it could not be bound.
pub fn claim(heard: impl Fn(Ask) + Send + 'static) -> Result<(), String> {
    let path = socket_path();
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            if UnixStream::connect(&path).is_ok() {
                return Err(format!("a Patchbay tray is running ({})", path.display()));
            }
            // Left by a tray that died: take it.
            std::fs::remove_file(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            UnixListener::bind(&path).map_err(|e| format!("{}: {e}", path.display()))?
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    std::thread::Builder::new()
        .name("patchbay-tray-instance".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut line = String::new();
                if BufReader::new(stream).read_line(&mut line).is_ok() {
                    match Ask::parse(&line) {
                        Some(ask) => heard(ask),
                        None => {
                            tracing::debug!(line = %line.trim(), "patchbay tray: unknown hand-off")
                        }
                    }
                }
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Ask;

    #[test]
    fn asks_round_trip_as_words() {
        for ask in [Ask::Show, Ask::Nothing] {
            assert_eq!(Ask::parse(&format!("{}\n", ask.word())), Some(ask));
        }
        assert_eq!(Ask::parse("quit"), None);
    }
}
