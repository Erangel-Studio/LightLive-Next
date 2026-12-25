//! Pure deterministic Room State Machine, RemoteGuard (7 hard security invariants),
//! Ephemeral Chat LRU Store (<=200 msgs / <=50 imgs / <=150 MiB), and Sanitized Diagnostics.
//! Strictly zero OS, network, or async runtime dependencies.

pub mod chat_store;
pub mod diag;
pub mod remote_guard;
pub mod state;

pub use chat_store::{ChatStore, ImageReadResult, StoredImage};
pub use diag::{audit_and_redact, export_sanitized_json, SensitiveSecrets};
pub use remote_guard::{
    GuardAction, GuardStatus, ReleaseAction, RemoteGuard, RevokeReason,
};
pub use state::RoomSession;
