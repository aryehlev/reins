//! The Rust port of the Go package `example.com/ini` (`go/ini` in this repository).
//!
//! This is the starting point of the migration: the command `inidump` (`src/main.rs`) and the
//! interface it calls exist, the parser does not. `render` must behave exactly like the Go
//! command for every input: the same canonical text for a document that parses, and the same
//! `line N: message` for one that does not. Until the package is ported, every input is
//! reported as not ported, which the parity check counts as a mismatch.

/// Parses an INI document and writes it in the canonical form of the Go command `inidump`, or
/// returns the parse error as `line N: message`.
pub fn render(data: &[u8]) -> Result<String, String> {
    let _ = data;
    Err("line 0: the Go package has not been ported to Rust yet".to_owned())
}
