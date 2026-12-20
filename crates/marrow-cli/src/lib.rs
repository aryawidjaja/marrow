//! Command dispatch for the `marrow` CLI.
//!
//! Logic lives in [`run`] (which writes to a caller-supplied sink) so it can be tested
//! without spawning a process. `main.rs` is a thin wrapper.

use std::io::Write;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use marrow_daemon::client;
use marrow_daemon::protocol::{Priority, Request, Response, SendRequest};
use marrow_mcp::messaging;
use marrow_memdocs::{Frontmatter, Memory, MemoryKind, Provenance, Scope, Status};
use marrow_store::{knowledge_docs, ClaimScope, Query, Store};
use serde_json::{json, Value};

mod codex_hooks;
mod enrich;
mod setup;

/// Marrow: a markdown-native memory store for AI agents.
#[derive(Debug, Parser)]
#[command(name = "marrow", version, about)]
pub struct Cli {
    /// Project root containing (or to contain) the `.marrow` store.
    #[arg(long, default_value = ".", global = true)]
    pub root: PathBuf,
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Initialize a new store under <root>/.marrow.
    Init,
    /// Write a new memory.
    Add(AddArgs),
    /// Write a memory anchored to a code symbol, so it can be staleness-checked.
    Anchor(AnchorArgs),
    /// Print a memory by id.
    Read { id: String },
    /// Structured query over the index.
    Query(FilterArgs),
    /// Full-text search.
    Search {
        text: String,
        #[command(flatten)]
        filter: FilterArgs,
        /// Print `{asOf, usedEvidenceTokens, results:[...]}` JSON (for benchmark harnesses).
        #[arg(long)]
        json: bool,
        /// JSON: list the selected evidence oldest first, so the latest statement reads last.
        #[arg(long, requires = "json")]
        chronological: bool,
        /// JSON: merge passages of the same turn into one result, in passage order.
        #[arg(long, requires = "json")]
        group_turns: bool,
        /// JSON: spend up to N tokens of the budget on whole turns, taken in rank order from the
        /// best-ranked hits; the rest of the budget is filled with passages as usual.
        /// Implies --group-turns. 0 = off.
        #[arg(long, requires = "json", default_value_t = 0)]
        whole_turn_tokens: usize,
    },
    /// Bulk-load conversation turns from JSONL (`-` = stdin), one memory per line:
    /// `{"id", "text", "occurred_at"?, "speaker"?, "role"?}`. Re-importing an id is a no-op.
    /// Writes to `--root` itself (creating its store), never to a parent directory's store.
    Import {
        #[arg(long)]
        jsonl: PathBuf,
        /// Split turns longer than this many tokens into passages (each cites its turn). 0 = never.
        #[arg(long, default_value_t = 0)]
        chunk_tokens: usize,
        /// With enrich on: extract from every turn in the file, not only the newly imported ones
        /// (to retry after a failed extraction).
        #[arg(long)]
        enrich_all: bool,
    },
    /// LLM-assisted storing. `on` makes `marrow import` also send the imported turns to a cheap
    /// model and store the typed facts it extracts next to them; `off` (the default) sends
    /// nothing anywhere. The API key is read from the environment, never stored.
    Enrich {
        #[arg(value_enum, default_value = "status")]
        action: EnrichAction,
        /// Model id at the endpoint (with `on`).
        #[arg(long)]
        model: Option<String>,
        /// OpenAI-compatible base URL (with `on`), e.g. http://localhost:11434/v1 for Ollama.
        #[arg(long)]
        base_url: Option<String>,
    },
    /// Validate every stored memory against its schema.
    Validate,
    /// List code anchors that no longer match a repo.
    ListStale {
        /// Repo root to check anchors against.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
    },
    /// Supersede an existing memory with a new one.
    Supersede(SupersedeArgs),
    /// Rebuild the index from the markdown files.
    Doctor,
    /// Summary counts for the store.
    Status,
    /// Print the episodic / audit history.
    History {
        /// Show only the most recent N events.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Verify the audit chain is intact; `audit reads` lists who read your memories.
    Audit {
        #[command(subcommand)]
        what: Option<AuditCmd>,
    },
    /// Append an agent-authored event (observation, correction, note) to the ledger.
    Log {
        /// Event kind, e.g. "observe" or "correct".
        #[arg(long, default_value = "observe")]
        kind: String,
        #[arg(long, default_value = "cli")]
        by: String,
        summary: String,
    },
    /// Detect (or with --apply, perform) consolidation: stale, expired, and duplicates.
    Consolidate {
        /// Repo root to check code anchors against.
        #[arg(long, default_value = ".")]
        repo: PathBuf,
        /// Apply changes (merge duplicates, retire expired) instead of only reporting.
        #[arg(long)]
        apply: bool,
        /// Apply only if enough new memories have accumulated since the last pass (otherwise a
        /// no-op), so this can be run on a schedule without churning the store.
        #[arg(long)]
        if_due: bool,
    },
    /// Recall memories for a query and record the retrieval (so answers stay traceable).
    Recall {
        text: String,
        #[command(flatten)]
        filter: FilterArgs,
        #[arg(long, default_value = "cli")]
        by: String,
        /// Also return the memories connected to the matches, found by following links, shared
        /// topics and related meaning outward. 0 turns it off.
        #[arg(long, default_value_t = 3)]
        connect: usize,
    },
    /// Show a memory's provenance: who wrote it, its lineage, and how it's been used.
    Provenance { id: String },
    /// Register an advisory work-claim so parallel sessions don't collide.
    Claim(ClaimArgs),
    /// Release a work-claim by id, or with --session release every active claim that session holds.
    Release {
        /// Claim id to release (omit when using --session).
        claim_id: Option<String>,
        /// Release ALL active claims held by this session id (used when a session goes idle).
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "cli")]
        by: String,
    },
    /// List active work-claims; with a scope, only those that would collide.
    Claims {
        #[arg(long = "file")]
        files: Vec<String>,
        #[arg(long = "symbol")]
        symbols: Vec<String>,
        #[arg(long)]
        topic: Option<String>,
        #[arg(long)]
        feature: Option<String>,
        #[arg(long)]
        project: Option<String>,
    },
    /// Show the most recent activity-stream events across sessions (newest first).
    Activity {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Warm-start a session: announce it, then print active claims + relevant memory.
    Bootstrap {
        goal: String,
        #[arg(long, default_value = "default")]
        project: String,
        #[arg(long, default_value_t = 1500)]
        max_tokens: usize,
        #[arg(long, default_value = "cli")]
        by: String,
    },
    /// Record a unit of progress so other sessions see it in real time.
    Progress {
        summary: String,
        #[arg(long, default_value = "cli")]
        session: String,
        #[arg(long = "file")]
        files: Vec<String>,
        #[arg(long, default_value = "cli")]
        by: String,
    },
    /// Wire Marrow into this project + Claude Code in one step: register the MCP server (user
    /// scope), install the auto-capture hooks, and add a short CLAUDE.md guidance block.
    Setup {
        /// Install the hooks once at the user level (~/.claude) so every project is hands-free,
        /// instead of just this project's .claude.
        #[arg(long)]
        global: bool,
    },
    /// Undo `marrow setup`: remove the hooks, settings entries, slash command, guidance blocks and
    /// MCP registrations. Your memories in `.marrow/` are kept unless you pass --purge.
    Uninstall {
        /// Undo a `--global` setup (~/.claude) instead of this project's.
        #[arg(long)]
        global: bool,
        /// Also delete `.marrow/` — every memory in this project. There is no undo.
        #[arg(long)]
        purge: bool,
        /// Skip the confirmation prompt for --purge (for scripts and CI).
        #[arg(long)]
        yes: bool,
    },
    /// List the project's existing knowledge docs and tell the agent how to seed memory from
    /// them — a one-time onboarding step for an existing repo.
    Ingest,
    /// Update marrow to the latest version (detects brew/cargo/curl) and refresh hooks + MCP.
    Upgrade,
    /// Turn-boundary hook: messages for this session that were not pushed to it (each shown once),
    /// then what other sessions are doing. Prints nothing when there is nothing new.
    Watch {
        #[arg(long, default_value = "cli")]
        session: String,
        /// Read the hook payload (session_id) from stdin and print hook JSON (Claude Code, Codex).
        #[arg(long)]
        stdin: bool,
        /// The agent product running this hook: claude-code, codex, opencode, cursor.
        #[arg(long, default_value = "claude-code")]
        vendor: String,
        /// The hook this runs as: prompt (UserPromptSubmit), post-tool (PostToolUse: messages
        /// only, mid-turn) or stop (Stop: hands the agent unread messages as its next prompt, and
        /// waits for an answer to its own open question when nothing can push into it).
        #[arg(long, default_value = "prompt")]
        event: String,
        /// Stop only: the longest wait for that answer, in seconds.
        #[arg(long, default_value_t = 540)]
        wait: u64,
    },
    /// Choose the search backend: `none`/`hash` (keyword, default) or `fastembed`/`http`
    /// (semantic). Semantic needs a binary built with the matching feature.
    Embed {
        /// none | hash | fastembed | http
        provider: String,
        /// Endpoint for the `http` provider.
        #[arg(long)]
        url: Option<String>,
    },
    /// Cross-project hive: federate every registered brain on this machine into one second brain.
    Hub {
        #[command(subcommand)]
        cmd: HubCmd,
    },
    /// Share THIS project to a gateway "space" so its memory is shared with other machines or
    /// teammates. Every other project stays local and private. Machines using the same gateway +
    /// space + token share one brain. Nothing local is deleted. Spinal Cloud
    /// (https://spinal.cloud), the managed host built on Marrow, is one such gateway; you can also
    /// run your own. `share queue|approve|reject` decide which private memories become
    /// team-visible.
    #[command(args_conflicts_with_subcommands = true)]
    Share {
        #[command(subcommand)]
        action: Option<ShareCmd>,
        /// Gateway base URL, e.g. https://team.fly.dev.
        #[arg(long)]
        gateway: Option<String>,
        /// The space (shared-brain key) on the gateway. Same name on every machine = same brain.
        #[arg(long)]
        space: Option<String>,
        /// Bearer token / API key for the gateway.
        #[arg(long)]
        token: Option<String>,
    },
    /// Stop sharing this project — make it local and private again. Nothing is deleted.
    Unshare,
    /// Let a principal read one memory, or every memory of yours in a topic or area.
    Grant {
        /// e.g. `ed25519:1a2b…` or a server token name.
        principal: String,
        #[command(flatten)]
        target: GrantArgs,
        /// Stop applying after this long, e.g. 30d, 12h.
        #[arg(long)]
        expires: Option<String>,
    },
    /// Withdraw a grant.
    Revoke {
        principal: String,
        #[command(flatten)]
        target: GrantArgs,
    },
    /// The project's feature areas and how many memories each holds — the table of contents.
    Areas,
    /// Read the agent channel: the rooms your agents are talking in, and what was said.
    Inbox {
        /// Read one room in full instead of listing them.
        #[arg(long, alias = "thread")]
        room: Option<String>,
        /// Ledger fallback only (no daemon): messages addressed to this name are yours.
        #[arg(long, default_value = "all", hide = true)]
        me: String,
    },
    /// Message the agents live in this project, as a person. A person's message wakes them and
    /// reopens a room its agents closed.
    Send {
        body: String,
        /// Recipient label or session id (repeatable), or `all`. See `marrow who`.
        #[arg(long = "to")]
        to: Vec<String>,
        #[arg(long)]
        room: Option<String>,
        #[arg(long)]
        topic: Option<String>,
        /// No reply expected: wakes only an agent whose question it answers.
        #[arg(long)]
        fyi: bool,
        /// Deliver at each recipient's next turn instead of waking it now.
        #[arg(long)]
        later: bool,
    },
    /// Rooms in this project, most recent first.
    Rooms,
    /// Agent sessions live in this project right now.
    Who,
    /// Register or forget the calling agent session with marrowd (used by hooks).
    Session {
        #[command(subcommand)]
        cmd: SessionCmd,
    },
    /// The local messaging daemon.
    Daemon {
        #[command(subcommand)]
        cmd: DaemonCmd,
    },
    /// A cited handover brief for this project: open threads, recent decisions and why, landmines,
    /// who knows what, and where to start. Deterministic (no LLM), built from the store, the
    /// ledger, marrowd and git; with --to it holds only what that person may see.
    Handover {
        /// The recipient's principal; the brief is filtered to what they may read.
        #[arg(long)]
        to: Option<String>,
        /// How far back decisions, landmines and activity reach, e.g. 90d.
        #[arg(long, default_value = "90d")]
        since: String,
        /// Write the brief to this file instead of printing it.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// The project's policies, readable by everyone (.marrow/policy.toml).
    Policy {
        #[command(subcommand)]
        cmd: PolicyCmd,
    },
    /// Apply the departure policy to someone leaving: a dry run unless --apply. Needs legal
    /// review before use in EU workplaces.
    ///
    /// The policy lives in .marrow/policy.toml under [departure].
    /// team_memories = "keep" (default) | "transfer:<principal>": ownership of the leaver's
    /// team-visible memories moves to the successor. Nobody re-signs as the successor: the original
    /// signer stays, and each transfer is a signed `transfer` event in the audit ledger.
    /// private_memories = "stay-private" (default) | "expire:<days>": private memories are NEVER
    /// exposed by a departure; at most they are given an expiry.
    ///
    /// Legal: have an employment lawyer review this policy before using it in EU workplaces (works
    /// councils, e.g. BetrVG §87, and the GDPR apply).
    #[command(verbatim_doc_comment)]
    Departure {
        /// The leaver's principal.
        principal: String,
        /// Do it (otherwise only show what would happen).
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum EnrichAction {
    On,
    Off,
    Status,
}

#[derive(Debug, Subcommand)]
pub enum PolicyCmd {
    /// Print the policy in force (defaults when there is no policy file).
    Show,
}

#[derive(Debug, Subcommand)]
pub enum SessionCmd {
    /// Register (or refresh) the agent that runs this command. Idempotent.
    Register {
        /// claude-code | codex | opencode | cursor | gemini
        #[arg(long, default_value = "claude-code")]
        vendor: String,
        /// The vendor's session/thread id.
        #[arg(long)]
        external_id: Option<String>,
        /// Read the hook payload from stdin (`session_id` becomes the external id).
        #[arg(long)]
        stdin: bool,
        /// Your role in the label, e.g. `headmaster` (label: vendor-model-name-project).
        #[arg(long)]
        name: Option<String>,
        /// Your model in the label, e.g. `opus-5.5`.
        #[arg(long)]
        model: Option<String>,
    },
    /// Forget a session (default: the calling one).
    Unregister {
        #[arg(long)]
        session: Option<String>,
        #[arg(long, default_value = "claude-code")]
        vendor: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum DaemonCmd {
    /// Is marrowd running, and what does it hold?
    Status,
    /// Stop marrowd (it restarts on demand).
    Stop,
}

/// Deciding which nominated memories become team-visible. Only a human runs these.
#[derive(Debug, Subcommand)]
pub enum ShareCmd {
    /// Memories nominated for the team, with what the secret scan found.
    Queue,
    /// Make a memory team-visible. Refused while it looks like it holds a secret, unless --force.
    Approve {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// Drop a nomination; the memory stays private.
    Reject { id: String },
}

#[derive(Debug, Subcommand)]
pub enum AuditCmd {
    /// Reads of your memories by other people, newest first.
    Reads {
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
}

/// What a grant covers: exactly one of a memory, a topic, or an area.
#[derive(Debug, clap::Args)]
#[group(required = true, multiple = false)]
pub struct GrantArgs {
    #[arg(long)]
    id: Option<String>,
    #[arg(long)]
    topic: Option<String>,
    #[arg(long)]
    area: Option<String>,
}

impl GrantArgs {
    fn target(self) -> marrow_store::GrantTarget {
        use marrow_store::GrantTarget;
        match (self.id, self.topic, self.area) {
            (Some(id), _, _) => GrantTarget::Id(id),
            (_, Some(topic), _) => GrantTarget::Topic(topic),
            (_, _, Some(area)) => GrantTarget::Area(area),
            // clap's required group guarantees one of the three.
            _ => GrantTarget::Area(String::new()),
        }
    }
}

/// Subcommands for the cross-project hub.
#[derive(Debug, Subcommand)]
pub enum HubCmd {
    /// Register a project into the hive so its knowledge joins cross-project recall (defaults to --root).
    Register {
        /// Display name for the project (defaults to the directory name).
        #[arg(long)]
        name: Option<String>,
    },
    /// Remove a project from the hive by name or path.
    Forget { key: String },
    /// List the projects currently in the hive.
    List,
    /// Recall across every registered brain — what does the whole hive know about this?
    Recall {
        text: String,
        #[arg(long, default_value_t = 8)]
        limit: usize,
    },
    /// What agents in other projects are doing right now (newest first).
    Activity {
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Save a shared core memory (about you, or cross-project) that every project can see.
    Remember {
        body: String,
        #[arg(long)]
        topic: Option<String>,
    },
}

/// Arguments for `marrow claim`.
#[derive(Debug, clap::Args)]
pub struct ClaimArgs {
    /// What you're about to do, e.g. "refactor auth to async".
    pub intent: String,
    /// Your session id.
    #[arg(long, default_value = "cli")]
    pub session: String,
    /// A file or `dir/*` glob you'll touch (repeatable).
    #[arg(long = "file")]
    pub files: Vec<String>,
    /// A code symbol you'll touch (repeatable).
    #[arg(long = "symbol")]
    pub symbols: Vec<String>,
    #[arg(long)]
    pub topic: Option<String>,
    #[arg(long)]
    pub feature: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    /// Lease length in seconds (default 15 minutes). Leases renew automatically on progress, so
    /// active work keeps its claim while abandoned claims free up quickly.
    #[arg(long, default_value_t = 900)]
    pub ttl_secs: i64,
    #[arg(long, default_value = "cli")]
    pub by: String,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum KindArg {
    Fact,
    Decision,
    Entity,
}

impl From<KindArg> for MemoryKind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::Fact => MemoryKind::Fact,
            KindArg::Decision => MemoryKind::Decision,
            KindArg::Entity => MemoryKind::Entity,
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct AddArgs {
    #[arg(long, value_enum)]
    pub kind: KindArg,
    #[arg(long)]
    pub topic: Option<String>,
    /// The feature area this memory belongs to (auth, billing, infra). Reuse the project's
    /// existing areas — see `marrow areas`.
    #[arg(long)]
    pub area: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    /// Who is writing this memory (provenance).
    #[arg(long, default_value = "cli")]
    pub by: String,
    #[arg(long = "tag")]
    pub tags: Vec<String>,
    /// The memory body.
    pub body: String,
}

#[derive(Debug, clap::Args)]
pub struct AnchorArgs {
    #[arg(long, value_enum)]
    pub kind: KindArg,
    #[arg(long)]
    pub topic: Option<String>,
    /// The feature area this memory belongs to (auth, billing, infra). Reuse the project's
    /// existing areas — see `marrow areas`.
    #[arg(long)]
    pub area: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long, default_value = "cli")]
    pub by: String,
    /// Repo root the symbol lives in.
    #[arg(long, default_value = ".")]
    pub repo: PathBuf,
    /// File containing the symbol, relative to --repo.
    #[arg(long)]
    pub file: String,
    /// Qualified symbol name, e.g. "Foo::bar".
    #[arg(long)]
    pub symbol: String,
    pub body: String,
}

#[derive(Debug, clap::Args)]
pub struct SupersedeArgs {
    pub old_id: String,
    #[arg(long, value_enum)]
    pub kind: KindArg,
    #[arg(long)]
    pub topic: Option<String>,
    /// The feature area this memory belongs to (auth, billing, infra).
    #[arg(long)]
    pub area: Option<String>,
    #[arg(long, default_value = "cli")]
    pub by: String,
    pub body: String,
}

#[derive(Debug, Default, clap::Args)]
pub struct FilterArgs {
    #[arg(long, value_enum)]
    pub kind: Option<KindArg>,
    #[arg(long)]
    pub topic: Option<String>,
    #[arg(long)]
    pub project: Option<String>,
    #[arg(long)]
    pub tag: Option<String>,
    #[arg(long)]
    pub min_confidence: Option<f64>,
    #[arg(long)]
    pub max_tokens: Option<usize>,
    #[arg(long)]
    pub limit: Option<usize>,
    /// Include expired memories.
    #[arg(long)]
    pub include_expired: bool,
    /// Hybrid search weight: 0 = keyword only, 1 = semantic only.
    #[arg(long)]
    pub weight: Option<f64>,
    /// Only memories valid at or before this RFC3339 time.
    #[arg(long, value_parser = parse_rfc3339)]
    pub as_of: Option<String>,
    /// Also return up to N memories from just before and after each hit (surrounding turns).
    #[arg(long, default_value_t = 0)]
    pub context: usize,
}

fn parse_rfc3339(s: &str) -> Result<String, String> {
    marrow_store::util::normalize_rfc3339(s).ok_or_else(|| format!("'{s}' is not RFC3339"))
}

impl FilterArgs {
    fn to_query(&self) -> Query {
        Query {
            kind: self.kind.map(Into::into),
            status: Some(Status::Active),
            topic: self.topic.clone(),
            project_id: self.project.clone(),
            tag: self.tag.clone(),
            min_confidence: self.min_confidence,
            max_tokens: self.max_tokens,
            limit: self.limit,
            exclude_expired: !self.include_expired,
            hybrid_weight: self.weight,
            as_of: self.as_of.clone(),
            context: self.context,
            viewer: None,
        }
    }
}

/// Run a parsed CLI command, writing user output to `out`.
pub fn run(cli: Cli, out: &mut impl Write) -> Result<(), String> {
    let Some(cmd) = cli.cmd else {
        return welcome(out);
    };
    match cmd {
        Cmd::Init => {
            Store::init(&cli.root).map_err(|e| e.to_string())?;
            writeln!(
                out,
                "Initialized Marrow store at {}/.marrow",
                cli.root.display()
            )
            .ok();
            Ok(())
        }
        Cmd::Add(args) => {
            let store = open(&cli.root)?;
            let mut memory = build_memory(
                args.kind.into(),
                args.topic,
                args.area,
                args.project,
                args.by,
                args.tags,
                args.body,
            );
            let id = store.write(&mut memory).map_err(|e| e.to_string())?;
            writeln!(out, "{id}").ok();
            Ok(())
        }
        Cmd::Anchor(args) => {
            let store = open(&cli.root)?;
            let mut memory = build_memory(
                args.kind.into(),
                args.topic,
                args.area,
                args.project,
                args.by,
                vec![],
                args.body,
            );
            let id = store
                .write_anchored(&args.repo, &args.file, &args.symbol, &mut memory)
                .map_err(|e| e.to_string())?;
            writeln!(out, "{id}").ok();
            Ok(())
        }
        Cmd::Read { id } => {
            let store = open(&cli.root)?;
            match store.read(&id).map_err(|e| e.to_string())? {
                Some(m) => {
                    write!(out, "{}", marrow_memdocs::to_markdown(&m)).ok();
                    Ok(())
                }
                None => Err(format!("no memory with id {id}")),
            }
        }
        Cmd::Query(filter) => {
            let store = open(&cli.root)?;
            let hits = store.query(&filter.to_query()).map_err(|e| e.to_string())?;
            print_memories(&hits, out);
            Ok(())
        }
        Cmd::Search {
            text,
            filter,
            json,
            chronological,
            group_turns,
            whole_turn_tokens,
        } => {
            let store = open(&cli.root)?;
            let mut q = filter.to_query();
            if json {
                // Packed below, strictly, on the content alone: take the whole ranked pool.
                (q.max_tokens, q.limit) = (None, None);
            }
            let hits = store.search(&text, &q).map_err(|e| e.to_string())?;
            if json {
                let layout = Layout {
                    chronological,
                    group_turns: group_turns || whole_turn_tokens > 0,
                    whole_turn_tokens,
                };
                let evidence = search_json(&store, &hits, &filter, layout);
                writeln!(out, "{evidence}").ok();
            } else {
                print_memories(&hits, out);
            }
            Ok(())
        }
        Cmd::Import {
            jsonl,
            chunk_tokens,
            enrich_all,
        } => import(&cli.root, &jsonl, chunk_tokens, enrich_all, out),
        Cmd::Enrich {
            action,
            model,
            base_url,
        } => enrich_cmd(&cli.root, action, model, base_url, out),
        Cmd::Validate => {
            let store = open(&cli.root)?;
            let mut problems = 0;
            for row in store.list().map_err(|e| e.to_string())? {
                if let Some(m) = store.read(&row.id).map_err(|e| e.to_string())? {
                    if let Err(violations) = marrow_memdocs::validate(&m) {
                        problems += violations.len();
                        for v in violations {
                            writeln!(out, "{}: {v}", row.id).ok();
                        }
                    }
                }
            }
            writeln!(out, "{problems} problem(s)").ok();
            if problems == 0 {
                Ok(())
            } else {
                Err(format!("{problems} validation problem(s)"))
            }
        }
        Cmd::ListStale { repo } => {
            let store = open(&cli.root)?;
            let stale = store.list_stale(&repo).map_err(|e| e.to_string())?;
            for hit in &stale {
                let reloc = hit
                    .relocated_to
                    .as_deref()
                    .map(|r| format!(" -> {r}"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "STALE {} {} ({}){reloc}",
                    hit.memory_id, hit.symbol, hit.file_path
                )
                .ok();
            }
            writeln!(out, "{} stale anchor(s)", stale.len()).ok();
            Ok(())
        }
        Cmd::Supersede(args) => {
            let store = open(&cli.root)?;
            let mut memory = build_memory(
                args.kind.into(),
                args.topic,
                args.area,
                None,
                args.by,
                vec![],
                args.body,
            );
            let id = store
                .supersede(&args.old_id, &mut memory)
                .map_err(|e| e.to_string())?;
            writeln!(out, "{id}").ok();
            Ok(())
        }
        Cmd::Doctor => {
            let store = open(&cli.root)?;
            let n = store.reindex().map_err(|e| e.to_string())?;
            let embedded = store.embed_pending().map_err(|e| e.to_string())?;
            writeln!(out, "Reindexed {n} mem(s); embedded {embedded}").ok();
            if let Some(warning) = setup::marrowd_missing() {
                writeln!(out, "{warning}").ok();
            }
            Ok(())
        }
        Cmd::Status => {
            if let Some(remote) = marrow_store::SharedRemote::load(&cli.root) {
                writeln!(
                    out,
                    "sharing: shared to space '{}' on {}. `marrow unshare` to go local.",
                    remote.space, remote.url
                )
                .ok();
                match marrow_mcp::remote::forward_to(
                    &remote.url,
                    remote.token.as_deref(),
                    &remote.space,
                    "mem_status",
                    &json!({}),
                ) {
                    Ok(status) => {
                        writeln!(out, "gateway: reachable.").ok();
                        let status: serde_json::Value =
                            serde_json::from_str(&status).map_err(|e| e.to_string())?;
                        writeln!(out, "total: {}", status["total"].as_u64().unwrap_or(0)).ok();
                        if let Some(counts) = status["by_kind"].as_object() {
                            for (kind, count) in counts {
                                writeln!(out, "  {kind}: {count}").ok();
                            }
                        }
                    }
                    Err(e) if e.starts_with("marrow backbone unreachable") => {
                        writeln!(
                            out,
                            "gateway: unreachable right now — {e}. The share is still configured; check that a host is online, then retry."
                        )
                        .ok();
                    }
                    Err(e) => {
                        writeln!(
                            out,
                            "gateway: reachable, but rejected the request — {e}. Check the space name and token, then run `marrow unshare` and re-share if they've changed."
                        )
                        .ok();
                    }
                }
                return Ok(());
            }
            writeln!(out, "sharing: local (private to this machine).").ok();
            let store = open(&cli.root)?;
            let rows = store.list().map_err(|e| e.to_string())?;
            writeln!(out, "total: {}", rows.len()).ok();
            for kind in ["fact", "decision", "entity", "session", "skill"] {
                let n = rows.iter().filter(|r| r.kind == kind).count();
                if n > 0 {
                    writeln!(out, "  {kind}: {n}").ok();
                }
            }
            match (store.embedding_provider(), store.semantic_active()) {
                ("fastembed" | "http", true) => writeln!(out, "search: semantic").ok(),
                ("fastembed" | "http", false) => writeln!(
                    out,
                    "search: keyword — '{}' is configured but unavailable in this binary; reinstall with the matching embedding feature.",
                    store.embedding_provider()
                )
                .ok(),
                _ if marrow_store::semantic_supported() => writeln!(
                    out,
                    "search: keyword — turn on semantic recall with `marrow embed fastembed`."
                )
                .ok(),
                _ => writeln!(
                    out,
                    "search: keyword — this build has no semantic support; install the marrow-semantic formula for meaning-based recall."
                )
                .ok(),
            };
            Ok(())
        }
        Cmd::History { limit } => {
            let store = open(&cli.root)?;
            let events = store.history().map_err(|e| e.to_string())?;
            let start = limit.map(|n| events.len().saturating_sub(n)).unwrap_or(0);
            for e in &events[start..] {
                let mem = e.memory_id.as_deref().unwrap_or("-");
                writeln!(
                    out,
                    "{}  {}  {}  {}  {} [{mem}]",
                    e.seq, e.ts, e.kind, e.actor, e.summary
                )
                .ok();
            }
            writeln!(out, "{} event(s)", events.len()).ok();
            Ok(())
        }
        Cmd::Audit {
            what: Some(AuditCmd::Reads { limit }),
        } => {
            let store = open(&cli.root)?;
            let reads = store.reads(limit).map_err(|e| e.to_string())?;
            if reads.is_empty() {
                writeln!(out, "no one else has read your memories").ok();
            }
            for r in reads {
                writeln!(
                    out,
                    "{} {} read {} {} via {}",
                    r.ts,
                    r.viewer,
                    r.memory_id,
                    if r.topic.is_empty() { "-" } else { &r.topic },
                    r.via
                )
                .ok();
            }
            Ok(())
        }
        Cmd::Audit { what: None } => {
            let store = open(&cli.root)?;
            if let Err(seq) = store.verify_log() {
                return Err(format!("audit chain broken at seq {seq}"));
            }
            let n = store.history().map_err(|e| e.to_string())?.len();

            // The ledger proves no event was rewritten. It cannot prove nobody edited a memory file
            // on disk behind Marrow's back — that is what the per-memory signature is for, so when
            // signing is on, check every one.
            let mut checked = 0usize;
            let mut forged: Vec<String> = Vec::new();
            for row in store.list().map_err(|e| e.to_string())? {
                let Some(m) = store.read(&row.id).map_err(|e| e.to_string())? else {
                    continue;
                };
                match store.verify(&m) {
                    Some(true) => checked += 1,
                    Some(false) => forged.push(m.frontmatter.id.clone()),
                    None => {}
                }
            }
            if !forged.is_empty() {
                return Err(format!(
                    "{} memor{} changed on disk without going through Marrow: {}",
                    forged.len(),
                    if forged.len() == 1 { "y" } else { "ies" },
                    forged.join(", ")
                ));
            }
            if checked > 0 {
                writeln!(
                    out,
                    "audit ok: {n} event(s), chain intact; {checked} memor{} signed and unaltered",
                    if checked == 1 { "y" } else { "ies" }
                )
                .ok();
            } else {
                writeln!(out, "audit ok: {n} event(s), chain intact").ok();
            }
            Ok(())
        }
        Cmd::Log { kind, by, summary } => {
            let store = open(&cli.root)?;
            store
                .log_event(&kind, &by, &summary)
                .map_err(|e| e.to_string())?;
            writeln!(out, "logged").ok();
            Ok(())
        }
        Cmd::Consolidate {
            repo,
            apply,
            if_due,
        } => {
            let store = open(&cli.root)?;
            if if_due {
                match store.consolidate_if_due(&repo).map_err(|e| e.to_string())? {
                    Some(o) => writeln!(
                        out,
                        "applied: {} deprecated, {} merged, {} conflicts resolved",
                        o.deprecated, o.merged, o.conflicts_resolved
                    )
                    .ok(),
                    None => writeln!(out, "consolidation not due").ok(),
                };
            } else if apply {
                let o = store.consolidate_apply(&repo).map_err(|e| e.to_string())?;
                writeln!(
                    out,
                    "applied: {} deprecated, {} merged, {} conflicts resolved",
                    o.deprecated, o.merged, o.conflicts_resolved
                )
                .ok();
            } else {
                let r = store.consolidate(&repo).map_err(|e| e.to_string())?;
                let related: usize = r.clusters.iter().map(|c| c.others.len()).sum();
                writeln!(
                    out,
                    "stale: {}, expired: {}, related memories: {} (in {} cluster(s))",
                    r.stale.len(),
                    r.expired.len(),
                    related,
                    r.clusters.len(),
                )
                .ok();
                for cluster in r.clusters {
                    writeln!(
                        out,
                        "  review cluster: keep {} <- {}",
                        cluster.keep,
                        cluster.others.join(", ")
                    )
                    .ok();
                }
            }
            Ok(())
        }
        Cmd::Recall {
            text,
            filter,
            by,
            connect,
        } => {
            let store = open(&cli.root)?;
            if connect == 0 {
                let hits = store
                    .recall(&text, &filter.to_query(), &by)
                    .map_err(|e| e.to_string())?;
                print_memories(&hits, out);
                return Ok(());
            }
            let r = store
                .recall_connected(&text, &filter.to_query(), &by, connect)
                .map_err(|e| e.to_string())?;
            print_memories(&r.seeds, out);
            if !r.neighbors.is_empty() {
                writeln!(out, "\nconnected:").ok();
                for n in &r.neighbors {
                    let topic = n.memory.frontmatter.topic.as_deref().unwrap_or("-");
                    let snippet: String = n
                        .memory
                        .body
                        .trim()
                        .lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(70)
                        .collect();
                    writeln!(
                        out,
                        "  {}  {topic} — {snippet}  ({} hop{}, via {})",
                        n.memory.frontmatter.id,
                        n.hops,
                        if n.hops == 1 { "" } else { "s" },
                        n.via.join("+"),
                    )
                    .ok();
                }
            }
            Ok(())
        }
        Cmd::Provenance { id } => {
            let store = open(&cli.root)?;
            match store.provenance(&id).map_err(|e| e.to_string())? {
                Some(t) => {
                    writeln!(out, "memory {} — written by {}", t.id, t.written_by).ok();
                    if !t.sources.is_empty() {
                        writeln!(out, "  sources: {}", t.sources.join(", ")).ok();
                    }
                    for r in &t.supersedes {
                        writeln!(
                            out,
                            "  supersedes {} [{}] {}",
                            r.id,
                            r.kind,
                            r.topic.as_deref().unwrap_or("-")
                        )
                        .ok();
                    }
                    for r in &t.superseded_by {
                        writeln!(out, "  superseded by {} [{}]", r.id, r.kind).ok();
                    }
                    writeln!(out, "  history:").ok();
                    for e in &t.events {
                        writeln!(out, "    #{} {} {} — {}", e.seq, e.ts, e.kind, e.summary).ok();
                    }
                    Ok(())
                }
                None => Err(format!("no memory with id {id}")),
            }
        }
        Cmd::Claim(a) => {
            let store = open(&cli.root)?;
            let scope = ClaimScope {
                files: a.files,
                symbols: a.symbols,
                topic: a.topic,
                feature: a.feature,
                project_id: a.project.unwrap_or_default(),
            };
            let c = store
                .claim(&a.session, &a.by, scope, &a.intent, a.ttl_secs)
                .map_err(|e| e.to_string())?;
            writeln!(out, "{}", c.id).ok();
            Ok(())
        }
        Cmd::Release {
            claim_id,
            session,
            by,
        } => {
            let store = open(&cli.root)?;
            if let Some(sid) = session {
                let mine: Vec<_> = store
                    .active_claims()
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter(|c| c.session_id == sid)
                    .collect();
                for c in &mine {
                    store.release(&c.id, &by).map_err(|e| e.to_string())?;
                }
                writeln!(out, "released {} claim(s) for session {sid}", mine.len()).ok();
            } else if let Some(id) = claim_id {
                store.release(&id, &by).map_err(|e| e.to_string())?;
                writeln!(out, "released {id}").ok();
            } else {
                return Err("provide a claim id or --session <id>".to_string());
            }
            Ok(())
        }
        Cmd::Claims {
            files,
            symbols,
            topic,
            feature,
            project,
        } => {
            let store = open(&cli.root)?;
            let scope = ClaimScope {
                files,
                symbols,
                topic,
                feature,
                project_id: project.unwrap_or_default(),
            };
            let scoped = !scope.files.is_empty()
                || !scope.symbols.is_empty()
                || scope.topic.is_some()
                || scope.feature.is_some();
            let found = if scoped {
                store.claims_overlapping(&scope)
            } else {
                store.active_claims()
            }
            .map_err(|e| e.to_string())?;
            for c in &found {
                writeln!(out, "{}  [{}]  {}", c.id, c.session_id, c.intent).ok();
            }
            writeln!(out, "{} active claim(s)", found.len()).ok();
            Ok(())
        }
        Cmd::Activity { limit } => {
            let store = open(&cli.root)?;
            let events = store.activity(limit).map_err(|e| e.to_string())?;
            for e in &events {
                writeln!(
                    out,
                    "{}  {}  {}  {} — {}",
                    e.seq, e.ts, e.kind, e.actor, e.summary
                )
                .ok();
            }
            writeln!(out, "{} event(s)", events.len()).ok();
            Ok(())
        }
        Cmd::Bootstrap {
            goal,
            project,
            max_tokens,
            by,
        } => {
            if let Some(remote) = marrow_store::SharedRemote::load(&cli.root) {
                writeln!(
                    out,
                    "sharing: THIS PROJECT IS SHARED to space '{}' on {} — your mem_* tools read and write that shared brain (recall from it before answering). Other machines on the same space see your writes. File claims stay per-machine for now.",
                    remote.space, remote.url
                )
                .ok();
                let brief = marrow_mcp::tools::dispatch(
                    &cli.root,
                    "mem_bootstrap",
                    &json!({
                        "goal": goal,
                        "project": project,
                        "max_tokens": max_tokens,
                        "by": by,
                    }),
                )?;
                writeln!(out, "{brief}").ok();
                return Ok(());
            }
            let store = open(&cli.root)?;
            let brief = store
                .bootstrap(&goal, &project, &by, max_tokens)
                .map_err(|e| e.to_string())?;
            // The same capped manifest `mem_bootstrap` returns: a map of the brain, no bodies.
            write!(
                out,
                "{}",
                marrow_mcp::tools::manifest(&store, &cli.root, &brief)
            )
            .ok();
            Ok(())
        }
        Cmd::Progress {
            summary,
            session,
            files,
            by,
        } => {
            let store = open(&cli.root)?;
            store
                .progress(&session, &by, &summary, &files)
                .map_err(|e| e.to_string())?;
            writeln!(out, "recorded").ok();
            Ok(())
        }
        Cmd::Setup { global } => setup::run(&cli.root, global, out),
        Cmd::Uninstall { global, purge, yes } => {
            if purge && !yes {
                return Err(
                    "--purge deletes every memory in .marrow/ and cannot be undone; re-run with --yes to confirm"
                        .into(),
                );
            }
            setup::uninstall(&cli.root, global, purge, out)
        }
        Cmd::Upgrade => setup::upgrade(out),
        Cmd::Ingest => {
            let docs = knowledge_docs(&cli.root);
            write!(out, "{}", ingest_report(&docs)).ok();
            Ok(())
        }
        Cmd::Inbox { room, me } => {
            if let Some(text) = daemon_inbox(&cli.root, room.as_deref()) {
                write!(out, "{text}").ok();
                return Ok(());
            }
            let thread = room;
            let store = if marrow_store::Hub::active() {
                marrow_store::Hub::open()
                    .and_then(|h| h.core())
                    .map_err(|e| e.to_string())?
            } else {
                open(&cli.root)?
            };
            let names = vec![me.clone()];
            if let Some(t) = thread {
                for m in store.thread(&t).map_err(|e| e.to_string())? {
                    writeln!(out, "{:>10}: {}", m.from, m.body.trim()).ok();
                }
                return Ok(());
            }
            let rooms = store.rooms(&names, 20).map_err(|e| e.to_string())?;
            if rooms.is_empty() {
                writeln!(out, "no rooms yet — agents talk here with mem_ask.").ok();
                return Ok(());
            }
            for r in &rooms {
                let unread = if r.unread > 0 {
                    format!(" · {} unread", r.unread)
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "[{}]{unread}\n  {} message(s) · {}\n  last — {}: {}\n  {}",
                    r.topic,
                    r.messages,
                    r.participants.join(", "),
                    r.last_from,
                    r.last_body,
                    r.thread,
                )
                .ok();
            }
            Ok(())
        }
        Cmd::Watch {
            session,
            stdin,
            vendor,
            event,
            wait,
        } => {
            let payload = if stdin { hook_payload() } else { Value::Null };
            let session = payload["session_id"]
                .as_str()
                .map(String::from)
                .unwrap_or(session);
            let ext = (session != "cli").then(|| session.clone());
            let project = messaging::project_key(&cli.root);
            let vendor = messaging::vendor_from(&vendor);
            match event.as_str() {
                "prompt" => {}
                // Mid-turn: messages only (the activity report waits for the next prompt), as
                // extra context the model sees with its next request. A subagent's tool call
                // carries its parent's session id plus an `agent_id`: the mail is the parent's.
                "post-tool" => {
                    if payload["agent_id"].as_str().is_some_and(|a| !a.is_empty()) {
                        return Ok(());
                    }
                    if let Some(text) = messaging::turn_notice(&project, vendor, ext) {
                        let j = json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}});
                        writeln!(out, "{j}").ok();
                    }
                    return Ok(());
                }
                // Turn end: unread mail becomes the next prompt ({"decision":"block"} continues
                // the turn with `reason` as a new user prompt). Printing nothing lets it stop.
                "stop" => {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(wait);
                    loop {
                        if let Some(text) = messaging::turn_notice(&project, vendor, ext.clone()) {
                            writeln!(out, "{}", json!({"decision": "block", "reason": text})).ok();
                            return Ok(());
                        }
                        if std::time::Instant::now() >= deadline
                            || !messaging::awaits_reply(&project, vendor, ext.clone())
                        {
                            return Ok(());
                        }
                        std::thread::sleep(std::time::Duration::from_secs(2));
                    }
                }
                other => return Err(format!("unknown hook event `{other}`")),
            }
            if let (true, Some(id)) = (stdin, &ext) {
                messaging::revive(&project, vendor, id);
            }
            let mut text = messaging::turn_notice(&project, vendor, ext).unwrap_or_default();
            if let Ok(store) = Store::open(&cli.root) {
                match watch_report(&store, &session) {
                    Ok(report) => text.push_str(&report),
                    // The notice is past its watermark: print it, or its messages are lost.
                    Err(e) if text.is_empty() => return Err(e),
                    Err(_) => {}
                }
            }
            if stdin && !text.is_empty() {
                let j = json!({"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": text}});
                writeln!(out, "{j}").ok();
            } else {
                write!(out, "{text}").ok();
            }
            Ok(())
        }
        Cmd::Send {
            body,
            to,
            room,
            topic,
            fyi,
            later,
        } => {
            let project = messaging::project_key(&cli.root);
            let from = if at_terminal() {
                "human".to_string()
            } else {
                // No terminal: an agent's tool shell. It speaks as that agent's session, so the
                // loop guard applies in full and replies reach the agent.
                client::ensure_running()?;
                messaging::shell_session(&project)
                    .map_err(messaging::Fail::message)?
                    .session
            };
            let req = Request::Send(SendRequest {
                from,
                project,
                to,
                room,
                topic,
                body,
                in_reply_to: None,
                expects_reply: !fyi,
                priority: if later {
                    Priority::Later
                } else {
                    Priority::Now
                },
                close: false,
            });
            match messaging::rpc_ensure(req).map_err(messaging::Fail::message)? {
                Response::Sent(r) => writeln!(out, "{}", messaging::receipt(&r)).ok(),
                r => return Err(format!("unexpected daemon reply: {r:?}")),
            };
            Ok(())
        }
        Cmd::Rooms => {
            let req = Request::Rooms {
                session: None,
                project: messaging::project_key(&cli.root),
                limit: Some(50),
            };
            match messaging::rpc_ensure(req).map_err(messaging::Fail::message)? {
                Response::Rooms(r) => write!(out, "{}", messaging::render_rooms(&r)).ok(),
                r => return Err(format!("unexpected daemon reply: {r:?}")),
            };
            Ok(())
        }
        Cmd::Who => {
            let req = Request::Presence {
                project: messaging::project_key(&cli.root),
            };
            match messaging::rpc_ensure(req).map_err(messaging::Fail::message)? {
                Response::Sessions(v) => write!(out, "{}", messaging::render_who(&v, None)).ok(),
                r => return Err(format!("unexpected daemon reply: {r:?}")),
            };
            Ok(())
        }
        Cmd::Session { cmd } => session_cmd(&cli.root, cmd, out),
        Cmd::Daemon { cmd } => daemon_cmd(cmd, out),
        Cmd::Handover {
            to,
            since,
            out: file,
        } => {
            let store = open(&cli.root)?;
            let secs = marrow_store::util::parse_duration_secs(&since)
                .ok_or_else(|| format!("bad --since '{since}'; use e.g. 90d"))?;
            let brief = marrow_mcp::handover::brief(&store, &cli.root, to.as_deref(), secs)?;
            match file {
                Some(path) => {
                    write_atomic(&path, &brief).map_err(|e| format!("{}: {e}", path.display()))?;
                    writeln!(out, "wrote the handover brief to {}", path.display()).ok();
                }
                None => {
                    write!(out, "{brief}").ok();
                }
            }
            Ok(())
        }
        Cmd::Policy {
            cmd: PolicyCmd::Show,
        } => {
            let store = open(&cli.root)?;
            let path = marrow_store::handover::policy_path(store.root());
            let policy =
                marrow_store::DeparturePolicy::load(store.root()).map_err(|e| e.to_string())?;
            let source = if path.exists() {
                path.display().to_string()
            } else {
                format!("defaults; no {} yet", path.display())
            };
            writeln!(out, "# departure policy ({source})\n{}", policy.to_toml()).ok();
            writeln!(
                out,
                "Private memories are never exposed by a departure. Have an employment lawyer review this policy before using it in EU workplaces."
            )
            .ok();
            Ok(())
        }
        Cmd::Departure { principal, apply } => departure(&cli.root, &principal, apply, out),
        Cmd::Embed { provider, url } => {
            let cfg_path = cli.root.join(".marrow/.marrow.toml");
            if !cli.root.join(".marrow").exists() {
                return Err("no .marrow store here — run `marrow init` first".into());
            }
            let mut cfg = std::fs::read_to_string(&cfg_path)
                .ok()
                .and_then(|t| marrow_store::Config::from_toml(&t).ok())
                .unwrap_or_default();
            cfg.embedding.provider = provider.clone();
            if let Some(u) = url {
                cfg.embedding.url = u;
            }
            std::fs::write(&cfg_path, cfg.to_toml()).map_err(|e| e.to_string())?;
            writeln!(out, "search backend set to '{provider}'.").ok();
            let semantic = provider == "fastembed" || provider == "http";
            if semantic && !marrow_store::semantic_supported() {
                writeln!(
                    out,
                    "note: this marrow build has no semantic support, so search stays keyword-only. Reinstall with the feature:\n  cargo install --git https://github.com/aryawidjaja/marrow marrow-cli marrow-mcp --features embed-fastembed"
                )
                .ok();
            } else if semantic {
                writeln!(
                    out,
                    "semantic search active (first query downloads the model)."
                )
                .ok();
            }
            Ok(())
        }
        Cmd::Hub { cmd } => run_hub(cli.root, cmd, out),
        Cmd::Share {
            action: Some(action),
            ..
        } => run_share(&cli.root, action, out),
        Cmd::Grant {
            principal,
            target,
            expires,
        } => {
            let store = open(&cli.root)?;
            let expires_at = match expires {
                Some(e) => Some(marrow_store::util::rfc3339_after(
                    marrow_store::util::parse_duration_secs(&e)
                        .ok_or_else(|| format!("bad --expires '{e}'; use e.g. 30d or 12h"))?,
                )),
                None => None,
            };
            let target = target.target();
            store
                .grant(&principal, &target, expires_at.clone())
                .map_err(|e| e.to_string())?;
            writeln!(
                out,
                "granted {principal} read on {target:?}{}",
                expires_at
                    .map(|e| format!(" until {e}"))
                    .unwrap_or_default()
            )
            .ok();
            Ok(())
        }
        Cmd::Revoke { principal, target } => {
            let store = open(&cli.root)?;
            let target = target.target();
            if store
                .revoke(&principal, &target)
                .map_err(|e| e.to_string())?
            {
                writeln!(out, "revoked {principal} on {target:?}").ok();
            } else {
                writeln!(out, "{principal} had no grant on {target:?}").ok();
            }
            Ok(())
        }
        Cmd::Share {
            action: None,
            gateway,
            space,
            token,
        } => {
            let (Some(gateway), Some(space)) = (gateway, space) else {
                return Err(
                    "share needs --gateway and --space (or: share queue|approve|reject)".into(),
                );
            };
            let remote = marrow_store::SharedRemote {
                url: gateway.trim_end_matches('/').to_string(),
                space,
                token: token
                    .or_else(|| std::env::var("MARROW_TOKEN").ok())
                    .filter(|token| !token.is_empty()),
            };
            let probe = marrow_mcp::remote::forward_to(
                &remote.url,
                remote.token.as_deref(),
                &remote.space,
                "mem_status",
                &json!({}),
            );
            remote.save(&cli.root).map_err(|e| e.to_string())?;
            writeln!(
                out,
                "shared: this project now routes to space '{}' on {}.",
                remote.space, remote.url
            )
            .ok();
            writeln!(
                out,
                "agents here read and write that shared brain; every other project stays local. Run `marrow unshare` to go back to local (nothing is deleted)."
            )
            .ok();
            match probe {
                Ok(_) => {
                    writeln!(out, "gateway: reachable.").ok();
                }
                Err(e) if e.starts_with("marrow backbone unreachable") => {
                    writeln!(
                        out,
                        "gateway: unreachable right now — {e}. The share is saved; check that a host is online, then run `marrow status` to confirm."
                    )
                    .ok();
                }
                Err(e) => {
                    writeln!(
                        out,
                        "gateway: reachable, but rejected the request — {e}. Check the space name and token before pointing agents at it."
                    )
                    .ok();
                }
            }
            writeln!(
                out,
                "next: this brain is served from the machine that holds it — keep a host online there, or agents on other machines can't reach it. Spinal Cloud (https://spinal.cloud) is the managed host; `marrow status` shows whether the gateway is reachable."
            )
            .ok();
            Ok(())
        }
        Cmd::Areas => {
            let store = open(&cli.root)?;
            let areas = store.areas().map_err(|e| e.to_string())?;
            let mut unfiled = 0;
            for (area, n) in &areas {
                if area.is_empty() {
                    unfiled = *n;
                } else {
                    writeln!(out, "{area:24} {n}").ok();
                }
            }
            if unfiled > 0 {
                writeln!(out, "{:24} {unfiled}", "(unfiled)").ok();
            }
            Ok(())
        }
        Cmd::Unshare => {
            if marrow_store::SharedRemote::remove(&cli.root).map_err(|e| e.to_string())? {
                writeln!(
                    out,
                    "unshared: this project is local and private again. Your local memories are untouched."
                )
                .ok();
            } else {
                writeln!(out, "this project wasn't shared — nothing to do.").ok();
            }
            Ok(())
        }
    }
}

fn run_hub(root: PathBuf, cmd: HubCmd, out: &mut impl Write) -> Result<(), String> {
    use marrow_store::Hub;
    let mut hub = Hub::open().map_err(|e| e.to_string())?;
    match cmd {
        HubCmd::Register { name } => {
            let p = hub
                .register(&root, name.as_deref())
                .map_err(|e| e.to_string())?;
            writeln!(out, "registered '{}' -> {}", p.name, p.root.display()).ok();
        }
        HubCmd::Forget { key } => {
            if hub.forget(&key).map_err(|e| e.to_string())? {
                writeln!(out, "removed '{key}' from the hive").ok();
            } else {
                writeln!(out, "no project named or rooted at '{key}'").ok();
            }
        }
        HubCmd::List => {
            let projects = hub.projects();
            writeln!(out, "hive: {} project(s)", projects.len()).ok();
            for p in projects {
                writeln!(out, "  {} — {}", p.name, p.root.display()).ok();
            }
        }
        HubCmd::Recall { text, limit } => {
            let hits = hub.recall(&text, limit, limit);
            writeln!(out, "{} hit(s) across the hive:", hits.len()).ok();
            for h in hits {
                writeln!(
                    out,
                    "  [{}] {} — {}",
                    h.project,
                    h.memory.frontmatter.id,
                    snippet(&h.memory.body, 200)
                )
                .ok();
            }
        }
        HubCmd::Activity { limit } => {
            let events = hub.activity(limit);
            writeln!(out, "hive activity ({} event(s)):", events.len()).ok();
            for e in events {
                writeln!(
                    out,
                    "  [{}] {} — {}",
                    e.project, e.event.kind, e.event.summary
                )
                .ok();
            }
        }
        HubCmd::Remember { body, topic } => {
            let core = hub.core().map_err(|e| e.to_string())?;
            let mut memory = build_memory(
                MemoryKind::Fact,
                topic,
                None,
                None,
                "hub".into(),
                vec![],
                body,
            );
            let id = core.write(&mut memory).map_err(|e| e.to_string())?;
            writeln!(out, "core memory saved: {id}").ok();
        }
    }
    Ok(())
}

fn first_line(body: &str) -> &str {
    body.trim().lines().next().unwrap_or("")
}

/// A one-glance snippet for the warm-start briefing. Memories are often dense single paragraphs, so
/// truncate by length (at a word boundary) rather than by line — the id lets the agent read the
/// full memory on demand instead of paying for every body up front.
fn snippet(body: &str, max_chars: usize) -> String {
    let body = body.trim();
    let head = first_line(body);
    if head.chars().count() <= max_chars {
        return head.to_string();
    }
    let mut cut = head
        .char_indices()
        .map(|(i, _)| i)
        .nth(max_chars)
        .unwrap_or(head.len());
    if let Some(sp) = head[..cut].rfind(' ') {
        if sp > max_chars / 2 {
            cut = sp;
        }
    }
    format!("{}…", head[..cut].trim_end())
}

/// Shown when `marrow` is run with no subcommand — the getting-started nudge a freshly installed
/// package should give (cargo has no post-install hook, so the binary points the way itself).
fn welcome(out: &mut impl Write) -> Result<(), String> {
    writeln!(
        out,
        "Marrow {} — shared memory for AI agents.\n\n\
         Get started:\n  \
         marrow setup            wire this project into Claude Code (add --global for every project)\n  \
         marrow ingest           seed memory from an existing repo's docs\n  \
         marrow --help           all commands\n\n\
         After `marrow setup`, restart Claude Code — then sessions warm-start, avoid collisions, and\n\
         you can capture anytime with /marrow-save (or just \"save this to marrow\").\n\n\
         Search is keyword by default; for smarter meaning-based recall, enable semantic search\n\
         (opt-in, needs an embedding model): see `marrow embed` and the README.\n\n\
         Docs: https://github.com/aryawidjaja/marrow",
        env!("CARGO_PKG_VERSION"),
    )
    .ok();
    Ok(())
}

/// The onboarding instruction an agent acts on: the project's knowledge docs plus a directive to
/// distill (not dump) them into memory. Marrow does no LLM work here — the agent reads the docs and
/// writes the distilled memories itself.
fn ingest_report(docs: &[(String, u64)]) -> String {
    if docs.is_empty() {
        return "No knowledge docs (Markdown) found under this project.\n".to_string();
    }
    let total: u64 = docs.iter().map(|(_, n)| n).sum();
    let mut s = format!(
        "Found {} knowledge doc(s) (~{}). To seed Marrow's memory, read each and save the durable \
         decisions, facts, and architecture with mem_write — distill, don't paste whole files. Call \
         mem_recall first and skip anything already saved.\n\nFiles:\n",
        docs.len(),
        human_bytes(total),
    );
    for (path, size) in docs {
        s.push_str(&format!("  {path} ({})\n", human_bytes(*size)));
    }
    s
}

fn watch_report(store: &Store, session: &str) -> Result<String, String> {
    use std::collections::HashSet;
    let wm_path = store.root().join(".marrow/.watch").join(session);
    let watermark: u64 = std::fs::read_to_string(&wm_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);

    let events = store.activity(500).map_err(|e| e.to_string())?;
    let latest = events.first().map(|e| e.seq).unwrap_or(watermark);

    let short = |s: &str| s.chars().take(6).collect::<String>();
    let mut lines = Vec::new();
    for e in events.iter().rev() {
        if e.seq <= watermark || !(e.kind == "claim" || e.kind == "progress") {
            continue;
        }
        if let Some(sid) = e.data.get("session_id").and_then(|v| v.as_str()) {
            if sid != session {
                lines.push(format!("  {} (session {})", e.summary, short(sid)));
            }
        }
    }

    let others: HashSet<String> = store
        .active_claims()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|c| c.session_id != session)
        .map(|c| c.session_id)
        .collect();

    // Bound a single injection: in a busy hive many events can land between two prompts, and this
    // text becomes permanent conversation history. Keep the most recent few; count the rest.
    const MAX_LINES: usize = 8;
    let overflow = lines.len().saturating_sub(MAX_LINES);
    if overflow > 0 {
        lines = lines.split_off(overflow);
        lines.insert(
            0,
            format!("  (+{overflow} earlier update(s) from other sessions)"),
        );
    }

    let mut out = String::new();

    if !lines.is_empty() || !others.is_empty() {
        out.push_str("Marrow — what other sessions are doing:\n");
        out.push_str(&lines.join("\n"));
        if !lines.is_empty() {
            out.push('\n');
        }
        if !others.is_empty() {
            out.push_str(&format!(
                "  ({} other session(s) hold active claims — don't edit their files in parallel; offer to help if they look stuck.)\n",
                others.len()
            ));
        }
    }

    if latest > watermark {
        if let Some(dir) = wm_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&wm_path, latest.to_string());
    }
    Ok(out)
}

/// A hook's JSON payload from stdin (bounded), or `Null`.
fn hook_payload() -> serde_json::Value {
    use std::io::Read;
    let mut buf = String::new();
    let _ = std::io::stdin().take(1 << 20).read_to_string(&mut buf);
    serde_json::from_str(&buf).unwrap_or(serde_json::Value::Null)
}

/// `marrow inbox` through the daemon: a room's history, or the project's rooms. `None` when the
/// daemon is unavailable (the ledger channel answers instead).
fn daemon_inbox(root: &std::path::Path, room: Option<&str>) -> Option<String> {
    let project = messaging::project_key(root);
    let Some(r) = room else {
        return Some(
            match messaging::rpc_ensure(Request::Rooms {
                session: None,
                project,
                limit: Some(20),
            }) {
                Err(messaging::Fail::Unavailable(_)) => return None,
                Err(e) => format!("error: {}\n", e.message()),
                Ok(Response::Rooms(r)) => messaging::render_rooms(&r),
                Ok(r) => format!("unexpected daemon reply: {r:?}\n"),
            },
        );
    };
    // The whole room, however long: page back 200 at a time.
    const PAGE: u32 = 200;
    let mut all: Vec<marrow_daemon::protocol::Message> = Vec::new();
    loop {
        let req = Request::Inbox {
            session: "human".into(),
            room: Some(r.into()),
            limit: Some(PAGE),
            after: None,
            before: all.first().map(|m| m.id),
        };
        match messaging::rpc_ensure(req) {
            Err(messaging::Fail::Unavailable(_)) => return None,
            Err(e) => return Some(format!("error: {}\n", e.message())),
            Ok(Response::Messages(mut page)) => {
                let more = page.len() as u32 == PAGE;
                page.append(&mut all);
                all = page;
                if !more {
                    break;
                }
            }
            Ok(r) => return Some(format!("unexpected daemon reply: {r:?}\n")),
        }
    }
    Some(
        all.iter()
            .map(|m| {
                use marrow_daemon::wake::{one_line, quote};
                // Bodies are untrusted: no escape sequences reach the terminal.
                format!(
                    "#{} {}:\n{}\n",
                    m.id,
                    one_line(&m.from_label),
                    quote(&m.body)
                )
            })
            .collect(),
    )
}

fn session_cmd(
    root: &std::path::Path,
    cmd: SessionCmd,
    out: &mut impl Write,
) -> Result<(), String> {
    let project = messaging::project_key(root);
    match cmd {
        SessionCmd::Register {
            vendor,
            external_id,
            stdin,
            name,
            model,
        } => {
            let ext = if stdin {
                hook_payload()["session_id"].as_str().map(String::from)
            } else {
                None
            }
            .or(external_id);
            let vendor = messaging::vendor_from(&vendor);
            let wake = messaging::wake_from_env(vendor, ext.as_deref());
            client::ensure_running()?;
            let s = messaging::session(&project, vendor, ext, wake, true)
                .and_then(|s| messaging::relabel(&s, model, name))
                .map_err(messaging::Fail::message)?;
            writeln!(out, "{} {}", s.label, s.session).ok();
        }
        // `--vendor` is still accepted, but the calling session is found as `marrow send` finds
        // it: a Codex thread by the id in its environment, any other agent by its process.
        SessionCmd::Unregister { session, vendor: _ } => {
            let session = match session {
                Some(s) => s,
                None => {
                    messaging::shell_session(&project)
                        .map_err(messaging::Fail::message)?
                        .session
                }
            };
            messaging::rpc(Request::Unregister { session }).map_err(messaging::Fail::message)?;
            writeln!(out, "unregistered").ok();
        }
    }
    Ok(())
}

fn daemon_cmd(cmd: DaemonCmd, out: &mut impl Write) -> Result<(), String> {
    let stats = || match messaging::rpc(Request::Stats) {
        Ok(Response::Stats(v)) => Some(v),
        _ => None,
    };
    match cmd {
        DaemonCmd::Status => match stats() {
            Some(v) => {
                writeln!(
                    out,
                    "marrowd {} running (pid {}, up {}s): {} session(s), {} room(s), {} message(s), {} KB",
                    v["version"].as_str().unwrap_or("?"),
                    v["pid"],
                    v["uptime_secs"],
                    v["sessions"],
                    v["rooms"],
                    v["messages"],
                    v["db_bytes"].as_i64().unwrap_or(0) / 1024
                )
                .ok();
            }
            None => {
                writeln!(out, "marrowd is not running (it starts on demand)").ok();
            }
        },
        DaemonCmd::Stop => match stats().and_then(|v| v["pid"].as_u64()) {
            Some(pid) if messaging::terminate(pid as u32) => {
                writeln!(out, "marrowd stopped").ok();
            }
            Some(pid) => return Err(format!("could not stop marrowd (pid {pid})")),
            None => {
                writeln!(out, "marrowd is not running").ok();
            }
        },
    }
    Ok(())
}

/// Whether a person is at this CLI: stdin and stdout are both terminals. Agent tool shells run
/// commands without a TTY, so only then may the CLI speak as `human`, which the daemon exempts
/// from the loop guard. Residual risk, accepted: any same-uid process can reach the daemon socket
/// directly (or hold a real TTY); a same-uid process with a real TTY is the user.
fn at_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

fn human_bytes(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else if n >= 1024 {
        format!("{} KB", n / 1024)
    } else {
        format!("{n} B")
    }
}

/// `marrow departure`: show (or with `apply`, do) what the departure policy does to `principal`.
fn departure(
    root: &std::path::Path,
    principal: &str,
    apply: bool,
    out: &mut impl Write,
) -> Result<(), String> {
    use marrow_store::{DeparturePolicy, PrivatePolicy};
    let store = open(root)?;
    let policy = DeparturePolicy::load(store.root()).map_err(|e| e.to_string())?;
    let plan = store
        .departure(principal, &policy, apply)
        .map_err(|e| e.to_string())?;
    let mode = if apply {
        "applied"
    } else {
        "dry run; --apply to do it"
    };
    writeln!(out, "departure of {principal} ({mode}):").ok();
    match &plan.transfer_to {
        Some(to) => writeln!(
            out,
            "  team memories: {} transferred to {to} (original signer kept; signed transfer events in the ledger){}",
            plan.team.len(),
            ids_suffix(&plan.team)
        ),
        None => writeln!(out, "  team memories: {} kept as they are", plan.kept_team),
    }
    .ok();
    match policy.private_memories {
        PrivatePolicy::Expire(days) => writeln!(
            out,
            "  private memories: {} stay private and expire in {days} days{}",
            plan.private.len(),
            ids_suffix(&plan.private)
        ),
        PrivatePolicy::StayPrivate => writeln!(
            out,
            "  private memories: {} stay private, untouched",
            plan.kept_private
        ),
    }
    .ok();
    Ok(())
}

fn ids_suffix(ids: &[String]) -> String {
    if ids.is_empty() {
        String::new()
    } else {
        format!(": {}", ids.join(", "))
    }
}

/// Write `text` to `path` via a temp file and rename, so a crash never leaves half a file.
fn write_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp-marrow");
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

fn open(root: &std::path::Path) -> Result<Store, String> {
    let store = Store::open(root).map_err(|e| e.to_string())?;
    store.set_viewer(None, "cli");
    Ok(store)
}

/// `marrow share queue|approve|reject`: the human half of promotion (agents only nominate).
fn run_share(root: &std::path::Path, action: ShareCmd, out: &mut impl Write) -> Result<(), String> {
    let store = open(root)?;
    let kinds = |fs: &[marrow_store::Finding], blocking: bool| {
        fs.iter()
            .filter(|f| f.blocking == blocking)
            .map(|f| f.kind)
            .collect::<Vec<_>>()
            .join(", ")
    };
    match action {
        ShareCmd::Queue => {
            let queue = store.share_queue().map_err(|e| e.to_string())?;
            if queue.is_empty() {
                writeln!(out, "nothing waiting for approval").ok();
            }
            for n in queue {
                let topic = if n.topic.is_empty() { "-" } else { &n.topic };
                writeln!(
                    out,
                    "{} {topic} — by {} — {}",
                    n.id, n.nominated_by, n.reason
                )
                .ok();
                let secrets = kinds(&n.findings, true);
                if !secrets.is_empty() {
                    writeln!(out, "  BLOCKED: looks like secrets ({secrets})").ok();
                }
                let pii = kinds(&n.findings, false);
                if !pii.is_empty() {
                    writeln!(out, "  note: contains {pii}").ok();
                }
            }
        }
        ShareCmd::Approve { id, force } => {
            let findings = store.approve_share(&id, force).map_err(|e| e.to_string())?;
            writeln!(out, "{id} is now visible to the team").ok();
            let pii = kinds(&findings, false);
            if !pii.is_empty() {
                writeln!(out, "note: it contains {pii}").ok();
            }
        }
        ShareCmd::Reject { id } => {
            if store.reject_share(&id).map_err(|e| e.to_string())? {
                writeln!(out, "{id} stays private").ok();
            } else {
                writeln!(out, "{id} was not waiting for approval").ok();
            }
        }
    }
    Ok(())
}

/// `marrow enrich on|off|status`: the switch for LLM-assisted storing, kept in the store config.
fn enrich_cmd(
    root: &std::path::Path,
    action: EnrichAction,
    model: Option<String>,
    base_url: Option<String>,
    out: &mut impl Write,
) -> Result<(), String> {
    use marrow_store::EnrichMode;
    let cfg_path = root.join(".marrow/.marrow.toml");
    if !root.join(".marrow").exists() {
        return Err("no .marrow store here — run `marrow init` first".into());
    }
    let mut cfg = std::fs::read_to_string(&cfg_path)
        .ok()
        .and_then(|t| marrow_store::Config::from_toml(&t).ok())
        .unwrap_or_default();
    if action != EnrichAction::Status {
        cfg.enrich.mode = if action == EnrichAction::On {
            EnrichMode::Llm
        } else {
            EnrichMode::Off
        };
        if let Some(m) = model {
            cfg.enrich.model = m;
        }
        if let Some(u) = base_url {
            cfg.enrich.base_url = u;
        }
        std::fs::write(&cfg_path, cfg.to_toml()).map_err(|e| e.to_string())?;
    }
    let e = &cfg.enrich;
    let name = |m: EnrichMode| if m == EnrichMode::Llm { "llm" } else { "off" };
    let mode = e.effective_mode();
    let overridden = if mode == e.mode {
        String::new()
    } else {
        format!(
            " (MARROW_ENRICH overrides the config, which says {})",
            name(e.mode)
        )
    };
    writeln!(out, "enrich: {}{overridden}", name(mode)).ok();
    writeln!(out, "model: {}", e.model).ok();
    writeln!(out, "base URL: {}", e.base_url).ok();
    match e.api_key() {
        Some((var, _)) => writeln!(out, "API key: set in ${var}").ok(),
        None => writeln!(
            out,
            "API key: not set (export {}; OPENROUTER_API_KEY and OPENAI_API_KEY also work)",
            e.api_key_env
        )
        .ok(),
    };
    if mode == EnrichMode::Llm {
        writeln!(
            out,
            "privacy: `marrow import` now sends the turns it imports to {}; lines that look like \
             credentials are redacted first (best effort). `marrow enrich off` stops it.",
            e.base_url
        )
        .ok();
    }
    Ok(())
}

fn build_memory(
    kind: MemoryKind,
    topic: Option<String>,
    area: Option<String>,
    project: Option<String>,
    by: String,
    tags: Vec<String>,
    body: String,
) -> Memory {
    Memory {
        frontmatter: Frontmatter {
            id: String::new(),
            kind,
            status: Status::Active,
            topic,
            area,
            scope: Scope {
                project_id: project.unwrap_or_default(),
            },
            refs: marrow_memdocs::wiki_refs(&body),
            code_anchors: vec![],
            confidence: 1.0,
            decay: None,
            provenance: Provenance {
                written_by: by,
                model: None,
                session_id: None,
                sources: vec![],
            },
            supersedes: vec![],
            tags,
            created_at: String::new(),
            updated_at: String::new(),
            hmac: None,
            ..Default::default()
        },
        body,
    }
}

/// How `search --json` lays out what it selects.
#[derive(Clone, Copy)]
struct Layout {
    chronological: bool,
    group_turns: bool,
    whole_turn_tokens: usize,
}

/// The benchmark-harness search shape: hits packed greedily into `--max-tokens` (one that would
/// overflow is skipped, smaller ones after it still fit), at most `--limit` results. Selection is
/// always by relevance. `whole_turn_tokens` first spends up to that many tokens on the whole turns of
/// the best-ranked hits (rank small, return big), then passages fill the rest; `group_turns` and
/// `chronological` only change the layout.
fn search_json(
    store: &Store,
    hits: &[Memory],
    filter: &FilterArgs,
    layout: Layout,
) -> serde_json::Value {
    let turn = |m: &Memory| m.frontmatter.provenance.sources.first().cloned();
    let derived = |m: &Memory| m.frontmatter.tags.iter().any(|t| t == enrich::DERIVED);
    let cost_of = |text: &str| marrow_store::query::estimate_tokens(text);
    let mut used = 0;
    let mut units = 0;
    let mut picked: Vec<Memory> = Vec::new();
    let mut whole: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut histories = std::collections::HashMap::new();
    let mut labels = std::collections::HashMap::new();
    if layout.whole_turn_tokens > 0 {
        // Pass 1: whole turns, in rank order, within their own allowance and the budget.
        let mut spent = 0;
        let pool = filter.limit.unwrap_or(hits.len()).min(hits.len());
        for m in &hits[..pool] {
            let Some(t) = turn(m).filter(|_| !derived(m)) else {
                continue;
            };
            if whole.contains(&t) {
                continue;
            }
            let mut parts: Vec<Memory> = store
                .same_moment(&m.frontmatter.id, &filter.to_query())
                .unwrap_or_default()
                .into_iter()
                .filter(|x| !derived(x) && turn(x).as_ref() == Some(&t))
                .collect();
            if parts.len() < 2 {
                continue; // a one-passage turn is already whole; pass 2 takes it
            }
            parts.sort_by_key(passage_index);
            let refs: Vec<&Memory> = parts.iter().collect();
            let cost = cost_of(&joined_passages(&refs));
            if spent + cost > layout.whole_turn_tokens
                || filter.max_tokens.is_some_and(|max| used + cost > max)
                || filter.limit.is_some_and(|n| units >= n)
            {
                continue;
            }
            spent += cost;
            used += cost;
            units += 1;
            whole.insert(t);
            picked.extend(parts);
        }
    }
    // Pass 2: passages and derived items, in rank order, into what is left of the budget.
    for m in hits {
        if filter.limit.is_some_and(|n| units >= n) {
            break;
        }
        let t = turn(m).filter(|_| !derived(m));
        if t.as_ref().is_some_and(|t| whole.contains(t)) {
            continue; // already returned in full
        }
        let label = validity_label(store, filter, m, &mut histories);
        let cost = match &label {
            Some(l) => cost_of(&format!("{l}{}", m.body.trim_end())),
            None => cost_of(m.body.trim_end()),
        };
        if filter.max_tokens.is_some_and(|max| used + cost > max) {
            continue;
        }
        let new_unit = !layout.group_turns
            || t.as_ref().is_none_or(|t| {
                !picked
                    .iter()
                    .any(|x| !derived(x) && turn(x).as_ref() == Some(t))
            });
        units += usize::from(new_unit);
        used += cost;
        if let Some(l) = label {
            labels.insert(m.frontmatter.id.clone(), l);
        }
        picked.push(m.clone());
    }
    let (chronological, group_turns) = (layout.chronological, layout.group_turns);
    // Each group: one turn's passages (or one memory), at the place of its best-ranked member.
    let mut groups: Vec<Vec<&Memory>> = Vec::new();
    for m in &picked {
        // A derived item cites its turn but is its own note, never a passage of it.
        match turn(m).filter(|_| group_turns && !derived(m)) {
            Some(t) => match groups
                .iter_mut()
                .find(|g| !derived(g[0]) && turn(g[0]).as_ref() == Some(&t))
            {
                Some(g) => g.push(m),
                None => groups.push(vec![m]),
            },
            None => groups.push(vec![m]),
        }
    }
    for g in &mut groups {
        g.sort_by_key(|m| passage_index(m));
    }
    let mut order: Vec<usize> = (0..groups.len()).collect();
    if chronological {
        order.sort_by_key(|&i| occurred(groups[i][0])); // stable: ties keep relevance order
    }
    let results: Vec<_> = order
        .iter()
        .enumerate()
        .map(|(rank, &i)| {
            let g = &groups[i];
            let at = occurred(g[0]);
            json!({
                "rank": rank + 1,
                "occurredAt": at,
                "content": match labels.get(g[0].frontmatter.id.as_str()) {
                    Some(label) => format!("{label}{}", joined_passages(g)),
                    None => joined_passages(g),
                },
                "id": g[0].frontmatter.id,
                "sources": turn(g[0])
                    .map(|s| vec![json!({"sourceId": s, "occurredAt": at})])
                    .unwrap_or_default(),
            })
        })
        .collect();
    json!({"asOf": filter.as_of, "usedEvidenceTokens": used, "results": results})
}

fn occurred(m: &Memory) -> String {
    let fm = &m.frontmatter;
    fm.valid_from
        .clone()
        .unwrap_or_else(|| fm.created_at.clone())
}

/// Where a derived state/preference/instruction/negation stands in its slot's history, as a
/// content prefix: `[current as of DATE] ` or `[superseded on DATE; latest: TEXT] `. The history is
/// read under the query's own filters, so with `--as-of` an update made after that moment does not
/// exist here and the older value reads as current. `None` for a slot with a single value, and for
/// everything else (raw turns, events, assistant advice).
fn validity_label(
    store: &Store,
    filter: &FilterArgs,
    m: &Memory,
    histories: &mut std::collections::HashMap<String, Vec<Memory>>,
) -> Option<String> {
    let in_history = |m: &Memory| {
        let has = |t: &str| m.frontmatter.tags.iter().any(|x| x == t);
        has(enrich::DERIVED) && !has("event") && !has(enrich::ASSISTANT)
    };
    if !in_history(m) {
        return None;
    }
    let slot = m.frontmatter.topic.clone()?;
    let history = histories.entry(slot.clone()).or_insert_with(|| {
        let q = Query {
            kind: None,
            topic: Some(slot),
            tag: Some(enrich::DERIVED.into()),
            limit: None,
            max_tokens: None,
            context: 0,
            ..filter.to_query()
        };
        let mut all = store.query(&q).unwrap_or_default();
        all.retain(in_history);
        all.sort_by_key(|x| (occurred(x), x.frontmatter.updated_at.clone()));
        all
    });
    // A slot that never changed has nothing to say: "current" on every lone fact is noise, and a
    // false certainty when the same attribute was filed under another slot.
    if history.iter().all(|x| x.body == m.body) {
        return None;
    }
    let day = |ts: &str| ts[..ts.len().min(10)].to_string();
    let at = history
        .iter()
        .position(|x| x.frontmatter.id == m.frontmatter.id)?;
    let replaced = history[at + 1..].iter().find(|x| x.body != m.body);
    let latest = history.last()?;
    Some(match replaced {
        // Restated last after a detour (A, B, A) is current again.
        Some(next) if latest.body != m.body => format!(
            "[superseded on {}; latest: {}] ",
            day(&occurred(next)),
            latest.body.trim_end()
        ),
        _ => match &filter.as_of {
            Some(t) => format!("[current as of {}] ", day(t)),
            None => "[current] ".to_string(),
        },
    })
}

/// Which passage of its turn a memory is: `turn#pK` in its second source, the first one has none.
fn passage_index(m: &Memory) -> usize {
    m.frontmatter
        .provenance
        .sources
        .get(1)
        .and_then(|s| s.rsplit_once("#p"))
        .and_then(|(_, k)| k.parse().ok())
        .unwrap_or(0)
}

/// One turn's passages as one text: the speaker prefix once, `[…]` where passages were skipped.
fn joined_passages(g: &[&Memory]) -> String {
    let first = g[0].body.trim_end();
    let prefix = first.find(": ").map_or("", |i| &first[..i + 2]);
    let mut text = first.to_string();
    for pair in g.windows(2) {
        let body = pair[1].body.trim_end();
        let gap = passage_index(pair[1]) > passage_index(pair[0]) + 1;
        text.push_str(if gap { " […] " } else { " " });
        text.push_str(body.strip_prefix(prefix).unwrap_or(body));
    }
    text
}

/// Rows per import transaction.
const IMPORT_BATCH: usize = 5000;

/// `marrow import --jsonl FILE|-`: one fact per line, in batched transactions, then one ledger
/// event and a batched embedding pass (when a backend is configured).
fn import(
    root: &std::path::Path,
    path: &std::path::Path,
    chunk_tokens: usize,
    enrich_all: bool,
    out: &mut impl Write,
) -> Result<(), String> {
    use std::io::BufRead;
    // Bulk writes go to exactly `--root`, never to an ancestor's store (a run under $HOME would
    // otherwise land in ~/.marrow): create the store here if it is missing.
    let store = Store::init(root).map_err(|e| e.to_string())?;
    store.set_viewer(None, "cli");
    let reader: Box<dyn BufRead> = if path.as_os_str() == "-" {
        Box::new(std::io::stdin().lock())
    } else {
        Box::new(std::io::BufReader::new(
            std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?,
        ))
    };
    let enrich_cfg = store.enrich_config().clone();
    let enriching = enrich_cfg.effective_mode() == marrow_store::EnrichMode::Llm;
    let mut turns: Vec<enrich::Turn> = Vec::new();
    // Import a batch; when enriching, keep the turns it stored (an already-imported one keeps an
    // empty id) for the extraction pass.
    let mut flush = |batch: &mut Vec<Memory>| -> Result<usize, String> {
        let fresh = store.import(batch).map_err(|e| e.to_string())?;
        if enriching {
            turns.extend(
                batch
                    .iter()
                    .filter(|m| enrich_all || !m.frontmatter.id.is_empty())
                    .map(enrich::Turn::of),
            );
        }
        batch.clear();
        Ok(fresh)
    };
    let (mut total, mut fresh) = (0, 0);
    let mut batch = Vec::with_capacity(IMPORT_BATCH);
    for (n, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        batch.extend(
            turn_memories(&line, chunk_tokens).map_err(|e| format!("line {}: {e}", n + 1))?,
        );
        if batch.len() >= IMPORT_BATCH {
            total += batch.len();
            fresh += flush(&mut batch)?;
        }
    }
    total += batch.len();
    fresh += flush(&mut batch)?;
    let summary = format!("imported {fresh}, skipped {}", total - fresh);
    store
        .log_event(
            "import",
            "cli",
            &format!("{summary} from {}", path.display()),
        )
        .map_err(|e| e.to_string())?;
    // The raw turns are committed above; whatever the extraction does, they stay.
    let mut enriched = None;
    if enriching && !turns.is_empty() {
        let started = std::time::Instant::now();
        let (mut derived, report) = enrich::extract(&enrich_cfg, &turns);
        let new = store.import(&mut derived).map_err(|e| e.to_string())?;
        let lines = report.lines(
            &enrich_cfg.model,
            derived.len(),
            new,
            started.elapsed().as_secs_f64(),
        );
        store
            .log_event("enrich", "cli", lines.lines().next().unwrap_or(""))
            .map_err(|e| e.to_string())?;
        enriched = Some((lines, report.failed, report.requests));
    }
    let embedded = store.embed_pending().map_err(|e| e.to_string())?;
    writeln!(out, "{summary}").ok();
    if let Some((lines, _, _)) = &enriched {
        writeln!(out, "{lines}").ok();
    }
    if embedded > 0 {
        writeln!(out, "embedded {embedded}").ok();
    }
    match enriched {
        Some((_, failed, requests)) if failed > 0 => Err(format!(
            "enrich: {failed} of {requests} request(s) failed; the turns themselves are imported. \
             Re-run with --enrich-all to retry the extraction."
        )),
        _ => Ok(()),
    }
}

/// One JSONL turn as (unsaved) facts: `"{speaker} ({role}): {text}"`, valid from `occurred_at`.
/// A turn over `chunk_tokens` becomes one fact per passage, each citing the turn.
fn turn_memories(line: &str, chunk_tokens: usize) -> Result<Vec<Memory>, String> {
    let v: serde_json::Value = serde_json::from_str(line).map_err(|e| e.to_string())?;
    let field = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string()
    };
    let (id, text) = (field("id"), field("text"));
    if id.is_empty() || text.is_empty() {
        return Err("needs non-empty \"id\" and \"text\"".into());
    }
    let who = match (field("speaker"), field("role")) {
        (s, r) if s.is_empty() && r.is_empty() => String::new(),
        (s, r) if r.is_empty() => format!("{s}: "),
        (s, r) if s.is_empty() => format!("{r}: "),
        (s, r) => format!("{s} ({r}): "),
    };
    let at = match field("occurred_at") {
        a if a.is_empty() => None,
        a => Some(parse_rfc3339(&a)?),
    };
    let parts = if chunk_tokens == 0 {
        vec![text]
    } else {
        passages(&text, chunk_tokens)
    };
    Ok(parts
        .into_iter()
        .enumerate()
        .map(|(k, part)| {
            let mut m = build_memory(
                MemoryKind::Fact,
                None,
                None,
                None,
                "import".into(),
                vec![],
                format!("{who}{part}"),
            );
            m.frontmatter.provenance.sources = vec![id.clone()];
            if k > 0 {
                m.frontmatter.provenance.sources.push(format!("{id}#p{k}"));
            }
            if let Some(at) = &at {
                m.frontmatter.created_at = at.clone();
                m.frontmatter.valid_from = Some(at.clone());
            }
            m
        })
        .collect())
}

/// Split `text` into passages of at most about `max` tokens, on line breaks, then sentence ends,
/// then spaces, so a hit can cite the part of a long turn that matched instead of all of it.
fn passages(text: &str, max: usize) -> Vec<String> {
    let max_chars = max.max(16) * 4;
    let mut units: Vec<&str> = Vec::new();
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let mut rest = line;
        while rest.chars().count() > max_chars {
            let cut = rest
                .char_indices()
                .nth(max_chars)
                .map_or(rest.len(), |(i, _)| i);
            let head = &rest[..cut];
            let at = head
                .rfind(". ")
                .map(|i| i + 2)
                .or_else(|| head.rfind(' ').map(|i| i + 1))
                .filter(|&i| i > 0)
                .unwrap_or(cut);
            units.push(&rest[..at]);
            rest = &rest[at..];
        }
        units.push(rest);
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for u in units {
        if !cur.is_empty() && cur.chars().count() + 1 + u.chars().count() > max_chars {
            out.push(std::mem::take(&mut cur));
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(u.trim_end());
    }
    if !cur.is_empty() || out.is_empty() {
        out.push(cur);
    }
    out
}

fn print_memories(hits: &[Memory], out: &mut impl Write) {
    for m in hits {
        let topic = m.frontmatter.topic.as_deref().unwrap_or("-");
        let first = m.body.lines().next().unwrap_or("").trim();
        writeln!(out, "{}  [{}]  {first}", m.frontmatter.id, topic).ok();
    }
    writeln!(out, "{} result(s)", hits.len()).ok();
}

#[cfg(test)]
mod brief_tests {
    use super::snippet;

    #[test]
    fn snippet_caps_dense_paragraphs_at_a_word_boundary() {
        let dense = "This is a single dense paragraph with no newlines that a decision body \
                     often is, and it keeps going well past the cap so it must be truncated.";
        let s = snippet(dense, 40);
        assert!(s.ends_with('…'));
        assert!(s.chars().count() <= 41);
        assert!(!s.contains("truncated"));
    }

    #[test]
    fn snippet_leaves_short_bodies_intact() {
        assert_eq!(snippet("short body", 220), "short body");
    }
}
