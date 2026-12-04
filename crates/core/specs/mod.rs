//! Executable specifications for `Core`.
//!
//! One Rust file per capability for the deterministic scenarios.
//! `bitcoin_header_validation.rs` holds the HDR rule scenarios;
//! `bitcoin_header_chain.rs` holds the BTC chain scenarios;
//! `bitcoin_finality.rs` holds the Bitcoin finality scenarios; and
//! `rootstock_checkpoints.rs` holds the RSK checkpoint scenarios.
//!
//! `state_machine/` holds the layer-1 reference model (`model.rs`), the seeded
//! histories (`history.rs`), the transition generators (`actions.rs`), the
//! machine wiring (`machine.rs`), the SUT and invariants (`oracle.rs`) and the
//! generator-coverage guard (`coverage.rs`). `support.rs` holds the
//! synthetic-chain fixtures and the submit helpers.
//!
//! Requirement IDs in the Rust comments point at the OpenSpec capability or at
//! `specs/rootstock-checkpoints.md`. The `I.x` labels in `state_machine/` are
//! local to that directory.

mod bitcoin_finality;
mod bitcoin_header_chain;
mod bitcoin_header_validation;
mod rootstock_checkpoints;
mod state_machine;
mod support;
