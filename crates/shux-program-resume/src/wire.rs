//! Decoding one OSC 7577 report body: the bytes between `7577;` and the
//! terminator, exactly as received.

/// How far a report's `time` may be from the terminal's clock (spec: SHOULD be 60 s).
pub const TIME_WINDOW_SECS: u64 = 60;

/// The most `argv` elements accepted (the spec's minimum).
pub const MAX_ARGV: usize = 64;

/// What a terminal does with one report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Verified and valid: apply it.
    Accept(Report),
    /// Verified but invalid: drop every record of `pid` (when there is one).
    Reject {
        pid: Option<u32>,
        reason: RejectReason,
    },
    /// Not verified: no effect at all.
    Ignore(IgnoreReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub pid: u32,
    pub time: u64,
    pub action: Action,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Set {
        argv: Vec<String>,
        cwd: Option<String>,
    },
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    /// The body does not end with `:mac=` and 64 lowercase hex digits.
    NoMac,
    BadMac,
    NoTime,
    /// Outside the window, or too large to represent.
    StaleTime,
    /// The reserved body `?`.
    Query,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    MalformedPair,
    RepeatedKey,
    BadValue,
    MissingPid,
    /// Neither or both of `argv` and `clear`.
    ArgvXorClear,
    TooManyArgs,
    BadBase64,
    NotUtf8,
    ControlChar,
    /// `argv[0]` is empty, starts with `-`, or is a relative path.
    BadProgram,
    RelativeCwd,
    UnsupportedNeed,
}

/// The complete sequence reporting that `pid` resumes with `argv`, ST-terminated.
pub fn encode(pid: u32, time: u64, argv: &[&str], token: &[u8]) -> String {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let args: Vec<String> = argv.iter().map(|a| b64.encode(a)).collect();
    let body = format!("pid={pid}:time={time}:argv={}", args.join(","));
    format!(
        "\x1b]7577;{body}:mac={}\x1b\\",
        hex_mac(body.as_bytes(), token)
    )
}

fn hex_mac(body: &[u8], token: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(body);
    h.update(b":");
    h.update(token);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Decodes one report body, `raw`, against this terminal's `token` at `now`
/// (seconds since the Unix epoch).
pub fn decode(raw: &[u8], token: &[u8], now: u64) -> Outcome {
    if raw == b"?" {
        return Outcome::Ignore(IgnoreReason::Query);
    }
    let signed = match verify_mac(raw, token) {
        Ok(signed) => signed,
        Err(why) => return Outcome::Ignore(why),
    };
    let time = match find_time(signed) {
        Some(Some(time)) => time,
        Some(None) => return Outcome::Ignore(IgnoreReason::StaleTime),
        None => return Outcome::Ignore(IgnoreReason::NoTime),
    };
    if time.abs_diff(now) > TIME_WINDOW_SECS {
        return Outcome::Ignore(IgnoreReason::StaleTime);
    }
    match parse(signed) {
        Ok(action) => match pid_of(signed) {
            Some(pid) => Outcome::Accept(Report { pid, time, action }),
            None => Outcome::Reject {
                pid: None,
                reason: RejectReason::MissingPid,
            },
        },
        Err(reason) => Outcome::Reject {
            pid: pid_of(signed),
            reason,
        },
    }
}

const MAC_KEY: &[u8] = b":mac=";
const MAC_HEX: usize = 64;

/// The bytes before `:mac=`, once the mac over them and the token matches.
fn verify_mac<'a>(raw: &'a [u8], token: &[u8]) -> Result<&'a [u8], IgnoreReason> {
    let Some(split) = raw.len().checked_sub(MAC_KEY.len() + MAC_HEX) else {
        return Err(IgnoreReason::NoMac);
    };
    let (signed, tail) = raw.split_at(split);
    let hex = &tail[MAC_KEY.len()..];
    if &tail[..MAC_KEY.len()] != MAC_KEY
        || !hex.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(IgnoreReason::NoMac);
    }
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(signed);
    h.update(b":");
    h.update(token);
    let want = h.finalize();
    // Constant time: every byte is compared whatever the earlier ones were.
    let mut diff = 0u8;
    for (i, byte) in want.iter().enumerate() {
        let got = (nibble(hex[2 * i]) << 4) | nibble(hex[2 * i + 1]);
        diff |= got ^ byte;
    }
    if diff == 0 {
        Ok(signed)
    } else {
        Err(IgnoreReason::BadMac)
    }
}

fn nibble(hex: u8) -> u8 {
    match hex {
        b'0'..=b'9' => hex - b'0',
        _ => hex - b'a' + 10,
    }
}

fn pairs(signed: &[u8]) -> impl Iterator<Item = &[u8]> {
    signed.split(|&b| b == b':')
}

