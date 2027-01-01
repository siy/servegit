pub mod error;
pub mod status;
pub mod types;
pub mod validation;

/// What `--version` says after the name of the program.
pub const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("SERVEGIT_COMMIT"), ")");

pub use error::{ApiErrorBody, ApiErrorEnvelope, ErrorCode};
pub use types::*;
pub use validation::*;
