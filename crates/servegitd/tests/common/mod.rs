use std::path::{Path, PathBuf};
use std::process::Command;

/// The program `sg`. `cargo test` does not build it for the tests of another package.
pub fn sg_program() -> PathBuf {
    let target = Path::new(env!("CARGO_BIN_EXE_servegitd")).ancestors().nth(2).unwrap();
    let built = Command::new(env!("CARGO"))
        .args(["build", "-q", "-p", "sg", "--target-dir"])
        .arg(target)
        .status()
        .unwrap();
    assert!(built.success());
    target.join("debug/sg")
}