/// The first `time` pair: `None` when there is none, `Some(None)` when its
/// value is not a time this terminal can represent.
fn find_time(signed: &[u8]) -> Option<Option<u64>> {
    let value = pairs(signed).find_map(|p| p.strip_prefix(b"time="))?;
    Some(positive(value))
}

/// A pid this terminal can represent: positive and within `pid_t`.
fn pid_of(signed: &[u8]) -> Option<u32> {
    let value = pairs(signed).find_map(|p| p.strip_prefix(b"pid="))?;
    positive(value)
        .and_then(|p| u32::try_from(p).ok())
        .filter(|&p| i32::try_from(p).is_ok())
}

/// `[1-9][0-9]*`, within u64.
fn positive(value: &[u8]) -> Option<u64> {
    let s = std::str::from_utf8(value).ok()?;
    if !s.starts_with(|c: char| ('1'..='9').contains(&c)) || !s.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    s.parse().ok()
}

const IMPLEMENTED: [&[u8]; 7] = [b"pid", b"time", b"mac", b"argv", b"cwd", b"clear", b"need"];

fn parse(signed: &[u8]) -> Result<Action, RejectReason> {
    let mut seen: Vec<&[u8]> = Vec::new();
    let (mut argv, mut cwd, mut clear, mut pid) = (None, None, false, false);
    for pair in pairs(signed) {
        let eq = pair
            .iter()
            .position(|&b| b == b'=')
            .ok_or(RejectReason::MalformedPair)?;
        let (key, value) = (&pair[..eq], &pair[eq + 1..]);
        if key.is_empty() || !key.iter().all(u8::is_ascii_lowercase) {
            return Err(RejectReason::MalformedPair);
        }
        if !value
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b))
        {
            return Err(RejectReason::BadValue);
        }
        if seen.contains(&key) {
            return Err(RejectReason::RepeatedKey);
        }
        seen.push(key);
        match key {
            b"pid" => pid = true,
            b"time" => {}
            b"mac" => return Err(RejectReason::RepeatedKey),
            b"argv" => {
                let elements: Vec<&[u8]> = value.split(|&b| b == b',').collect();
                if elements.len() > MAX_ARGV {
                    return Err(RejectReason::TooManyArgs);
                }
                argv = Some(
                    elements
                        .into_iter()
                        .map(text)
                        .collect::<Result<Vec<_>, _>>()?,
                );
            }
            b"cwd" => cwd = Some(text(value)?),
            b"clear" if value == b"1" => clear = true,
            b"clear" => return Err(RejectReason::BadValue),
            b"need"
                if !value
                    .split(|&b| b == b',')
                    .all(|k| IMPLEMENTED.contains(&k)) =>
            {
                return Err(RejectReason::UnsupportedNeed);
            }
            _ => {}
        }
    }
    if !pid || pid_of(signed).is_none() {
        return Err(RejectReason::MissingPid);
    }
    match (argv, clear) {
        (Some(argv), false) => {
            let program = argv[0].as_str();
            let bare = !program.is_empty() && !program.starts_with('-') && !program.contains('/');
            if !(bare || program.starts_with('/')) {
                return Err(RejectReason::BadProgram);
            }
            if cwd.as_deref().is_some_and(|c| !c.starts_with('/')) {
                return Err(RejectReason::RelativeCwd);
            }
            Ok(Action::Set { argv, cwd })
        }
        (None, true) if cwd.is_none() => Ok(Action::Clear),
        _ => Err(RejectReason::ArgvXorClear),
    }
}

