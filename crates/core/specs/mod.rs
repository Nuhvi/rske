//! Executable specifications for `Core`.
//!
//! One Rust file per capability for the deterministic scenarios.
//! `bitcoin_header_validation.rs` holds the HDR rule scenarios;
//! `bitcoin_header_chain.rs` holds the BTC chain scenarios;
//! `bitcoin_finality.rs` holds the Bitcoin finality scenarios; and
//! `rootstock_checkpoints.rs` holds the RSK checkpoint scenarios.
//!
//! `state_machine.rs` holds the shared reference model and the generated
//! Bitcoin machine. `support.rs` holds the synthetic-chain fixtures and
//! the submit helpers.
//!
//! Requirement IDs in the Rust comments point at the OpenSpec capability or at
//! the machine clauses in the repository-root `specs/` documents.

mod bitcoin_finality;
mod bitcoin_header_chain;
mod bitcoin_header_validation;
mod rootstock_checkpoints;
mod state_machine;
mod support;
