//! The loop guard: decides, per message and per recipient, whether a stored message WAKES anyone.
//!
//! Pure functions only — the server gathers the facts (room state, echo hit, recent wake count,
//! liveness) and asks here. A message is always stored; the guard only gates the wake. Rules, in
//! order (docs/v2/BUILD_PLAN.md "The loop guard"):
//! 1. `expects_reply == false` → no wake.
//! 2. Pure acknowledgement/closure body → `MsgKind::Ack`, no wake.
//! 3. Room closed (every agent sent `close`) → no wake until a human posts.
//! 4. Human-reset budget: > `max_agent_turns` waking agent messages since the last human → pause.
//! 5. Reply depth > `max_depth` without a human in the chain → no wake.
//! 6. Echo (same sender+room+normalised body within the window) → no wake;
//!    per (sender → recipient) rate limit → Recorded.
//! 7. Never wake the sender, never wake a dead session.
//!
//! One exception to rule 1: an FYI that answers an open question wakes the agent who asked
//! ([`answer_wakes`]), so an asker never sits idle on a reply it is waiting for. It fires once per
//! responder per question, and acknowledgements never count as answers, so it cannot loop.

use crate::protocol::{MsgKind, Priority};
use sha2::{Digest, Sha256};

/// Every tunable in one place. Env overrides exist for tests only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_agent_turns: u32,
    pub max_depth: u32,
    pub echo_window_secs: i64,
    pub rate_max: u32,
    pub rate_window_secs: i64,
}

pub const MAX_AGENT_TURNS: u32 = 12;
pub const MAX_DEPTH: u32 = 8;
pub const ECHO_WINDOW_SECS: i64 = 600;
pub const RATE_MAX: u32 = 6;
pub const RATE_WINDOW_SECS: i64 = 60;
/// Bodies longer than this are never classified as acks.
pub const ACK_MAX_CHARS: usize = 160;

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_agent_turns: MAX_AGENT_TURNS,
            max_depth: MAX_DEPTH,
            echo_window_secs: ECHO_WINDOW_SECS,
            rate_max: RATE_MAX,
            rate_window_secs: RATE_WINDOW_SECS,
        }
    }
}

impl Limits {
    /// Defaults, overridable via `MARROWD_MAX_AGENT_TURNS`, `MARROWD_MAX_DEPTH`,
    /// `MARROWD_ECHO_WINDOW_SECS`, `MARROWD_RATE_MAX`, `MARROWD_RATE_WINDOW_SECS` (tests only).
    pub fn from_env() -> Self {
        fn get<T: std::str::FromStr>(k: &str, d: T) -> T {
            std::env::var(k)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(d)
        }
        let d = Limits::default();
        Limits {
            max_agent_turns: get("MARROWD_MAX_AGENT_TURNS", d.max_agent_turns),
            max_depth: get("MARROWD_MAX_DEPTH", d.max_depth),
            echo_window_secs: get("MARROWD_ECHO_WINDOW_SECS", d.echo_window_secs),
            rate_max: get("MARROWD_RATE_MAX", d.rate_max),
            rate_window_secs: get("MARROWD_RATE_WINDOW_SECS", d.rate_window_secs),
        }
    }
}

/// Lowercased alphanumeric words, apostrophes dropped ("I'm" → "im"), a few closure emoji kept
/// as the word `ack`. Shared by the ack classifier and the echo hash.
fn words(body: &str) -> Vec<String> {
    let mut s = String::with_capacity(body.len());
    for c in body.chars() {
        match c {
            '\'' | '\u{2019}' => {}
            '👍' | '✅' | '🙏' | '🎉' | '👌' | '🫡' => s.push_str(" ack "),
            c if c.is_alphanumeric() => s.extend(c.to_lowercase()),
            _ => s.push(' '),
        }
    }
    s.split_whitespace().map(str::to_string).collect()
}

/// Hash of the normalised body (case, punctuation and spacing ignored) for echo detection.
pub fn body_hash(body: &str) -> String {
    hex::encode(Sha256::digest(words(body).join(" ").as_bytes()))
}

