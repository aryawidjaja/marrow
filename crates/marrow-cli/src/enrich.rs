//! LLM-assisted storing (`[enrich] mode = "llm"`): after an import, send the new turns to an
//! OpenAI-compatible chat-completions endpoint and store the typed items it extracts as derived
//! facts next to the raw turns. Each item cites one source turn and takes that turn's time.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use marrow_memdocs::{Memory, MemoryKind};
use marrow_store::{scan_secrets, EnrichConfig};
use serde_json::{json, Value};

/// Tag on every derived memory; the item type is a second tag.
pub const DERIVED: &str = "derived";
/// Extra tag on items taken from an assistant turn: advice, never part of a slot's history.
pub const ASSISTANT: &str = "assistant";
const TYPES: [&str; 5] = ["state", "event", "preference", "instruction", "negation"];

/// Tokens (chars/4) of turns per request.
const CHUNK_TOKENS: usize = 7000;
/// Requests in flight at once.
const CONCURRENCY: usize = 4;
const ATTEMPTS: u32 = 3;

pub const SYSTEM_PROMPT: &str = r#"You extract durable memory notes from a conversation between a user and an assistant.

Input: one JSON object per line, {"id", "date", "text"}. "text" starts with who is speaking.

Output: JSON only, {"items": [{"type", "slot", "text", "source"}]}.

- type: one of
  "state": a fact about the user or their world that holds until it changes (a value, number, status, plan, decision);
  "event": something that happened or is scheduled at a specific time;
  "preference": what the user likes, dislikes or wants;
  "instruction": a standing rule for how the assistant should respond or behave;
  "negation": the user says something is not the case, never happened, or no longer holds.
- slot: a canonical lowercase "entity.attribute" key in snake_case, e.g. "screening_tool.accuracy", "user.employer", "marathon.date". Use the SAME slot whenever a turn restates or changes the same attribute, so an update lands on the slot of the value it replaces. Use different slots for different attributes.
- text: ONE short standalone sentence with the concrete value (exact numbers, names, units), the date if known, and who said it. Start with "User" for what the user asserts and with "Assistant advised" for assistant content. Resolve pronouns, and resolve relative dates ("yesterday") against the turn's date. When the user changes an earlier value, state the new value; mention the old one only if the turn itself does.
- source: the "id" of the single turn the item comes from, copied exactly.

Rules:
- Extract mainly what the USER asserts: facts about themselves, their work, plans, numbers, constraints, preferences and instructions. One item per distinct fact; a turn may yield several items or none.
- From assistant turns extract only concrete recommendations or facts the user is likely to rely on later, always worded as assistant advice, never as a user fact.
- Every item must be supported by its source turn alone. Do not infer, generalize, or merge facts across turns.
- Skip greetings, filler, and questions that assert nothing.
- If nothing qualifies, return {"items": []}."#;

/// The response schema, sent as `response_format` (and described in the prompt for endpoints that
/// ignore it).
pub fn schema() -> Value {
    json!({
        "type": "object",
        "properties": {"items": {"type": "array", "items": {
            "type": "object",
            "properties": {
                "type": {"type": "string", "enum": TYPES},
                "slot": {"type": "string"},
                "text": {"type": "string"},
                "source": {"type": "string"}
            },
            "required": ["type", "slot", "text", "source"],
            "additionalProperties": false
        }}},
        "required": ["items"],
        "additionalProperties": false
    })
}

/// One stored turn (or passage of one) as the extractor sees it.
pub struct Turn {
    pub id: String,
    /// `"{speaker} ({role}): {text}"`, as stored.
    pub text: String,
    pub at: Option<String>,
    pub assistant: bool,
}

impl Turn {
    /// An imported turn memory as the extractor sees it. The role is read back off the stored
    /// `"{speaker} ({role}): "` prefix.
    pub fn of(m: &Memory) -> Turn {
        let who = m.body.split(": ").next().unwrap_or("").to_lowercase();
        Turn {
            id: m.frontmatter.provenance.sources[0].clone(),
            text: m.body.clone(),
            at: m.frontmatter.valid_from.clone(),
            assistant: who == "assistant" || who.ends_with("(assistant)"),
        }
    }
}

