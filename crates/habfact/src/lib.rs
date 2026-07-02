//! `habfact` — the `HabitatSpec` v1 environment compiler core (S1009146
//! HF-P0/P2).
//!
//! `habfact` turns a declarative `HabitatSpec` document (TOML or JSON) into
//! a validated environment plan. This crate is the **core**: parsing
//! ([`m1_spec`]) and law ([`m2_validate`]). It compiles environments, not
//! code (the wright pipeline compiles code; `habfact` never touches it).
//!
//! # Two-layer contract
//!
//! * [`m1_spec`] owns the **grammar**: a closed struct tree (every section
//!   is `deny_unknown_fields`) that both TOML and JSON deserialize into.
//!   Anything the grammar forbids structurally — an unknown field, a
//!   missing required field, an enum value outside its catalog — refuses
//!   right here, at parse time.
//! * [`m2_validate`] owns the **law**: everything the type system cannot
//!   express — pattern-shaped strings (hand-rolled, no `regex` dependency),
//!   cardinality minimums, role-conditional pane requirements, and the two
//!   referential laws (persona genome resolution, installed-wasm
//!   resolution) plus habitat lineage acyclicity across a catalog.
//!
//! Both layers are **fail-closed**: a caller gets every violation in one
//! pass, never just the first.
//!
//! Grammar + law reference: `loom-dependencies/schemas/habitat-spec.schema.json`
//! and `ai_docs/plugin-plans/TRIAD_HABITAT_FACTORY_SPEC_S1009146.md` §3.

#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used)]
#![warn(missing_docs)]

pub mod m1_spec;
pub mod m2_validate;
pub mod m3_emit;
pub mod m4_catalog;