const CLOSURE: &[&[&str]] = &[
    &["over", "and", "out"],
    &["thank", "you"],
    &["got", "it"],
    &["sounds", "good"],
    &["will", "do"],
    &["me", "too"],
    &["you", "too"],
    &["same", "here"],
    &["all", "set"],
    &["all", "good"],
    &["nothing", "else"],
    &["signing", "off"],
    &["im", "done"],
    &["were", "done"],
    &["no", "problem"],
    &["copy", "that"],
    &["well", "done"],
    &["good", "work"],
    &["good", "job"],
    &["wrapping", "up"],
    &["ok"],
    &["okay"],
    &["k"],
    &["done"],
    &["thanks"],
    &["thx"],
    &["ty"],
    &["noted"],
    &["agreed"],
    &["great"],
    &["perfect"],
    &["lgtm"],
    &["ack"],
    &["acknowledged"],
    &["roger"],
    &["understood"],
    &["confirmed"],
    &["cool"],
    &["nice"],
    &["awesome"],
    &["excellent"],
    &["likewise"],
    &["np"],
    &["cheers"],
    &["bye"],
    &["goodbye"],
    &["finished"],
    &["complete"],
    &["completed"],
];

/// Words that carry no content of their own in a closure message.
const FILLER: &[&str] = &[
    "a",
    "an",
    "the",
    "i",
    "im",
    "ive",
    "ill",
    "id",
    "ll",
    "we",
    "were",
    "weve",
    "it",
    "its",
    "is",
    "am",
    "are",
    "be",
    "been",
    "was",
    "this",
    "that",
    "thats",
    "so",
    "too",
    "also",
    "and",
    "all",
    "just",
    "very",
    "really",
    "much",
    "for",
    "from",
    "to",
    "of",
    "on",
    "in",
    "my",
    "our",
    "your",
    "you",
    "me",
    "us",
    "side",
    "here",
    "now",
    "then",
    "as",
    "well",
    "again",
    "everything",
    "good",
    "work",
    "job",
    "everyone",
    "both",
    "team",
    "yes",
    "yeah",
    "yep",
    "sure",
    "indeed",
    "totally",
    "absolutely",
    "end",
    "today",
    "will",
    "go",
    "going",
    "already",
    "fine",
];

/// Words that signal a request even without a `?`.
const REQUEST: &[&str] = &[
    "please", "pls", "can", "could", "would", "should", "need", "needs", "must", "let", "tell",
    "confirm", "wait", "why", "how", "what", "when", "where", "which", "who", "but", "except",
];

/// `Ack` when the body is a short, request-free closure ("ok", "thanks, I'm done", "me too 👍");
/// `Normal` otherwise. Errs towards `Normal`: one stray content word is tolerated, two is content.
pub fn classify(body: &str) -> MsgKind {
    let t = body.trim();
    if t.chars().count() > ACK_MAX_CHARS || t.contains('?') {
        return MsgKind::Normal;
    }
    let w = words(t);
    if w.iter().any(|x| REQUEST.contains(&x.as_str())) {
        return MsgKind::Normal;
    }
    let (mut i, mut matched, mut leftover) = (0, false, 0);
    'scan: while i < w.len() {
        for phrase in CLOSURE {
            if w[i..].len() >= phrase.len()
                && w[i..i + phrase.len()]
                    .iter()
                    .zip(*phrase)
                    .all(|(a, b)| a == b)
            {
                matched = true;
                i += phrase.len();
                continue 'scan;
            }
        }
        if !FILLER.contains(&w[i].as_str()) {
            leftover += 1;
        }
        i += 1;
    }
    if matched && leftover <= 1 {
        MsgKind::Ack
    } else {
        MsgKind::Normal
    }
}

/// Room state the guard reads (and the server persists).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoomState {
    pub paused: bool,
    pub closed: bool,
    /// Agent messages that woke someone since the last human message.
    pub agent_turns: u32,
}

/// Facts about the message being sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MsgFacts {
    pub from_human: bool,
    pub expects_reply: bool,
    pub kind: MsgKind,
    /// `in_reply_to` chain length since the last human message (0 = not a reply).
    pub depth: u32,
    /// Same sender + room + normalised body seen within the echo window.
    pub echo: bool,
    pub priority: Priority,
}