#[derive(Default)]
pub struct Report {
    pub requests: usize,
    pub failed: usize,
    /// Requests whose answer was not the JSON asked for.
    pub unparsed: usize,
    /// Items thrown away: unknown source id, unknown type, or an empty field.
    pub dropped: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub first_error: Option<String>,
}

/// USD per million (input, output) tokens, for the default model only.
fn price(model: &str) -> Option<(f64, f64)> {
    (model == "anthropic/claude-haiku-5.5").then_some((0.10, 0.50))
}

impl Report {
    pub fn lines(&self, model: &str, derived: usize, fresh: usize, secs: f64) -> String {
        let cost = match price(model) {
            Some((i, o)) if self.input_tokens + self.output_tokens > 0 => format!(
                ", est. cost ${:.4}",
                (self.input_tokens as f64 * i + self.output_tokens as f64 * o) / 1e6
            ),
            _ => String::new(),
        };
        let mut s = format!(
            "enrich: {} request(s) to {model}, {} failed, {} unparsed; {} input + {} output tokens{cost}; {secs:.1}s\n\
             enrich: {derived} derived item(s), {fresh} new, {} dropped",
            self.requests, self.failed, self.unparsed, self.input_tokens, self.output_tokens, self.dropped
        );
        if let Some(e) = &self.first_error {
            s.push_str(&format!("\nenrich: first error: {e}"));
        }
        s
    }
}

