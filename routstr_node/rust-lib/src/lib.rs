//! `routstr_node`: REFERENCE ONLY, not built or shipped. ADR 0001 proposed a Routstr node as a
//! Logos module; ADR 0002 superseded it: a node runs routstr-core unchanged, with AI Gateway in
//! front of local models. This engine stays as a record of what a Routstr client may rely on
//! (prices, busy before payment, one use per token, change and refunds), and as a test bed.
pub mod engine;
