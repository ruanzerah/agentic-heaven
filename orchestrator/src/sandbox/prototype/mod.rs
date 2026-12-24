//! Landlock + seccomp + unique-identity CI launcher prototype.
//!
//! Test-only prototype code; not compiled into production builds.

pub(super) mod identity;
pub(super) mod landlock_policy;
pub(super) mod launcher;
pub(super) mod seccomp;
pub(super) mod test_support;
#[cfg(test)]
mod tests;