/// The message-level verdict, before per-recipient checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoomVerdict {
    /// Candidate for waking; each recipient still gets [`decide_recipient`].
    Wake,
    /// Recorded for the next turn boundary (e.g. `Priority::Later`); not a suppression.
    Record(&'static str),
    /// Stored, no wakes.
    Suppress(&'static str),
    /// Budget exceeded: the server pauses the room (System message) and wakes no one.
    Pause,
}

/// Rules 1–6a at message level. Humans bypass the room rules (3–6): a human message is what
/// reopens and un-pauses a room, so the server resets the room state BEFORE calling this.
pub fn decide_message(m: &MsgFacts, room: &RoomState, lim: &Limits) -> RoomVerdict {
    if !m.expects_reply {
        return RoomVerdict::Suppress(NO_REPLY);
    }
    if m.kind != MsgKind::Normal {
        return RoomVerdict::Suppress("acknowledgement");
    }
    if !m.from_human {
        if room.closed {
            return RoomVerdict::Suppress("room closed");
        }
        if room.paused {
            return RoomVerdict::Suppress("room paused");
        }
        if room.agent_turns >= lim.max_agent_turns {
            return RoomVerdict::Pause;
        }
        if m.depth > lim.max_depth {
            return RoomVerdict::Suppress("reply depth");
        }
        if m.echo {
            return RoomVerdict::Suppress("duplicate");
        }
    }
    if m.priority == Priority::Later {
        return RoomVerdict::Record("later");
    }
    RoomVerdict::Wake
}

/// The reason [`decide_message`] gives for rule 1, the only suppression an answer overrides.
pub const NO_REPLY: &str = "no reply expected";

/// The exception to rule 1: a content FYI still wakes a recipient that is `waiting` on this
/// sender, i.e. its latest message in the room asked for a reply and the sender has not posted
/// there since. Acknowledgements, echoes, paused and closed rooms and `later` messages stay
/// quiet; the per-recipient checks still apply.
pub fn answer_wakes(verdict: RoomVerdict, m: &MsgFacts, room: &RoomState, waiting: bool) -> bool {
    verdict == RoomVerdict::Suppress(NO_REPLY)
        && m.kind == MsgKind::Normal
        && waiting
        && !m.echo
        && !room.paused
        && !room.closed
        && m.priority == Priority::Now
}

/// Per-recipient verdict for a message that passed [`decide_message`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipientVerdict {
    Wake,
    /// Stored for the next turn boundary (rate limited).
    Record(&'static str),
    Suppress(&'static str),
}

/// Rules 6b and 7: self, liveness, per-pair rate limit (`recent_wakes` = wakes from this sender to
/// this recipient within the rate window; humans are not rate limited).
pub fn decide_recipient(
    is_self: bool,
    alive: bool,
    from_human: bool,
    recent_wakes: u32,
    lim: &Limits,
) -> RecipientVerdict {
    if is_self {
        RecipientVerdict::Suppress("sender")
    } else if !alive {
        RecipientVerdict::Suppress("session ended")
    } else if !from_human && recent_wakes >= lim.rate_max {
        RecipientVerdict::Record("rate limited")
    } else {
        RecipientVerdict::Wake
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(kind: MsgKind) -> MsgFacts {
        MsgFacts {
            from_human: false,
            expects_reply: true,
            kind,
            depth: 0,
            echo: false,
            priority: Priority::Now,
        }
    }
    const L: Limits = Limits {
        max_agent_turns: MAX_AGENT_TURNS,
        max_depth: MAX_DEPTH,
        echo_window_secs: ECHO_WINDOW_SECS,
        rate_max: RATE_MAX,
        rate_window_secs: RATE_WINDOW_SECS,
    };

    #[test]
    fn acks_are_classified() {
        for b in [
            "ok",
            "OK.",
            "Done!",
            "thanks",
            "Thank you!",
            "got it, thanks",
            "Sounds good 👍",
            "me too",
            "Same here.",
            "yes, I'm done",
            "We're done here.",
            "great, all set on my side",
            "LGTM",
            "✅",
            "Roger that",
            "nothing else from me, signing off",
            "Thanks for the help",
            "Perfect, done, pushed.",
            "I’m done too. Thanks!",
        ] {
            assert_eq!(classify(b), MsgKind::Ack, "{b:?}");
        }
    }

    #[test]
    fn requests_and_content_are_normal() {
        for b in [
            "ok?",
            "Done. Could you review PR 12",
            "ok, now run the tests",
            "thanks, please merge it",
            "Done with the parser. Next I will refactor the lexer and add benchmarks.",
            "Can you check the build",
            "what about the migration",
            "ok but the CI is red",
            "I fixed the auth bug in login.rs",
            "",
            &"ok ".repeat(80),
        ] {
            assert_eq!(classify(b), MsgKind::Normal, "{b:?}");
        }
    }

    #[test]
    fn echo_hash_ignores_case_and_punctuation() {
        assert_eq!(body_hash("Done, pushed!"), body_hash("  done   pushed "));
        assert_ne!(body_hash("done pushed"), body_hash("done pulled"));
    }

    #[test]
    fn answers_override_only_rule_1() {
        let m = facts(MsgKind::Normal);
        let open = RoomState::default();
        let fyi = RoomVerdict::Suppress(NO_REPLY);
        assert!(answer_wakes(fyi, &m, &open, true));
        let ack = facts(MsgKind::Ack);
        assert!(
            !answer_wakes(fyi, &ack, &open, true),
            "an ack is not an answer"
        );
        assert!(!answer_wakes(
            RoomVerdict::Suppress("acknowledgement"),
            &m,
            &open,
            true
        ));
        assert!(!answer_wakes(fyi, &m, &open, false), "nobody waiting");
        assert!(!answer_wakes(
            RoomVerdict::Suppress("duplicate"),
            &m,
            &open,
            true
        ));
        let paused = RoomState {
            paused: true,
            ..Default::default()
        };
        assert!(!answer_wakes(fyi, &m, &paused, true));
        let mut echo = m;
        echo.echo = true;
        assert!(!answer_wakes(fyi, &echo, &open, true));
        let mut later = m;
        later.priority = Priority::Later;
        assert!(!answer_wakes(fyi, &later, &open, true));
    }

    #[test]
    fn rule1_no_reply_expected() {
        let mut m = facts(MsgKind::Normal);
        m.expects_reply = false;
        assert_eq!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Suppress("no reply expected")
        );
    }

    #[test]
    fn rule2_ack_never_wakes_even_from_humans() {
        let mut m = facts(MsgKind::Ack);
        assert!(matches!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Suppress(_)
        ));
        m.from_human = true;
        assert!(matches!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Suppress(_)
        ));
    }

    #[test]
    fn rule3_closed_room_blocks_agents_not_humans() {
        let room = RoomState {
            closed: true,
            ..Default::default()
        };
        let mut m = facts(MsgKind::Normal);
        assert_eq!(
            decide_message(&m, &room, &L),
            RoomVerdict::Suppress("room closed")
        );
        m.from_human = true;
        assert_eq!(decide_message(&m, &room, &L), RoomVerdict::Wake);
    }

    #[test]
    fn rule4_budget_pauses_then_paused_suppresses() {
        let m = facts(MsgKind::Normal);
        let under = RoomState {
            agent_turns: MAX_AGENT_TURNS - 1,
            ..Default::default()
        };
        assert_eq!(decide_message(&m, &under, &L), RoomVerdict::Wake);
        let at = RoomState {
            agent_turns: MAX_AGENT_TURNS,
            ..Default::default()
        };
        assert_eq!(decide_message(&m, &at, &L), RoomVerdict::Pause);
        let paused = RoomState {
            paused: true,
            ..Default::default()
        };
        assert_eq!(
            decide_message(&m, &paused, &L),
            RoomVerdict::Suppress("room paused")
        );
    }

    #[test]
    fn rule5_depth() {
        let mut m = facts(MsgKind::Normal);
        m.depth = MAX_DEPTH;
        assert_eq!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Wake
        );
        m.depth = MAX_DEPTH + 1;
        assert_eq!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Suppress("reply depth")
        );
    }

    #[test]
    fn rule6_echo_and_rate() {
        let mut m = facts(MsgKind::Normal);
        m.echo = true;
        assert_eq!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Suppress("duplicate")
        );
        assert_eq!(
            decide_recipient(false, true, false, RATE_MAX - 1, &L),
            RecipientVerdict::Wake
        );
        assert_eq!(
            decide_recipient(false, true, false, RATE_MAX, &L),
            RecipientVerdict::Record("rate limited")
        );
        assert_eq!(
            decide_recipient(false, true, true, RATE_MAX, &L),
            RecipientVerdict::Wake
        );
    }

    #[test]
    fn rule7_self_and_dead() {
        assert_eq!(
            decide_recipient(true, true, false, 0, &L),
            RecipientVerdict::Suppress("sender")
        );
        assert_eq!(
            decide_recipient(false, false, false, 0, &L),
            RecipientVerdict::Suppress("session ended")
        );
    }

    #[test]
    fn later_priority_records_without_waking() {
        let mut m = facts(MsgKind::Normal);
        m.priority = Priority::Later;
        assert_eq!(
            decide_message(&m, &RoomState::default(), &L),
            RoomVerdict::Record("later")
        );
    }

    /// Two agents that answer every wake with a closure line: the first ack ends it.
    #[test]
    fn ack_ping_pong_terminates() {
        let replies = [
            "I'm done",
            "me too",
            "yes I'm done",
            "great, all set",
            "thanks!",
        ];
        let mut room = RoomState::default();
        let mut woke = 0;
        for (i, body) in replies.iter().cycle().take(100).enumerate() {
            let m = MsgFacts {
                depth: i as u32,
                ..facts(classify(body))
            };
            match decide_message(&m, &room, &L) {
                RoomVerdict::Wake => {
                    woke += 1;
                    room.agent_turns += 1;
                }
                _ => break,
            }
        }
        assert_eq!(woke, 0, "pure acks never wake");
    }
}
