//! shux-program-resume — the OSC 7577 Program Resume Protocol, rev 0.5.
//!
//! Spec: <https://www.superlogical.com/rex/docs/build/program-resume>.
//!
//! Pure protocol logic with no I/O: [`wire::decode`] turns the exact bytes of
//! one report body into an [`Outcome`]. The mac and the time are checked on the
//! received bytes before anything is decoded, so a report that fails either is
//! [`Outcome::Ignore`]d and can never touch a record.

pub mod agents;
pub mod claude;
pub mod rule;
pub mod wire;

pub use rule::{Arity, Flag, FlagAction, Rule, Untrusted};

/// The names of the rules shux ships.
pub const BUILTIN: [&str; 4] = ["claude", "codex", "grok", "agy"];

/// A built-in rule by name.
pub fn builtin(name: &str) -> Option<Rule> {
    match name {
        "claude" => Some(claude::rule()),
        "codex" => Some(agents::codex()),
        "grok" => Some(agents::grok()),
        "agy" => Some(agents::agy()),
        _ => None,
    }
}
pub use wire::{Action, IgnoreReason, Outcome, RejectReason, Report, decode, encode};
