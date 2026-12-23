//! Every published package carries the licence text: crates, the Go module, the Python and npm packages
//! each pack only their own directory, so each directory holds a copy of the root `LICENSE`. This test
//! fails when a copy is missing or differs from the root file.

use std::fs;
use std::path::Path;

/// Directories that are packaged on their own (docs/releasing.md, section 2).
const PACKAGES: &[&str] = &[
    "protocol",
    "core",
    "adapters/models",
    "adapters/tools",
    "adapters/sqlite",
    "adapters/mcp",
    "adapters/lsp",
    "coding",
    "runtime",
    "sys",
    "bindings/go",
    "bindings/python",
    "bindings/typescript",
];

#[test]
fn every_package_carries_the_root_licence() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let licence = fs::read(root.join("LICENSE")).expect("the root LICENSE");
    assert!(
        licence.starts_with(b"\n                                 Apache License\n"),
        "the root LICENSE is the Apache License 2.0 text"
    );
    for package in PACKAGES {
        let copy = root.join(package).join("LICENSE");
        let bytes = fs::read(&copy).unwrap_or_else(|err| panic!("{}: {err}", copy.display()));
        assert!(
            bytes == licence,
            "{} differs from the root LICENSE",
            copy.display()
        );
    }
}
