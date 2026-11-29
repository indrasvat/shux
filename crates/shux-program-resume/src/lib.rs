//! shux-program-resume — the OSC 7577 Program Resume Protocol, rev 0.5.
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-resume>.
//!
//! Pure protocol logic with no I/O: [`wire::decode`] turns the exact bytes of
//! one report body into an [`Outcome`]. The mac and the time are checked on the
//! received bytes before anything is decoded, so a report that fails either is
//! [`Outcome::Ignore`]d and can never touch a record.

pub mod claude;
pub mod rule;
pub mod wire;

pub use rule::{Arity, Flag, FlagAction, Rule, Untrusted};
pub use wire::{Action, IgnoreReason, Outcome, RejectReason, Report, decode, encode};
