//! Wire protocol between `marrowd` and its clients (MCP servers, the CLI, hooks).
//!
//! Transport: one JSON object per line over the Unix socket at [`crate::paths::socket_path`].
//! Each connection sends one [`Request`] line and reads one [`Response`] line, then closes.
//! Connections are short-lived on purpose: nothing holds a socket open while an agent works.
//!
//! This file is the CONTRACT shared by every work package. Changing a type here means
//! coordinating with the headmaster first.

use serde::{Deserialize, Serialize};

/// Protocol version. Bump on any change an older daemon would get wrong: a client restarts a
/// daemon that reports a lower one (`client::ensure_running`). 2 added `Inbox.after`; 3 added
/// `Inbox.before` and dropped the turn budget and reply-depth cap (an older daemon still pauses).
pub const PROTOCOL_VERSION: u32 = 3;

/// Which agent product a session runs in.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[serde(rename_all = "kebab-case")]
pub enum Vendor {
    ClaudeCode,
    Codex,
    Opencode,
    Cursor,
    Gemini,
    /// A person typing in the dashboard or CLI. Human messages reset the loop guard.
    Human,
    Other,
}

/// `Now` wakes an idle recipient; `Later` waits for its next turn boundary (no extra turn spent).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    #[default]
    Now,
    Later,
}

/// How the daemon can push into a session so the model takes a turn.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum WakeAddress {
    /// Claude Code ≥2.1.224 per-session inbox socket: `CLAUDE_CODE_MESSAGING_SOCKET`
    /// (+ `CLAUDE_CODE_MESSAGING_TOKEN`, required on Windows, optional on unix).
    ClaudeSocket { path: String, token: Option<String> },
    /// Codex shared app-server control socket (`$CODEX_HOME/app-server-control/app-server-control.sock`)
    /// and the thread to drive with `turn/start` (idle) or `turn/steer` (mid-turn).
    CodexAppServer { socket: String, thread_id: String },
    /// opencode HTTP server and its session id (`POST /api/session/{id}/prompt`). Nothing
    /// constructs this yet: opencode does not tell an MCP server its server URL or credentials
    /// (see `wake/opencode.rs`), so opencode sessions register as `HookOnly`.
    OpencodeHttp {
        base_url: String,
        session_id: String,
    },
    /// No push path. Hooks deliver at the next turn boundary (Claude Code, Codex); a client
    /// without Marrow hooks (opencode, Cursor) sees its messages when it calls `mem_inbox`.
    HookOnly,
}

