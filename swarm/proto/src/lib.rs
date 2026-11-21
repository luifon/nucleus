//! The takeover half's shared parts (ADR-049 §2, packages S1 and S2): the
//! report a node sends to the decider and the answer the decider signs
//! ([`wire`]), Ed25519 keys and signatures ([`keys`]), the clock that counts
//! sleep and the boot identity ([`clock`]), and the duration grammar of the
//! settings ([`duration`]).
//!
//! This crate is used by nucleus-core and by the decider binary
//! (`decider/`), which must not carry nucleus-core onto the public machine
//! (decision D-S1.1). It holds no database, session or settings code.

pub mod clock;
pub mod duration;
pub mod keys;
pub mod wire;

pub mod push;
