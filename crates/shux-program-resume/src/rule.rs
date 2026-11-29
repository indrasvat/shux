//! Trust rules: whether a reported resume command may run without asking,
//! and the command that runs instead.
//!
//! The command is rebuilt from the rule and the program's real launch argv,
//! never replayed from the report: the report contributes only the session
//! id the rule's pattern extracts.

/// How many values a flag takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arity {
    None,
    /// The next argument, even one that starts with `-`.
    One,
    /// The next argument unless it starts with `-`.
    Optional,
    /// Every argument up to the next one that starts with `-`.
    Many,
}

/// Whether a flag the program was started with comes back on resume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlagAction {
    Keep,
    Drop,
    /// A program started with it is not resumed.
    Refuse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flag {
    pub names: &'static [&'static str],
    pub arity: Arity,
    pub action: FlagAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// The program, by the basename of `argv[0]`.
    pub program: &'static str,
    /// The flag that takes the session id: the command is `program <flag> <uuid>`.
    pub resume_flag: &'static str,
    pub flags: Vec<Flag>,
    /// A first plain argument from this list means there is no session to resume.
    pub except: &'static [&'static str],
    /// The program parses flags as Go's flag package does: `-name` is `--name`.
    pub go_flags: bool,
}

/// Why a record is not resumed. The names match Rex's `untrusted_reason`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Untrusted {
    NoRule,
    ProgramDiffers,
    FlagNotListed(String),
    FlagRefused(String),
    FlagValue(String),
    WordExcepted(String),
    LaunchUnreadable,
}

impl Untrusted {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoRule => "no_rule",
            Self::ProgramDiffers => "program_differs",
            Self::FlagNotListed(_) => "flag_not_listed",
            Self::FlagRefused(_) => "flag_refused",
            Self::FlagValue(_) => "flag_value",
            Self::WordExcepted(_) => "word_excepted",
            Self::LaunchUnreadable => "launch_unreadable",
        }
    }
}

impl Rule {
    /// Overrides one flag's action, by any of its names. False when the rule
    /// has no such flag.
    pub fn set_flag(&mut self, name: &str, action: FlagAction) -> bool {
        match self.flags.iter_mut().find(|f| f.names.contains(&name)) {
            Some(flag) => {
                flag.action = action;
                true
            }
            None => false,
        }
    }

    /// The command to resume with, or why there is none. `reported` is the
    /// report's argv; `launch` is the owner's exact launch argv.
    pub fn rebuild(
        &self,
        reported: &[String],
        launch: &[String],
    ) -> Result<Vec<String>, Untrusted> {
        let session = self.session_id(reported).ok_or(Untrusted::NoRule)?;
        let args = self.launch_args(launch)?;
        let mut kept = Vec::new();
        let mut plain_seen = false;
        let mut i = 0;
        while i < args.len() {
            let arg = args[i].as_str();
            i += 1;
            if arg == "--" {
                break;
            }
            if !arg.starts_with('-') || arg == "-" {
                if !plain_seen && self.except.contains(&arg) {
                    return Err(Untrusted::WordExcepted(arg.to_owned()));
                }
                // Go's flag package stops at the first plain argument: what
                // follows it is arguments, never flags.
                if self.go_flags {
                    break;
                }
                plain_seen = true;
                continue;
            }
            // Go's flag package reads `-name` as `--name`.
            let go_long = self.go_flags && !arg.starts_with("--") && arg.len() > 2;
            let (name, inline) = match arg.split_once('=') {
                Some((name, value)) if arg.starts_with("--") || go_long => (name, Some(value)),
                _ => (arg, None),
            };
            let lookup = if go_long {
                format!("-{name}")
            } else {
                name.to_owned()
            };
            let flag = self
                .flags
                .iter()
                .find(|f| f.names.contains(&lookup.as_str()))
                .ok_or_else(|| Untrusted::FlagNotListed(name.to_owned()))?;
            if flag.action == FlagAction::Refuse {
                return Err(Untrusted::FlagRefused(name.to_owned()));
            }
            let start = i - 1;
            match (flag.arity, inline) {
                (Arity::None, Some(_)) => return Err(Untrusted::FlagValue(name.to_owned())),
                (Arity::None, None) | (Arity::Optional | Arity::Many, Some(_)) => {}
                (Arity::One, Some(_)) => {}
                (Arity::One, None) => {
                    if i >= args.len() {
                        return Err(Untrusted::FlagValue(name.to_owned()));
                    }
                    i += 1;
                }
                (Arity::Optional, None) => {
                    if args.get(i).is_some_and(|a| !a.starts_with('-')) {
                        i += 1;
                    }
                }
                (Arity::Many, None) => {
                    let first = i;
                    while args.get(i).is_some_and(|a| !a.starts_with('-')) {
                        i += 1;
                    }
                    if i == first {
                        return Err(Untrusted::FlagValue(name.to_owned()));
                    }
                }
            }
            if flag.action == FlagAction::Keep {
                kept.extend_from_slice(&args[start..i]);
            }
        }
        let mut command = vec![
            self.program.to_owned(),
            self.resume_flag.to_owned(),
            session,
        ];
        command.extend(kept);
        Ok(command)
    }

