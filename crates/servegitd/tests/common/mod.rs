use std::path::{Path, PathBuf};
use std::process::Command;

/// The program `sg`. `cargo test` does not build it for the tests of another package. `SERVEGIT_TEST_SG` names one that
/// is built already, as the static one of a release.
pub fn sg_program() -> PathBuf {
    if let Some(built) = std::env::var_os("SERVEGIT_TEST_SG") {
        return built.into();
    }
    let target = Path::new(env!("CARGO_BIN_EXE_servegitd")).ancestors().nth(2).unwrap();
    let built = Command::new(env!("CARGO"))
        .args(["build", "-q", "-p", "sg", "--target-dir"])
        .arg(target)
        .status()
        .unwrap();
    assert!(built.success());
    target.join("debug/sg")
}
