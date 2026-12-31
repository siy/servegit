//! What the documentation lists is what the code has: routes, events, commands with their flags, settings.
use std::process::Command;

#[test]
fn the_docs_and_the_code_are_in_step() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/check-docs.py");
    let out = Command::new("python3").args(["-B", script]).output().unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}
