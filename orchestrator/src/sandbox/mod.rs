//! Self-contained CI sandbox (Landlock, seccomp and a unique run identity).
//!
//! Only the capability probe exists in production builds. The launcher
//! prototype is compiled exclusively for tests and has no caller outside them.

pub mod probe;

#[cfg(test)]
mod prototype;
