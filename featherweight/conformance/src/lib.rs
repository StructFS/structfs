//! Isotope conformance checks for Block authors, run on the Featherweight
//! runtime.
//!
//! [`split`] checks a turn-driven guest's **split invariance**
//! ([spec 16](https://github.com/StructFS/structfs/blob/main/isotope/spec/16-turns-and-checkpoints.md),
//! *Continuation and split invariance*): that ending a turn early, at any
//! count in any declared unit, and continuing, reaches the same operations
//! and the same state as the turn not split. It is the Block's obligation,
//! and the one a replay cannot check: which side of a split an operation
//! stamped exactly at the split's count falls on (spec 16, *Seek to a
//! unit*, *What is not checked*). `fw check split` runs it from the
//! command line.
//!
//! The host half of the conformance kit (fixture guests, expected
//! transcripts and checkpoints, and the case index `kit.json` any host
//! runs) ships in `featherweight-runtime`'s `tests/fixtures`; spec 16's
//! *Conformance* section describes its case format.

pub mod split;

pub use split::{CheckError, Divergence, Point, Report, SplitCheck, Via};
