//! `inidump FILE`: the Rust counterpart of the Go command `inidump`. It parses the INI file and
//! writes it in canonical form to standard output. A document that does not parse is reported
//! on standard output as `error: line N: message` with exit status 1; a file that cannot be
//! read exits with 2.

use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("usage: inidump FILE");
        return ExitCode::from(2);
    };
    let data = match std::fs::read(&path) {
        Ok(data) => data,
        Err(error) => {
            eprintln!("inidump: {error}");
            return ExitCode::from(2);
        }
    };
    let (text, status) = match ini::render(&data) {
        Ok(text) => (text, ExitCode::SUCCESS),
        Err(message) => (format!("error: {message}\n"), ExitCode::from(1)),
    };
    let mut stdout = std::io::stdout().lock();
    if stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
        .is_err()
    {
        return ExitCode::from(2);
    }
    status
}
