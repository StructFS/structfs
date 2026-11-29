//! Featherweight: a strawman Isotope runtime.
//!
//! Blocks are pico-processes whose entire world is StructFS reads and
//! writes; assemblies compose them with capability wiring. See
//! `featherweight-runtime` for the runtime library and the `fw` binary
//! for the CLI (`fw shell`, `fw run <assembly>`).
//!
//! This crate's library holds what the CLI grants beyond the runtime: the
//! [`network`] it provides as the `$net` import.

pub mod network;
