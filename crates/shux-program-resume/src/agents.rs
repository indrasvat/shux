//! Built-in rules for Codex, Grok and Antigravity (`agy`), from the `--help`
//! of codex 0.172, grok 1.0.92 and agy 1.5.19. Same policy as the claude rule:
//! keep what shapes the session, drop what picks or starts one, refuse runs
//! with no interactive session.

use crate::rule::{Arity, Flag, FlagAction, Rule};

fn flag(names: &'static [&'static str], arity: Arity, action: FlagAction) -> Flag {
    Flag {
        names,
        arity,
        action,
    }
}

/// `codex resume <uuid>`. A launch of `codex resume <old>` reads `resume` and
/// the old id as plain words, which never come back.
pub fn codex() -> Rule {
    use Arity::{Many, None, One};
    use FlagAction::{Drop, Keep, Refuse};
    Rule {
        program: "codex",
        resume_flag: "resume",
        go_flags: false,
        except: &[
            "a",
            "agents",
            "app",
            "app-server",
            "apply",
            "archive",
            "cloud",
            "completion",
            "debug",
            "delete",
            "doctor",
            "e",
            "exec",
            "exec-server",
            "features",
            "help",
            "login",
            "logout",
            "mcp",
            "migrate-nfs-db",
            "migrate-rollouts",
            "plugin",
            "queue",
            "remote-control",
            "review",
            "sandbox",
            "unarchive",
            "update",
        ],
        flags: vec![
            flag(&["-c", "--config"], One, Keep),
            flag(&["--enable"], One, Keep),
            flag(&["--disable"], One, Keep),
            flag(&["--remote"], One, Keep),
            flag(&["--remote-auth-token-env"], One, Keep),
            flag(&["--strict-config"], None, Keep),
            flag(&["-m", "--model"], One, Keep),
            flag(&["--oss"], None, Keep),
            flag(&["--local-provider"], One, Keep),
            flag(&["-p", "--profile"], One, Keep),
            flag(&["-s", "--sandbox"], One, Keep),
            flag(&["--approve-for-me"], None, Keep),
            flag(
                &["--dangerously-bypass-approvals-and-sandbox", "--yolo"],
                None,
                Keep,
            ),
            flag(&["--dangerously-bypass-hook-trust"], None, Keep),
            flag(&["-C", "--cd"], One, Refuse),
            flag(&["--add-dir"], One, Keep),
            flag(&["-a", "--ask-for-approval"], One, Keep),
            flag(&["--search"], None, Keep),
            flag(&["--no-alt-screen"], None, Keep),
            flag(&["--no-daemon"], None, Keep),
            flag(&["-i", "--image"], Many, Drop),
            flag(&["--worktree"], None, Drop),
            flag(&["--last"], None, Drop),
            flag(&["--all"], None, Drop),
            flag(&["--include-non-interactive"], None, Drop),
            flag(&["-h", "--help"], None, Refuse),
            flag(&["-V", "--version"], None, Refuse),
        ],
    }
}