/// Replace every line that carries a credential (per the share-gate scanner) before it leaves the
/// machine; a private-key block spans lines, so it takes the whole turn with it.
// ponytail: line granularity, because the scanner reports kinds, not positions.
pub fn redact(text: &str) -> String {
    let blocking = |t: &str| scan_secrets(t).into_iter().find(|f| f.blocking);
    if let Some(f) = blocking(text).filter(|f| f.kind == "private_key") {
        return format!("[redacted: {}]", f.kind);
    }
    text.lines()
        .map(|line| match blocking(line) {
            Some(f) => format!("[redacted: {}]", f.kind),
            None => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Consecutive turns in runs of about `max_tokens`; a longer turn is a run of its own.
fn chunks(turns: &[Turn], max_tokens: usize) -> Vec<&[Turn]> {
    let cost = |t: &Turn| marrow_store::query::estimate_tokens(&t.text);
    let mut out = Vec::new();
    let (mut start, mut used) = (0, 0);
    for (i, t) in turns.iter().enumerate() {
        if i > start && used + cost(t) > max_tokens {
            out.push(&turns[start..i]);
            (start, used) = (i, 0);
        }
        used += cost(t);
    }
    if start < turns.len() {
        out.push(&turns[start..]);
    }
    out
}

enum CallError {
    /// Wrong key, wrong URL or wrong model: every other request would fail the same way.
    Fatal(String),
    Failed(String),
}

/// One chat-completions call with retries; returns the reply text and (input, output) tokens.
fn call(
    cfg: &EnrichConfig,
    key: Option<&str>,
    user: &str,
    plain: &AtomicBool,
) -> Result<(String, u64, u64), CallError> {
    let url = format!("{}/chat/completions", cfg.base_url.trim_end_matches('/'));
    let mut last = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(500 << attempt));
        }
        let mut body = json!({
            "model": cfg.model,
            "temperature": 0,
            "max_tokens": 8192,
            "messages": [
                {"role": "system", "content": SYSTEM_PROMPT},
                {"role": "user", "content": user}
            ]
        });
        let structured = !plain.load(Ordering::Relaxed);
        if structured {
            body["response_format"] = json!({
                "type": "json_schema",
                "json_schema": {"name": "marrow_items", "strict": true, "schema": schema()}
            });
        }
        let mut req = ureq::post(&url).timeout(Duration::from_secs(180));
        if let Some(k) = key {
            req = req.set("authorization", &format!("Bearer {k}"));
        }
        match req.send_json(body) {
            Ok(resp) => {
                let v: Value = resp
                    .into_json()
                    .map_err(|e| CallError::Failed(e.to_string()))?;
                let text = v
                    .pointer("/choices/0/message/content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let tokens = |k: &str| v.pointer(k).and_then(Value::as_u64).unwrap_or(0);
                return Ok((
                    text,
                    tokens("/usage/prompt_tokens"),
                    tokens("/usage/completion_tokens"),
                ));
            }
            Err(ureq::Error::Status(code, resp)) => {
                let detail: String = resp
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(200)
                    .collect();
                last = format!("HTTP {code}: {}", detail.trim());
                match code {
                    401 | 403 | 404 => return Err(CallError::Fatal(last)),
                    // An endpoint without structured outputs: ask again with the prompt alone.
                    400 if structured => plain.store(true, Ordering::Relaxed),
                    429 | 500..=599 => {}
                    _ => return Err(CallError::Failed(last)),
                }
            }
            Err(e) => last = e.to_string(),
        }
    }
    Err(CallError::Failed(last))
}

/// The items in a model reply that cite a turn of this chunk, and how many were dropped; `None`
/// if the reply is not the JSON asked for.
fn parse_items(reply: &str, turns: &[Turn]) -> Option<(Vec<Memory>, usize)> {
    // Tolerate a code fence or a sentence around the object.
    let json = reply.get(reply.find('{')?..=reply.rfind('}')?)?;
    let v: Value = serde_json::from_str(json).ok()?;
    let items = v.get("items")?.as_array()?;
    let by_id: HashMap<&str, &Turn> = turns.iter().map(|t| (t.id.as_str(), t)).collect();
    let mut kept = Vec::new();
    for item in items {
        let field = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or("").trim();
        let (kind, text) = (field("type"), field("text"));
        let slot: String = field("slot")
            .to_lowercase()
            .chars()
            .take(marrow_memdocs::validate::TOPIC_MAX)
            .collect();
        let Some(turn) = by_id.get(field("source")) else {
            continue;
        };
        // The slot becomes the memory's topic: one short line, or the store rejects the whole import.
        if !TYPES.contains(&kind)
            || slot.is_empty()
            || slot.contains('\n')
            || text.is_empty()
            || text.contains('\n')
        {
            continue;
        }
        // What an assistant turn says is advice, whatever the model called it.
        let text = if turn.assistant && !text.starts_with("Assistant") {
            format!("Assistant advised: {text}")
        } else {
            text.to_string()
        };
        let mut tags = vec![DERIVED.to_string(), kind.to_string()];
        if turn.assistant {
            tags.push(ASSISTANT.to_string());
        }
        let mut m = crate::build_memory(
            MemoryKind::Fact,
            Some(slot.clone()),
            None,
            None,
            "enrich".into(),
            tags,
            text.clone(),
        );
        // The second source is the import key: the same turn, slot and text is the same memory.
        m.frontmatter.provenance.sources = vec![
            turn.id.clone(),
            format!("{}#derived:{slot}:{text}", turn.id),
        ];
        if let Some(at) = &turn.at {
            m.frontmatter.created_at = at.clone();
            m.frontmatter.valid_from = Some(at.clone());
        }
        kept.push(m);
    }
    let dropped = items.len() - kept.len();
    Some((kept, dropped))
}

/// Extract derived memories from `turns`, in turn order. Never fails as a whole: what went wrong
/// is counted in the report.
pub fn extract(cfg: &EnrichConfig, turns: &[Turn]) -> (Vec<Memory>, Report) {
    let key = cfg.api_key().map(|(_, k)| k);
    let chunks = chunks(turns, CHUNK_TOKENS);
    let (next, stop, plain) = (
        AtomicUsize::new(0),
        AtomicBool::new(false),
        AtomicBool::new(false),
    );
    let report = Mutex::new(Report::default());
    let found: Mutex<Vec<(usize, Vec<Memory>)>> = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..CONCURRENCY.min(chunks.len()) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= chunks.len() || stop.load(Ordering::Relaxed) {
                    break;
                }
                let user: String = chunks[i]
                    .iter()
                    .map(|t| {
                        let date = t.at.as_deref().map(|a| &a[..a.len().min(10)]);
                        json!({"id": t.id, "date": date, "text": redact(&t.text)}).to_string()
                            + "\n"
                    })
                    .collect();
                let result = call(cfg, key.as_deref(), &user, &plain);
                let mut r = report.lock().unwrap();
                r.requests += 1;
                match result {
                    Ok((reply, input, output)) => {
                        r.input_tokens += input;
                        r.output_tokens += output;
                        match parse_items(&reply, chunks[i]) {
                            Some((items, dropped)) => {
                                r.dropped += dropped;
                                found.lock().unwrap().push((i, items));
                            }
                            None => r.unparsed += 1,
                        }
                    }
                    Err(e) => {
                        r.failed += 1;
                        let msg = match e {
                            CallError::Fatal(m) => {
                                stop.store(true, Ordering::Relaxed);
                                m
                            }
                            CallError::Failed(m) => m,
                        };
                        r.first_error.get_or_insert(msg);
                    }
                }
            });
        }
    });
    let mut found = found.into_inner().unwrap();
    found.sort_by_key(|(i, _)| *i);
    let mut seen = HashSet::new();
    let items = found
        .into_iter()
        .flat_map(|(_, items)| items)
        .filter(|m| seen.insert(m.frontmatter.provenance.sources[1].clone()))
        .collect();
    (items, report.into_inner().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(id: &str, text: &str, assistant: bool) -> Turn {
        Turn {
            id: id.into(),
            text: text.into(),
            at: Some("2024-04-01T12:00:00.000000000Z".into()),
            assistant,
        }
    }

    #[test]
    fn chunks_keep_turn_order_and_never_split_a_turn() {
        let turns: Vec<Turn> = (0..5)
            .map(|i| turn(&format!("t{i}"), &"x".repeat(40), false))
            .collect();
        let sizes: Vec<usize> = chunks(&turns, 25).iter().map(|c| c.len()).collect();
        assert_eq!(sizes, [2, 2, 1]);
        assert_eq!(chunks(&turns, 1).len(), 5);
        assert!(chunks(&[], 25).is_empty());
    }

    #[test]
    fn redacts_lines_with_credentials_and_whole_private_keys() {
        let key = format!("sk-ant-{}", "a".repeat(40));
        let out = redact(&format!("my key is {key}\nthe tool is 85% accurate"));
        assert_eq!(out, "[redacted: anthropic_key]\nthe tool is 85% accurate");
        let pem = "note\n-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----";
        assert_eq!(redact(pem), "[redacted: private_key]");
        assert_eq!(redact("mail me at a@b.co"), "mail me at a@b.co");
    }

    #[test]
    fn keeps_valid_items_and_drops_the_rest() {
        let turns = [
            turn("t1", "Ann (user): it is 85% accurate", false),
            turn("t2", "Bot (assistant): aim for 90%", true),
        ];
        let reply = r#"```json
{"items": [
 {"type":"state","slot":"Screening_Tool.Accuracy","text":"User said the tool is 85% accurate.","source":"t1"},
 {"type":"state","slot":"screening_tool.accuracy","text":"The target is 90%.","source":"t2"},
 {"type":"state","slot":"x.y","text":"User said z.","source":"t9"},
 {"type":"opinion","slot":"x.y","text":"User said z.","source":"t1"},
 {"type":"state","slot":"","text":"User said z.","source":"t1"}
]}
```"#;
        let (items, dropped) = parse_items(reply, &turns).unwrap();
        assert_eq!((items.len(), dropped), (2, 3));
        let fm = &items[0].frontmatter;
        assert_eq!(fm.topic.as_deref(), Some("screening_tool.accuracy"));
        assert_eq!(fm.tags, ["derived", "state"]);
        assert_eq!(fm.provenance.sources[0], "t1");
        assert_eq!(fm.valid_from, turns[0].at);
        assert_eq!(items[1].body, "Assistant advised: The target is 90%.");
        assert!(items[1].frontmatter.tags.contains(&ASSISTANT.to_string()));

        // A slot past the store's topic limit is cut to fit instead of failing the import.
        let long = format!(
            r#"{{"items": [{{"type":"state","slot":"{}","text":"User said z.","source":"t1"}}]}}"#,
            "a".repeat(60)
        );
        let (items, _) = parse_items(&long, &turns).unwrap();
        assert_eq!(
            items[0].frontmatter.topic.as_deref().map(str::len),
            Some(48)
        );

        assert!(parse_items("sorry, I cannot", &turns).is_none());
        assert!(parse_items(r#"{"items": [{"type": "sta"#, &turns).is_none());
    }
}