/// One base64 element: standard alphabet, padding optional but complete when
/// present, decoding to UTF-8 with no control character.
fn text(element: &[u8]) -> Result<String, RejectReason> {
    use base64::Engine as _;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    const LENIENT: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let bytes = LENIENT
        .decode(element)
        .map_err(|_| RejectReason::BadBase64)?;
    if element.contains(&b'=') && !element.len().is_multiple_of(4) {
        return Err(RejectReason::BadBase64);
    }
    let s = String::from_utf8(bytes).map_err(|_| RejectReason::NotUtf8)?;
    if s.chars().any(char::is_control) {
        return Err(RejectReason::ControlChar);
    }
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use sha2::{Digest, Sha256};

    const TOKEN: &[u8] = b"dummy-token-replace-me";
    const T: u64 = 1_795_543_200;

    fn mac(body: &str) -> String {
        let mut h = Sha256::new();
        h.update(body.as_bytes());
        h.update(b":");
        h.update(TOKEN);
        h.finalize().iter().map(|b| format!("{b:02x}")).collect()
    }

    fn signed(body: &str) -> String {
        format!("{body}:mac={}", mac(body))
    }

    fn b64(s: &str) -> String {
        base64::engine::general_purpose::STANDARD.encode(s)
    }

    fn at(body: &str) -> Outcome {
        decode(body.as_bytes(), TOKEN, T)
    }

    // The spec's valid examples, macs as published.
    #[test]
    fn the_specs_examples_decode_to_their_commands() {
        let nvim = "pid=74877:time=1795543200:argv=bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt:mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b";
        assert_eq!(
            at(nvim),
            Outcome::Accept(Report {
                pid: 74877,
                time: T,
                action: Action::Set {
                    argv: vec![
                        "nvim".into(),
                        "-S".into(),
                        "/home/user/.local/state/nvim/sessions/8f2c1d.vim".into()
                    ],
                    cwd: None
                }
            })
        );
        let clear = "pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93";
        assert_eq!(
            at(clear),
            Outcome::Accept(Report {
                pid: 74877,
                time: T,
                action: Action::Clear
            })
        );
        let lazygit = "pid=74877:time=1795543200:argv=bGF6eWdpdA==:cwd=L2hvbWUvdXNlci9zcmMvcHJvamVjdA==:mac=35cb909805c380336efd3689a125acc774a9dec8422a1d21492ebec06ca758e1";
        assert_eq!(
            at(lazygit),
            Outcome::Accept(Report {
                pid: 74877,
                time: T,
                action: Action::Set {
                    argv: vec!["lazygit".into()],
                    cwd: Some("/home/user/src/project".into())
                }
            })
        );
        let wrap = "pid=90412:time=1795543200:argv=cmVzdW1lLXdyYXA=,c3No,ZGV2Ym94:mac=e76149d0ba54a83570ffab0583867dacdfa23928ba9d18604f0badea88b62b65";
        assert!(matches!(
            at(wrap),
            Outcome::Accept(Report { pid: 90412, .. })
        ));
    }

    #[test]
    fn what_encode_writes_decodes_to_the_same_report() {
        let seq = encode(4242, T, &["claude", "--resume", "a b", ""], TOKEN);
        assert_eq!(&seq[..7], "\x1b]7577;");
        let body = seq[7..].strip_suffix("\x1b\\").expect("ST-terminated");
        assert_eq!(
            at(body),
            Outcome::Accept(Report {
                pid: 4242,
                time: T,
                action: Action::Set {
                    argv: vec![
                        "claude".into(),
                        "--resume".into(),
                        "a b".into(),
                        String::new()
                    ],
                    cwd: None
                }
            })
        );
        assert!(
            !seq.contains("dummy-token"),
            "the token itself is never sent"
        );
    }

    // The spec's "Invalid reports" table, plus the ignore cases it implies.
    #[test]
    fn unverifiable_reports_are_ignored() {
        let zeros = format!("pid=74877:time={T}:argv=bnZpbQ==:mac={}", "0".repeat(64));
        assert_eq!(at(&zeros), Outcome::Ignore(IgnoreReason::BadMac));
        assert_eq!(
            at("pid=74877:time=1795543200:argv=bnZpbQ=="),
            Outcome::Ignore(IgnoreReason::NoMac)
        );
        let body = format!("pid=74877:time={T}:argv=bnZpbQ==");
        let first = format!("mac={}:{body}", mac(&body));
        assert_eq!(at(&first), Outcome::Ignore(IgnoreReason::NoMac));
        let upper = format!("{body}:mac={}", mac(&body).to_uppercase());
        assert_eq!(at(&upper), Outcome::Ignore(IgnoreReason::NoMac));
        let short = format!("{body}:mac={}", &mac(&body)[..63]);
        assert_eq!(at(&short), Outcome::Ignore(IgnoreReason::NoMac));
        assert_eq!(
            at(&signed("pid=74877:time=1000000000:argv=bnZpbQ==")),
            Outcome::Ignore(IgnoreReason::StaleTime)
        );
        assert_eq!(
            at(&signed(&format!("pid=74877:time={}:argv=bnZpbQ==", T + 61))),
            Outcome::Ignore(IgnoreReason::StaleTime)
        );
        assert_eq!(
            at(&signed(
                "pid=74877:time=99999999999999999999999:argv=bnZpbQ=="
            )),
            Outcome::Ignore(IgnoreReason::StaleTime)
        );
        assert_eq!(
            at(&signed("pid=74877:argv=bnZpbQ==")),
            Outcome::Ignore(IgnoreReason::NoTime)
        );
        assert_eq!(at("?"), Outcome::Ignore(IgnoreReason::Query));
        // A wrong token is a wrong mac, never a reject.
        assert_eq!(
            decode(signed(&body).as_bytes(), b"another-token-entirely-x", T),
            Outcome::Ignore(IgnoreReason::BadMac)
        );
    }

    #[test]
    fn the_mac_covers_the_exact_received_bytes() {
        // A control byte inside the body is part of what was received: the mac
        // is computed over it, so a body signed without it does not verify.
        let body = format!("pid=74877:time={T}:argv=bnZpbQ==");
        let tampered = format!("pid=74877\x01:time={T}:argv=bnZpbQ==:mac={}", mac(&body));
        assert_eq!(at(&tampered), Outcome::Ignore(IgnoreReason::BadMac));
        // Signed with it, it verifies and is then rejected as malformed.
        let with_c0 = format!("pid=74877\x01:time={T}:argv=bnZpbQ==");
        assert!(matches!(at(&signed(&with_c0)), Outcome::Reject { .. }));
    }

    #[test]
    fn verified_but_invalid_reports_are_rejected_with_their_owner() {
        let rej = |body: &str, reason| {
            assert_eq!(
                at(&signed(body)),
                Outcome::Reject {
                    pid: Some(74877),
                    reason
                },
                "{body}"
            );
        };
        let p = format!("pid=74877:time={T}");
        rej(&format!("{p}:argv=Li9ydW4uc2g="), RejectReason::BadProgram); // ./run.sh
        rej(
            &format!("{p}:argv=bnZpbQ==:clear=1"),
            RejectReason::ArgvXorClear,
        );
        rej(&p, RejectReason::ArgvXorClear);
        rej(
            &format!("{p}:argv=bnZpbQ==:cwd=cHJvamVjdA=="),
            RejectReason::RelativeCwd,
        );
        rej(
            &format!("{p}:argv=bnZpbQ==:need=later"),
            RejectReason::UnsupportedNeed,
        );
        rej(&format!("{p}:argv="), RejectReason::BadProgram);
        rej(
            &format!("{p}:argv={}", b64("-rf")),
            RejectReason::BadProgram,
        );
        rej(
            &format!("{p}:argv={}", b64("bin/x")),
            RejectReason::BadProgram,
        );
        rej(
            &format!("{p}:argv=bnZpbQ==:argv=bnZpbQ=="),
            RejectReason::RepeatedKey,
        );
        rej(&format!("{p}:argv=bnZpbQ==:"), RejectReason::MalformedPair);
        rej(&format!("{p}:argv=bnZpbQ="), RejectReason::BadBase64); // padding must be complete
        rej(&format!("{p}:argv=_w"), RejectReason::BadBase64); // in the charset, not base64
        rej(&format!("{p}:argv=bn!ZpbQ"), RejectReason::BadValue);
        rej(&format!("{p}:argv=/w=="), RejectReason::NotUtf8);
        rej(
            &format!("{p}:argv={}", b64("a\nb")),
            RejectReason::ControlChar,
        );
        rej(
            &format!("{p}:argv=bnZpbQ==,{}", b64("x\u{85}")),
            RejectReason::ControlChar,
        );
        rej(&format!("{p}:clear=2"), RejectReason::BadValue);
        rej(
            &format!("{p}:Pid=1:argv=bnZpbQ=="),
            RejectReason::MalformedPair,
        );
        let many = vec![b64("x"); MAX_ARGV + 1].join(",");
        rej(&format!("{p}:argv={many}"), RejectReason::TooManyArgs);
    }

    #[test]
    fn a_reject_without_a_usable_pid_names_no_owner() {
        for body in [
            format!("time={T}:argv=bnZpbQ=="),
            format!("pid=0:time={T}:argv=bnZpbQ=="),
            format!("pid=99999999999:time={T}:argv=bnZpbQ=="),
            format!("pid=0123:time={T}:argv=bnZpbQ=="),
        ] {
            assert!(
                matches!(at(&signed(&body)), Outcome::Reject { pid: None, .. }),
                "{body}"
            );
        }
    }

    #[test]
    fn what_the_spec_allows_is_accepted() {
        let p = format!("pid=74877:time={T}");
        // Unpadded base64, an empty later element, an unknown key, keys in any
        // order, a need for keys we implement, and a time inside the window.
        let body = format!("future=x:argv=bnZpbQ,,LVM:{p}:need=argv,cwd");
        assert_eq!(
            at(&signed(&body)),
            Outcome::Accept(Report {
                pid: 74877,
                time: T,
                action: Action::Set {
                    argv: vec!["nvim".into(), String::new(), "-S".into()],
                    cwd: None
                }
            })
        );
        let early = format!("pid=74877:time={}:argv=bnZpbQ==", T - 60);
        assert!(matches!(at(&signed(&early)), Outcome::Accept(_)));
        let many = vec![b64("x"); MAX_ARGV].join(",");
        assert!(matches!(
            at(&signed(&format!("{p}:argv={many}"))),
            Outcome::Accept(_)
        ));
        let abs = format!("{p}:argv={}", b64("/opt/homebrew/bin/claude"));
        assert!(matches!(at(&signed(&abs)), Outcome::Accept(_)));
    }
}