/// `grok --resume <uuid>`.
pub fn grok() -> Rule {
    use Arity::{None, One, Optional};
    use FlagAction::{Drop, Keep, Refuse};
    Rule {
        program: "grok",
        resume_flag: "--resume",
        go_flags: false,
        except: &[
            "agent",
            "clone",
            "completions",
            "dashboard",
            "disk-usage",
            "doctor",
            "du",
            "export",
            "help",
            "inspect",
            "leader",
            "login",
            "logout",
            "mcp",
            "memory",
            "models",
            "plugin",
            "sessions",
            "setup",
            "trace",
            "update",
            "usage",
            "v",
            "version",
            "worker",
            "worktree",
            "wrap",
        ],
        flags: vec![
            flag(&["--add-dir"], One, Keep),
            flag(&["--agent"], One, Keep),
            flag(&["--agents"], One, Keep),
            flag(&["--allow", "--allowedTools", "--allowed-tools"], One, Keep),
            flag(&["--deny", "--disallowedTools"], One, Keep),
            flag(&["--disallowed-tools"], One, Keep),
            flag(
                &[
                    "--always-approve",
                    "--dangerously-skip-permissions",
                    "--yolo",
                ],
                None,
                Keep,
            ),
            flag(&["-f", "--force"], None, Keep),
            flag(&["--permission-mode"], One, Keep),
            flag(&["--mode"], One, Keep),
            flag(&["--auto-review"], None, Keep),
            flag(&["--sandbox"], One, Keep),
            flag(&["--cwd"], One, Refuse),
            flag(&["-m", "--model"], One, Keep),
            flag(&["--reasoning-effort", "--effort"], One, Keep),
            flag(&["--rules", "--append-system-prompt"], One, Keep),
            flag(&["--system-prompt-file"], One, Keep),
            flag(&["--system-prompt-override", "--system-prompt"], One, Keep),
            flag(&["--tools"], One, Keep),
            flag(&["--disable-web-search"], None, Keep),
            flag(&["--no-plan"], None, Keep),
            flag(&["--no-subagents"], None, Keep),
            flag(&["--no-memory"], None, Keep),
            flag(&["--no-ask-user"], None, Keep),
            flag(&["--experimental-memory"], None, Keep),
            flag(&["--compaction-mode"], One, Keep),
            flag(&["--compaction-detail"], One, Keep),
            flag(&["--debug"], None, Keep),
            flag(&["--debug-file"], One, Keep),
            flag(&["--log-sampling"], None, Keep),
            flag(&["--fullscreen"], None, Keep),
            flag(&["--minimal"], None, Keep),
            flag(&["--no-alt-screen"], None, Keep),
            flag(&["--leader-socket"], One, Keep),
            flag(&["--leader"], None, Keep),
            flag(&["--no-leader"], None, Keep),
            flag(&["--trust", "--trust-folder"], None, Keep),
            flag(&["--max-turns"], One, Keep),
            flag(&["-c", "--continue"], None, Drop),
            flag(&["-r", "--resume"], Optional, Drop),
            flag(&["-s", "--session-id", "--new-session-id"], One, Drop),
            flag(&["--fork-session"], None, Drop),
            flag(&["--restore-code"], None, Drop),
            flag(&["-w", "--worktree"], Optional, Drop),
            flag(&["--worktree-ref", "--ref", "--worktree-base"], One, Drop),
            flag(&["--verbatim"], None, Drop),
            flag(&["--oauth"], None, Drop),
            flag(&["--force-login"], None, Drop),
            flag(&["-p", "--single", "--print"], Optional, Refuse),
            flag(&["--prompt-file"], One, Refuse),
            flag(&["--prompt-json"], One, Refuse),
            flag(&["--output-format"], One, Refuse),
            flag(&["--json-schema"], One, Refuse),
            flag(
                &["--include-partial-messages", "--stream-partial-output"],
                None,
                Refuse,
            ),
            flag(&["--memory-flush"], None, Refuse),
            flag(&["--header"], One, Refuse),
            flag(&["--exclude-workspace-context"], None, Refuse),
            flag(&["-h", "--help"], None, Refuse),
            flag(&["-v", "--version"], None, Refuse),
        ],
    }
}

