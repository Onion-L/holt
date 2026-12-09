//! Antigravity-specific machinery (tech-design §3.2): runtime selection,
//! managed releases, per-instance profiles, auth, dynamic model catalog,
//! native sessions, and the external Turn executor. The generic ACP wire
//! lives in `holt-acp`; everything Antigravity-shaped lives here.

pub mod auth;
pub mod auth_ops;
pub mod catalog;
pub mod completion;
pub mod execute;
pub mod operations;
pub mod profile;
pub mod release;
pub mod runtime;
pub mod session;
