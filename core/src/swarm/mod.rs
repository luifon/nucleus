//! The takeover half on a node (ADR-049 §2): the wire types shared with the
//! decider ([`wire`], package S1).
//!
//! The decider itself is the `nucleus-decider` binary (`decider/`); the
//! shared types live in the `swarm-proto` crate so that the decider carries
//! nothing of nucleus-core.

pub mod wire;