/// `agy --conversation <uuid>`. agy parses Go flags: `-model x` is `--model x`.
pub fn agy() -> Rule {
    use Arity::{None, One};
    use FlagAction::{Drop, Keep, Refuse};
    Rule {
        program: "agy",
        resume_flag: "--conversation",
        go_flags: true,
        except: &[
            "acp",
            "agent",
            "agents",
            "changelog",
            "conversations",
            "help",
            "install",
            "mcp",
            "mic-serve",
            "models",
            "plugin",
            "plugins",
            "remote-control",
            "update",
        ],
        flags: vec![
            flag(&["--add-dir"], One, Keep),
            flag(&["--agent"], One, Keep),
            flag(&["--dangerously-skip-permissions"], None, Keep),
            flag(&["--effort"], One, Keep),
            flag(&["--mode"], One, Keep),
            flag(&["--model"], One, Keep),
            flag(&["--project"], One, Keep),
            flag(&["--sandbox"], None, Keep),
            flag(&["--settings"], One, Keep),
            flag(&["--log-file"], One, Keep),
            flag(&["--remote-control"], None, Keep),
            flag(&["-c", "--continue"], None, Drop),
            flag(&["-r", "--conversation", "--resume"], One, Drop),
            flag(&["-i", "--prompt-interactive"], One, Drop),
            flag(&["--new-project"], None, Drop),
            flag(&["-p", "--print", "--prompt"], One, Refuse),
            flag(&["--print-timeout"], One, Refuse),
            flag(&["--output-format"], One, Refuse),
            flag(&["--input-format"], One, Refuse),
            flag(&["--json-schema"], One, Refuse),
            flag(&["--disable-slash-commands"], None, Refuse),
            flag(&["--remote-agent"], None, Refuse),
            flag(&["-h", "--help"], None, Refuse),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rule::Untrusted;

    const ID: &str = "01a22642-0003-7842-9ab9-0c7250e108c8";

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    #[test]
    fn codex_resumes_through_its_subcommand_and_keeps_its_sandbox() {
        let rule = codex();
        assert_eq!(
            rule.rebuild(
                &s(&["codex", "resume", ID]),
                &s(&["codex", "-s", "read-only", "fix it"])
            ),
            Ok(s(&["codex", "resume", ID, "-s", "read-only"]))
        );
        // A codex already resumed comes back with the new id, not the old one.
        assert_eq!(
            rule.rebuild(
                &s(&["codex", "resume", ID]),
                &s(&["codex", "resume", "old", "--yolo"])
            ),
            Ok(s(&["codex", "resume", ID, "--yolo"]))
        );
        assert_eq!(
            rule.rebuild(&s(&["codex", "resume", ID]), &s(&["codex", "exec", "x"])),
            Err(Untrusted::WordExcepted("exec".into()))
        );
    }

    #[test]
    fn a_flag_that_moves_the_agent_elsewhere_refuses_the_resume() {
        // The directory rules judge where the agent ran; a kept flag that
        // sends it somewhere else would escape them.
        assert_eq!(
            grok().rebuild(
                &s(&["grok", "--resume", ID]),
                &s(&["grok", "--cwd", "/elsewhere"])
            ),
            Err(Untrusted::FlagRefused("--cwd".into()))
        );
        assert_eq!(
            codex().rebuild(
                &s(&["codex", "resume", ID]),
                &s(&["codex", "-C", "/elsewhere"])
            ),
            Err(Untrusted::FlagRefused("-C".into()))
        );
    }

    #[test]
    fn grok_drops_its_session_pickers() {
        assert_eq!(
            grok().rebuild(
                &s(&["grok", "--resume", ID]),
                &s(&["grok", "-c", "--always-approve"])
            ),
            Ok(s(&["grok", "--resume", ID, "--always-approve"]))
        );
        assert_eq!(
            grok().rebuild(&s(&["grok", "--resume", ID]), &s(&["grok", "-p", "hi"])),
            Err(Untrusted::FlagRefused("-p".into()))
        );
    }

    #[test]
    fn agy_stops_reading_flags_at_its_first_word() {
        // Go's flag package stops at the first plain argument: here the flag
        // was part of the prompt, and must not come back as a flag.
        assert_eq!(
            agy().rebuild(
                &s(&["agy", "--conversation", ID]),
                &s(&["agy", "fix it", "-dangerously-skip-permissions"])
            ),
            Ok(s(&["agy", "--conversation", ID]))
        );
    }

    #[test]
    fn agy_reads_go_style_flags() {
        let rule = agy();
        let report = s(&["agy", "--conversation", ID]);
        assert_eq!(
            rule.rebuild(
                &report,
                &s(&["agy", "-model", "x", "-mode=plan", "--sandbox"])
            ),
            Ok(s(&[
                "agy",
                "--conversation",
                ID,
                "-model",
                "x",
                "-mode=plan",
                "--sandbox"
            ]))
        );
        assert_eq!(
            rule.rebuild(&report, &s(&["agy", "-print", "hi"])),
            Err(Untrusted::FlagRefused("-print".into()))
        );
        // Not for clap programs: there `-model` is not `--model`.
        assert_eq!(
            grok().rebuild(&s(&["grok", "--resume", ID]), &s(&["grok", "-model"])),
            Err(Untrusted::FlagNotListed("-model".into()))
        );
    }
}