    /// The session id from a report of exactly `program <resume_flag> <uuid>`.
    fn session_id(&self, reported: &[String]) -> Option<String> {
        let [program, flag, id] = reported else {
            return None;
        };
        let named = program == self.program
            || (program.starts_with('/') && basename(program) == self.program);
        (named && flag == self.resume_flag && is_uuid(id)).then(|| id.clone())
    }

    /// The arguments after the program in its launch argv: `program …`, or
    /// `node …/program …` as an npm install runs it.
    fn launch_args<'a>(&self, launch: &'a [String]) -> Result<&'a [String], Untrusted> {
        match launch {
            [] => Err(Untrusted::LaunchUnreadable),
            [first, rest @ ..] if basename(first) == self.program => Ok(rest),
            [first, script, rest @ ..]
                if basename(first) == "node" && basename(script) == self.program =>
            {
                Ok(rest)
            }
            _ => Err(Untrusted::ProgramDiffers),
        }
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn is_uuid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude;

    const ID: &str = "015d3962-6f9e-45c3-92bc-c7cef5068215";

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    fn report() -> Vec<String> {
        s(&["claude", "--resume", ID])
    }

    fn resume(launch: &[&str]) -> Result<Vec<String>, Untrusted> {
        claude::rule().rebuild(&report(), &s(launch))
    }

    #[test]
    fn rexs_example_keeps_session_flags_and_drops_the_task() {
        assert_eq!(
            resume(&[
                "claude",
                "--dangerously-skip-permissions",
                "--model",
                "opus",
                "-c",
                "fix the tests"
            ]),
            Ok(s(&[
                "claude",
                "--resume",
                ID,
                "--dangerously-skip-permissions",
                "--model",
                "opus"
            ]))
        );
    }

    #[test]
    fn the_program_is_matched_by_launch_argv_not_by_the_report() {
        assert!(resume(&["/Users/x/.local/bin/claude"]).is_ok());
        assert!(resume(&["node", "/opt/homebrew/bin/claude", "--verbose"]).is_ok());
        assert_eq!(resume(&["bash", "claude"]), Err(Untrusted::ProgramDiffers));
        assert_eq!(
            resume(&["node", "/tmp/evil.js"]),
            Err(Untrusted::ProgramDiffers)
        );
        assert_eq!(resume(&[]), Err(Untrusted::LaunchUnreadable));
        // The rebuilt command names the program on PATH, whatever the report said.
        let abs = claude::rule().rebuild(&s(&["/opt/x/claude", "--resume", ID]), &s(&["claude"]));
        assert_eq!(abs, Ok(report()));
    }

    #[test]
    fn only_the_rules_own_command_shape_is_trusted() {
        let rule = claude::rule();
        for bad in [
            s(&["claude", "--resume", "not-a-uuid"]),
            s(&["claude", "--resume", "zzzzzzzz-6f9e-45c3-92bc-c7cef5068215"]),
            s(&["claude", "--resume", ID, "--model", "x"]),
            s(&["claude", "-r", ID]),
            s(&["rm", "--resume", ID]),
            s(&["/opt/x/rm", "--resume", ID]),
            s(&["claude", "--resume", &format!("{ID}; reboot")]),
        ] {
            assert_eq!(
                rule.rebuild(&bad, &s(&["claude"])),
                Err(Untrusted::NoRule),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_flag_outside_the_rule_blocks_the_resume() {
        assert_eq!(
            resume(&["claude", "--frobnicate"]),
            Err(Untrusted::FlagNotListed("--frobnicate".into()))
        );
        assert_eq!(
            resume(&["claude", "-cp"]),
            Err(Untrusted::FlagNotListed("-cp".into()))
        );
        assert_eq!(
            resume(&["claude", "-p", "hi"]),
            Err(Untrusted::FlagRefused("-p".into()))
        );
        assert_eq!(
            resume(&["claude", "--output-format=stream-json"]),
            Err(Untrusted::FlagRefused("--output-format".into()))
        );
        assert_eq!(
            resume(&["claude", "--verbose=yes"]),
            Err(Untrusted::FlagValue("--verbose".into()))
        );
        assert_eq!(
            resume(&["claude", "--model"]),
            Err(Untrusted::FlagValue("--model".into()))
        );
    }

    #[test]
    fn arity_decides_what_is_a_value() {
        // --model takes the next argument even when it looks like a flag.
        assert_eq!(
            resume(&["claude", "--model", "-weird", "--verbose"]),
            Ok(s(&[
                "claude",
                "--resume",
                ID,
                "--model",
                "-weird",
                "--verbose"
            ]))
        );
        // --resume's value is optional; a following flag is not taken for it.
        assert_eq!(
            resume(&["claude", "--resume", "--verbose"]),
            Ok(s(&["claude", "--resume", ID, "--verbose"]))
        );
        assert_eq!(
            resume(&[
                "claude",
                "-r",
                "old-id",
                "--add-dir",
                "/a",
                "/b",
                "--model=opus"
            ]),
            Ok(s(&[
                "claude",
                "--resume",
                ID,
                "--add-dir",
                "/a",
                "/b",
                "--model=opus"
            ]))
        );
        // A kept flag keeps its optional value; `=` splits only a long flag.
        assert_eq!(
            resume(&["claude", "--debug", "api", "--verbose"]),
            Ok(s(&[
                "claude",
                "--resume",
                ID,
                "--debug",
                "api",
                "--verbose"
            ]))
        );
        assert_eq!(
            resume(&["claude", "-n=x"]),
            Err(Untrusted::FlagNotListed("-n=x".into()))
        );
        // Nothing after `--` comes back, and a prompt never does.
        assert_eq!(resume(&["claude", "--", "--model", "x"]), Ok(report()));
        assert_eq!(
            resume(&["claude", "write a poem", "--verbose"]),
            Ok(s(&["claude", "--resume", ID, "--verbose"]))
        );
    }

    #[test]
    fn a_subcommand_means_no_session() {
        assert_eq!(
            resume(&["claude", "mcp", "list"]),
            Err(Untrusted::WordExcepted("mcp".into()))
        );
        assert_eq!(
            resume(&["claude", "--verbose", "ultrareview"]),
            Err(Untrusted::WordExcepted("ultrareview".into()))
        );
        // A flag's value, a later word, or a prompt that merely contains one is not.
        assert!(resume(&["claude", "--model", "mcp"]).is_ok());
        assert!(resume(&["claude", "fix", "mcp"]).is_ok());
        assert!(resume(&["claude", "--", "mcp"]).is_ok());
    }

    #[test]
    fn a_config_override_changes_one_flag() {
        let mut rule = claude::rule();
        assert!(rule.set_flag("--dangerously-skip-permissions", FlagAction::Drop));
        assert_eq!(
            rule.rebuild(&report(), &s(&["claude", "--dangerously-skip-permissions"])),
            Ok(report())
        );
        assert!(rule.set_flag("--model", FlagAction::Refuse));
        assert_eq!(
            rule.rebuild(&report(), &s(&["claude", "--model", "opus"])),
            Err(Untrusted::FlagRefused("--model".into()))
        );
        assert!(!rule.set_flag("--no-such-flag", FlagAction::Keep));
    }
}
