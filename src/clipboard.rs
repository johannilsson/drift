//! Copying to the system clipboard.

use std::io::{self, Write, stdout};
use std::process::{Command, Stdio};

use crossterm::clipboard::CopyToClipboard;
use crossterm::execute;

/// Copies with macOS's `pbcopy`, since Terminal.app doesn't take the escape
/// code used elsewhere: OSC 52, which also works over ssh. Terminals don't
/// answer it, so one without support is not reported.
pub fn copy(text: &str) -> io::Result<()> {
    if cfg!(target_os = "macos") && pbcopy(text).is_ok_and(|copied| copied) {
        return Ok(());
    }
    execute!(stdout(), CopyToClipboard::to_clipboard_from(text))
}

/// Whether `pbcopy` took the text.
fn pbcopy(text: &str) -> io::Result<bool> {
    let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn()?;
    let mut stdin = child.stdin.take().expect("stdin was set to a pipe");
    stdin.write_all(text.as_bytes())?;
    // pbcopy reads until its input ends.
    drop(stdin);
    Ok(child.wait()?.success())
}
