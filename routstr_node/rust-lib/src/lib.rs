//! `routstr_node`: a Routstr node as a Logos module (ADR 0001). The engine holds the protocol,
//! the prices, the slots and the payment state; the Logos wiring (HTTP server, AI Gateway,
//! Cashu mint calls) comes separately.
pub mod engine;
