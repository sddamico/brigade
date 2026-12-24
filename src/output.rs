//! What brigade prints. `println!` and `eprintln!` panic when they can't
//! write, as into a pipe whose reader has left or onto a full disk.

use brigade_backend::runs::{Warned, Warning};
use std::fmt::Display;
use std::io::{self, ErrorKind, Write};

/// `text` to stdout. A reader that left early (`brigade runs | head -1`) has
/// what it wanted; any other failure means the caller didn't get its answer.
pub fn print(text: impl Display) -> Result<(), String> {
    let mut stdout = io::stdout().lock();
    match write!(stdout, "{text}").and_then(|()| stdout.flush()) {
        Err(error) if error.kind() != ErrorKind::BrokenPipe => Err(format!("can't write to stdout: {error}")),
        _ => Ok(()),
    }
}

/// `text` to stderr.
pub fn say(text: impl Display) {
    #[expect(
        clippy::let_underscore_must_use,
        reason = "there's nowhere left to say that stderr can't be written, and a run mustn't end over it"
    )]
    let _ = write!(io::stderr().lock(), "{text}");
}

/// A line on stderr for `warning`.
pub fn warn(warning: &Warning) {
    say(format_args!("brigade: {warning}\n"));
}

/// What `warned` came to, once its warnings are on stderr.
pub fn heed<T>(warned: Warned<T>) -> T {
    warned.warnings.iter().for_each(warn);
    warned.value
}