/// A registered live agent session.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SessionInfo {
    /// Daemon-assigned stable id, `s_<ulid>`. This is the address other agents use.
    pub session: String,
    pub vendor: Vendor,
    /// Display label, unique among live sessions of the same project as
    /// `{vendor}[-{what the agent asked for}]-{project}` (`claude-marrow`, `codex-marrow-2`). A label is NOT an identity; `session` is.
    pub label: String,
    /// Canonical project root (absolute path). Rooms and `all` are scoped to it.
    pub project: String,
    /// The agent process (claude / codex / opencode), used to resolve "who am I" and liveness.
    pub agent_pid: Option<u32>,
    /// Vendor-side id (Claude session id, Codex thread id, opencode session id), if known.
    pub external_id: Option<String>,
    pub wake: WakeAddress,
    /// Unix seconds.
    pub registered_at: i64,
    pub last_seen: i64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// Register (or refresh) a live session. Idempotent on (vendor, external_id) or agent_pid;
    /// for Codex, whose pid is an app-server shared by every thread, on the external id alone.
    Register {
        vendor: Vendor,
        project: String,
        label: Option<String>,
        agent_pid: Option<u32>,
        external_id: Option<String>,
        wake: WakeAddress,
    },
    Unregister {
        session: String,
    },
    /// Resolve the calling session. Any one key is enough; the daemon tries them in order:
    /// `wake_path` (e.g. the Claude socket path from the env), `external_id`, then `agent_pid`
    /// walked up the caller's process ancestry (`ancestor_pids`).
    Whoami {
        wake_path: Option<String>,
        external_id: Option<String>,
        ancestor_pids: Vec<u32>,
    },
    Send(SendRequest),
    /// Unread messages for `session`, oldest first. With `room`, that room's history instead.
    /// `after` starts past that message id without moving the session's cursor (the turn hook's
    /// watermark), so a reader that is not the agent never acks for it.
    Inbox {
        session: String,
        room: Option<String>,
        limit: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<i64>,
        /// With `room`: only messages older than this id (paging back through a long room).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<i64>,
    },
    /// Mark everything up to and including `until` read for this session (per-session cursor).
    Ack {
        session: String,
        until: i64,
    },
    Rooms {
        session: Option<String>,
        project: String,
        limit: Option<u32>,
    },
    /// Live sessions in a project (presence), so an agent knows who it can talk to.
    Presence {
        project: String,
    },
    Stats,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendRequest {
    /// Sender session id, or `"human"` for a person.
    pub from: String,
    pub project: String,
    /// Recipients: session ids, labels (resolved within `project`), `room:<id>`, or `all`
    /// (every live session in `project` except the sender). Empty + `room` = everyone in the room.
    #[serde(default)]
    pub to: Vec<String>,
    /// Existing room to speak in. None + `topic` = reuse the project's room with that topic, else open one.
    pub room: Option<String>,
    pub topic: Option<String>,
    pub body: String,
    pub in_reply_to: Option<i64>,
    /// False for FYIs and final statements: recorded and visible, but never wakes anyone.
    #[serde(default = "yes")]
    pub expects_reply: bool,
    #[serde(default)]
    pub priority: Priority,
    /// The sender is finished with this room. When every agent participant has closed it, the
    /// room is closed: further agent messages are recorded but wake no one until a human speaks.
    #[serde(default)]
    pub close: bool,
}

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    /// Stored durably; recipient will see it at its next turn boundary.
    Recorded,
    /// The vendor transport accepted the wake frame.
    Pushed,
    /// The vendor holds it (e.g. Claude session in bypass mode awaiting approval).
    Held,
    /// The recipient read or replied to it.
    Read,
    /// Stored, but the loop guard decided not to wake (reason in `note`).
    Suppressed,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Delivery {
    pub session: String,
    pub label: String,
    pub state: DeliveryState,
    pub note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct SendReceipt {
    pub msg_id: i64,
    pub room: String,
    pub deliveries: Vec<Delivery>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MsgKind {
    Normal,
    /// Classified as a pure acknowledgement/closure ("ok", "done", "thanks", "me too").
    /// Stored and shown, NEVER wakes anyone. This is what ends "I'm done" / "me too" loops.
    Ack,
    /// Daemon-generated notice (room paused, member left, ...). Never wakes.
    System,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Message {
    pub id: i64,
    pub room: String,
    pub topic: Option<String>,
    pub from_session: String,
    pub from_label: String,
    pub from_vendor: Vendor,
    pub body: String,
    pub in_reply_to: Option<i64>,
    pub expects_reply: bool,
    pub kind: MsgKind,
    /// Unix seconds.
    pub ts: i64,
    /// The reader's own delivery state for this message (unread `Inbox` only; None in room
    /// history). Lets the turn-boundary hook inject only what was NOT already pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliveryState>,
    /// A push of this message into the reader is under way right now (unread `Inbox` only). The
    /// turn-boundary hook leaves it for the push, and shows it later if the push fails.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_flight: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RoomSummary {
    pub room: String,
    pub topic: Option<String>,
    pub participants: Vec<String>,
    pub messages: u64,
    pub unread: u64,
    pub last: Option<String>,
    /// Id and unix time of the newest message.
    #[serde(default)]
    pub last_id: Option<i64>,
    #[serde(default)]
    pub last_ts: Option<i64>,
    /// Always false since protocol 3, which dropped the turn budget; kept so older readers parse.
    pub paused: bool,
    pub closed: bool,
    /// Agent messages that woke someone since the last human message (a count; nothing stops at it).
    #[serde(default)]
    pub agent_turns: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum Response {
    Ok,
    Pong { version: String, protocol: u32 },
    Session(SessionInfo),
    Sent(SendReceipt),
    Messages(Vec<Message>),
    Rooms(Vec<RoomSummary>),
    Sessions(Vec<SessionInfo>),
    Stats(serde_json::Value),
    Error { message: String },
}

/// What a waker is handed: everything needed to inject one message, already decided by the guard.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Envelope {
    pub msg_id: i64,
    pub room: String,
    pub topic: Option<String>,
    pub from_label: String,
    pub from_vendor: Vendor,
    /// Message body, already size-capped by the daemon.
    pub body: String,
    pub priority: Priority,
    pub expects_reply: bool,
}
