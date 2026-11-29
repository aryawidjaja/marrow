//! An append-only, hash-chained event ledger.
//!
//! Every event records the hash of the previous one, and its own hash covers that link, forming a
//! tamper-evident chain: edit or remove any past entry and [`EpisodicLog::verify`] reports the
//! break. This is both the episodic memory (a raw, timestamped record that is never rewritten) and
//! the audit trail.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

/// A new event to append. `seq`, timestamp, and hashes are filled in by the log.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewEvent {
    /// What happened: "write", "supersede", "observe", "correct", ...
    pub kind: String,
    /// Who caused it.
    pub actor: String,
    /// The memory this concerns, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    /// A short human-readable description.
    pub summary: String,
    /// Event-specific structured payload.
    #[serde(default)]
    pub data: serde_json::Value,
}

impl NewEvent {
    pub fn new(kind: &str, actor: &str, summary: &str) -> Self {
        NewEvent {
            kind: kind.to_string(),
            actor: actor.to_string(),
            memory_id: None,
            summary: summary.to_string(),
            data: serde_json::Value::Null,
        }
    }

    pub fn memory(mut self, id: &str) -> Self {
        self.memory_id = Some(id.to_string());
        self
    }
}

/// A recorded event, with its position, timestamp, and chain hashes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub seq: u64,
    pub ts: String,
    pub kind: String,
    pub actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_id: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub data: serde_json::Value,
    pub content_hash: String,
    pub prev_hash: String,
}

/// Errors from the ledger.
#[derive(Debug)]
pub enum Error {
    Io(String),
    Parse(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(m) => write!(f, "episodic io error: {m}"),
            Error::Parse(m) => write!(f, "episodic parse error: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e.to_string())
    }
}

/// Size at which the active file is sealed into a segment and a fresh one started.
const SEGMENT_CAP: u64 = 8 * 1024 * 1024;

/// An append-only ledger backed by JSONL segments.
///
/// New events go to the active file, `log.jsonl`. Once it reaches the segment cap it is sealed by
/// renaming it to `log.<last seq, zero-padded>.jsonl` and the chain carries on in a fresh active
/// file, so no single file grows without bound and tail reads never touch old segments.
///
/// Appends are serialized across threads and processes with an advisory file lock, and the chain
/// tip (`seq` + `prev_hash`) is re-read from disk under that lock on every append — so two sessions
/// writing at once can't interleave lines or collide on a sequence number. Every append is synced
/// to disk before it returns, and a line torn by a crash is dropped by the next append.
pub struct EpisodicLog {
    path: PathBuf,
    segment_cap: u64,
}

impl EpisodicLog {
    /// Open (creating the directory if needed) the ledger at `<root>/.marrow/episodic/log.jsonl`.
    pub fn open(root: impl AsRef<Path>) -> Result<EpisodicLog, Error> {
        let dir = root.as_ref().join(".marrow/episodic");
        fs::create_dir_all(&dir)?;
        Ok(EpisodicLog {
            path: dir.join("log.jsonl"),
            segment_cap: SEGMENT_CAP,
        })
    }

    /// Override the size at which the active file is sealed (default 8 MB).
    pub fn with_segment_cap(mut self, bytes: u64) -> Self {
        self.segment_cap = bytes;
        self
    }

    /// Append an event, returning the stored record. Holds an exclusive lock for the whole
    /// read-tip-then-write so concurrent writers serialize instead of corrupting the log.
    pub fn append(&mut self, ev: NewEvent) -> Result<Event, Error> {
        let _lock = self.lock(true)?;
        repair_torn_tail(&self.path)?;

        let (last_seq, last_hash) = match self.tip()? {
            Some(e) => (e.seq, e.content_hash),
            None => (0, String::new()),
        };
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let mut dir_changed = false;
        // A non-empty active file always holds the tip, so `last_seq` names the sealed segment.
        if fs::metadata(&self.path).is_ok_and(|m| m.len() >= self.segment_cap) {
            fs::rename(&self.path, dir.join(format!("log.{last_seq:020}.jsonl")))?;
            dir_changed = true;
        }

        let mut event = Event {
            seq: last_seq + 1,
            ts: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
            kind: ev.kind,
            actor: ev.actor,
            memory_id: ev.memory_id,
            summary: ev.summary,
            data: ev.data,
            content_hash: String::new(),
            prev_hash: last_hash,
        };
        event.content_hash = event_hash(&event, true);

        dir_changed |= !self.path.exists();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let line = serde_json::to_string(&event).map_err(|e| Error::Parse(e.to_string()))?;
        // One write of the whole framed line, under the lock — never an interleaved line. A crash
        // mid-write can still tear it; the next append's `repair_torn_tail` drops the fragment.
        file.write_all(format!("{line}\n").as_bytes())?;
        file.sync_data()?;
        if dir_changed {
            sync_dir(dir);
        }
        Ok(event)
    }

    /// Open and lock the sidecar lock file (`log.lock`). Exclusive for writers, shared for readers,
    /// so a read never observes a half-written line or a rotation in progress. Dropping the
    /// returned handle releases the lock.
    fn lock(&self, exclusive: bool) -> Result<File, Error> {
        let lock_path = self.path.with_extension("lock");
        let f = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        if exclusive {
            f.lock_exclusive()?;
        } else {
            f.lock_shared()?;
        }
        Ok(f)
    }

    /// Every ledger file, oldest first: sealed segments by their last seq, then the active file.
    fn files(&self) -> Result<Vec<PathBuf>, Error> {
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let mut sealed: Vec<(u64, PathBuf)> = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let last_seq = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("log."))
                .and_then(|n| n.strip_suffix(".jsonl"))
                .and_then(|n| n.parse::<u64>().ok());
            if let Some(seq) = last_seq {
                sealed.push((seq, path));
            }
        }
        sealed.sort();
        let mut files: Vec<PathBuf> = sealed.into_iter().map(|(_, p)| p).collect();
        files.push(self.path.clone());
        Ok(files)
    }

    /// Visit events newest first, across segments, until `f` returns false. Caller holds the lock.
    fn scan_back(&self, f: &mut dyn FnMut(Event) -> bool) -> Result<(), Error> {
        for path in self.files()?.iter().rev() {
            if !scan_file_back(path, f)? {
                break;
            }
        }
        Ok(())
    }

    /// Visit events oldest first, across segments, until `f` returns false. Caller holds the lock.
    fn scan(&self, f: &mut dyn FnMut(Event) -> bool) -> Result<(), Error> {
        for path in self.files()? {
            let file = match File::open(&path) {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line)? == 0 {
                    break;
                }
                let torn = line.last() != Some(&b'\n');
                if let Some(event) = parse_line(&line, torn)? {
                    if !f(event) {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    /// The last recorded event, or `None` for an empty ledger. Caller holds the lock.
    fn tip(&self) -> Result<Option<Event>, Error> {
        let mut tip = None;
        self.scan_back(&mut |e| {
            tip = Some(e);
            false
        })?;
        Ok(tip)
    }

    /// All events in order.
    pub fn read_all(&self) -> Result<Vec<Event>, Error> {
        let _lock = self.lock(false)?;
        let mut out = Vec::new();
        self.scan(&mut |e| {
            out.push(e);
            true
        })?;
        Ok(out)
    }

    /// Events with `seq` greater than `after`. Reads backward from the tip, so the cost follows
    /// the number of events returned, not the size of the ledger.
    pub fn since(&self, after: u64) -> Result<Vec<Event>, Error> {
        let _lock = self.lock(false)?;
        let mut out = Vec::new();
        self.scan_back(&mut |e| {
            let newer = e.seq > after;
            if newer {
                out.push(e);
            }
            newer
        })?;
        out.reverse();
        Ok(out)
    }

    /// The newest `limit` events, oldest first. Reads backward from EOF instead of parsing the
    /// whole ledger.
    pub fn tail(&self, limit: usize) -> Result<Vec<Event>, Error> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let _lock = self.lock(false)?;
        let mut out = Vec::new();
        self.scan_back(&mut |e| {
            out.push(e);
            out.len() < limit
        })?;
        out.reverse();
        Ok(out)
    }

    /// Verify the chain. `Ok(())` if intact, else the `seq` of the first broken or unreadable
    /// entry (0 if the ledger could not be opened at all). Streams the segments, so memory stays
    /// flat however long the ledger is.
    pub fn verify(&self) -> Result<(), u64> {
        let _lock = self.lock(false).map_err(|_| 0u64)?;
        let mut prev = String::new();
        let mut seq = 0u64;
        let mut broken = None;
        let scanned = self.scan(&mut |e| {
            seq += 1;
            // v1 entries (written before the hash covered `prev_hash`) still verify as they are.
            let hash_ok =
                e.content_hash == event_hash(&e, true) || e.content_hash == event_hash(&e, false);
            if e.seq != seq || e.prev_hash != prev || !hash_ok {
                broken = Some(seq);
                return false;
            }
            prev = e.content_hash;
            true
        });
        match (broken, scanned) {
            (Some(at), _) => Err(at),
            (None, Err(Error::Parse(_))) => Err(seq + 1),
            (None, Err(Error::Io(_))) => Err(0),
            (None, Ok(())) => Ok(()),
        }
    }
}

/// SHA-256 over the canonical content of an event.
///
/// v1 covers `seq`, `ts`, `kind`, `actor`, `memory_id`, `summary` and `data`. v2 adds a domain
/// tag and `prev_hash`, so each hash commits to everything before it: changing any entry changes
/// the tip hash, instead of only needing the next entry's `prev_hash` patched. New entries are
/// always v2; v1 is kept to verify ledgers written by older versions.
fn event_hash(e: &Event, v2: bool) -> String {
    #[derive(Serialize)]
    struct Canonical<'a> {
        seq: u64,
        ts: &'a str,
        kind: &'a str,
        actor: &'a str,
        memory_id: &'a Option<String>,
        summary: &'a str,
        data: &'a serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        prev_hash: Option<&'a str>,
    }
    let canonical = Canonical {
        seq: e.seq,
        ts: &e.ts,
        kind: &e.kind,
        actor: &e.actor,
        memory_id: &e.memory_id,
        summary: &e.summary,
        data: &e.data,
        prev_hash: v2.then_some(e.prev_hash.as_str()),
    };
    let mut hasher = Sha256::new();
    if v2 {
        hasher.update(b"marrow-ledger-v2\0");
    }
    hasher.update(serde_json::to_vec(&canonical).unwrap_or_default());
    hex::encode(hasher.finalize())
}

/// Size of each backward read when scanning from EOF.
const TAIL_CHUNK: usize = 64 * 1024;

/// Parse one ledger line. Blank lines are skipped. `torn_ok` marks the unterminated bytes at the
/// end of a file: if they don't parse they are a write cut short by a crash, not corruption.
fn parse_line(line: &[u8], torn_ok: bool) -> Result<Option<Event>, Error> {
    if line.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    match serde_json::from_slice(line) {
        Ok(event) => Ok(Some(event)),
        Err(_) if torn_ok => Ok(None),
        Err(e) => Err(Error::Parse(e.to_string())),
    }
}

/// Visit the events of one file newest first until `f` returns false. Returns whether the caller
/// should carry on into older files.
fn scan_file_back(path: &Path, f: &mut dyn FnMut(Event) -> bool) -> Result<bool, Error> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e.into()),
    };
    let mut pos = file.seek(SeekFrom::End(0))?;
    let mut pending: Vec<u8> = Vec::new();
    // True until the first newline is seen: the bytes after it are the file's unterminated tail.
    let mut at_eof = true;

    while pos > 0 {
        let step = TAIL_CHUNK.min(pos as usize);
        pos -= step as u64;
        file.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; step];
        file.read_exact(&mut buf)?;
        buf.extend_from_slice(&pending);

        let mut cut = buf.len();
        while let Some(nl) = buf[..cut].iter().rposition(|&b| b == b'\n') {
            if let Some(event) = parse_line(&buf[nl + 1..cut], at_eof)? {
                if !f(event) {
                    return Ok(false);
                }
            }
            at_eof = false;
            cut = nl;
        }
        buf.truncate(cut);
        pending = buf;
    }
    if let Some(event) = parse_line(&pending, at_eof)? {
        if !f(event) {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Make the active file end on a line boundary before appending to it. A crash can leave a
/// partial last line; left alone it would glue itself to the next event and poison the tip. A
/// fragment that is not a whole event is cut off; a whole event that merely lacks its newline
/// (a hand-edited file) is kept and terminated.
fn repair_torn_tail(path: &Path) -> Result<(), Error> {
    let mut file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut pos = file.seek(SeekFrom::End(0))?;
    let mut tail: Vec<u8> = Vec::new();
    // Walk back to the last newline, collecting what follows it.
    let keep = loop {
        if pos == 0 {
            break 0;
        }
        let step = TAIL_CHUNK.min(pos as usize);
        pos -= step as u64;
        file.seek(SeekFrom::Start(pos))?;
        let mut buf = vec![0u8; step];
        file.read_exact(&mut buf)?;
        match buf.iter().rposition(|&b| b == b'\n') {
            Some(nl) => {
                tail.splice(0..0, buf[nl + 1..].iter().copied());
                break pos + nl as u64 + 1;
            }
            None => {
                tail.splice(0..0, buf);
            }
        }
    };
    if tail.is_empty() {
        return Ok(());
    }
    if serde_json::from_slice::<Event>(&tail).is_ok() {
        file.seek(SeekFrom::End(0))?;
        file.write_all(b"\n")?;
    } else {
        file.set_len(keep)?;
    }
    file.sync_data()?;
    Ok(())
}

/// Persist a rename or file creation by syncing the directory entry. Best effort; a no-op where
/// directories can't be opened for sync.
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_chains_and_increments_seq() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        let a = log
            .append(NewEvent::new("write", "agent", "stored fact"))
            .unwrap();
        let b = log
            .append(NewEvent::new("write", "agent", "stored decision"))
            .unwrap();
        assert_eq!(a.seq, 1);
        assert_eq!(b.seq, 2);
        assert_eq!(a.prev_hash, "");
        assert_eq!(b.prev_hash, a.content_hash);
    }

    #[test]
    fn verify_passes_for_intact_chain() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        for i in 0..5 {
            log.append(NewEvent::new("observe", "agent", &format!("event {i}")))
                .unwrap();
        }
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn verify_detects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        log.append(NewEvent::new("write", "agent", "original"))
            .unwrap();
        log.append(NewEvent::new("write", "agent", "second"))
            .unwrap();

        // Tamper with the first line's summary directly on disk.
        let path = dir.path().join(".marrow/episodic/log.jsonl");
        let content = fs::read_to_string(&path).unwrap();
        let tampered = content.replacen("original", "forged", 1);
        fs::write(&path, tampered).unwrap();

        assert_eq!(log.verify(), Err(1));
    }

    #[test]
    fn persists_and_continues_chain_across_reopen() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut log = EpisodicLog::open(dir.path()).unwrap();
            log.append(NewEvent::new("write", "agent", "first"))
                .unwrap();
        }
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        let next = log
            .append(NewEvent::new("write", "agent", "second"))
            .unwrap();
        assert_eq!(next.seq, 2);
        assert_eq!(log.read_all().unwrap().len(), 2);
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn since_returns_only_newer_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        log.append(NewEvent::new("a", "x", "one")).unwrap();
        log.append(NewEvent::new("b", "x", "two")).unwrap();
        log.append(NewEvent::new("c", "x", "three")).unwrap();
        let recent = log.since(1).unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].seq, 2);
    }

    #[test]
    fn concurrent_appends_never_interleave_or_collide() {
        use std::sync::Arc;
        use std::thread;

        let dir = Arc::new(tempfile::tempdir().unwrap());
        let (writers, per) = (8, 25);

        let handles: Vec<_> = (0..writers)
            .map(|w| {
                let dir = Arc::clone(&dir);
                thread::spawn(move || {
                    // Each thread is its own writer (stands in for a separate process/session).
                    let mut log = EpisodicLog::open(dir.path()).unwrap();
                    for i in 0..per {
                        log.append(NewEvent::new("write", "agent", &format!("w{w} e{i}")))
                            .unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let log = EpisodicLog::open(dir.path()).unwrap();
        let events = log.read_all().unwrap(); // would error on a torn line
        assert_eq!(events.len(), writers * per);

        // Sequence numbers are unique and gap-free (no two writers grabbed the same seq).
        let mut seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
        seqs.sort_unstable();
        assert_eq!(seqs, (1..=(writers * per) as u64).collect::<Vec<_>>());

        // And the hash chain is intact.
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn tail_matches_the_end_of_read_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        assert!(log.tail(5).unwrap().is_empty(), "empty ledger");

        for i in 0..250 {
            let mut ev = NewEvent::new("progress", "agent", &format!("event {i}"));
            ev.data = serde_json::json!({ "pad": "x".repeat(600) });
            log.append(ev).unwrap();
        }
        let all = log.read_all().unwrap();

        for n in [1usize, 3, 40, 250, 400] {
            let want: Vec<u64> = all.iter().rev().take(n).rev().map(|e| e.seq).collect();
            let got: Vec<u64> = log.tail(n).unwrap().iter().map(|e| e.seq).collect();
            assert_eq!(got, want, "tail({n}) must match the end of read_all");
        }
        assert!(log.tail(0).unwrap().is_empty());
    }

    #[test]
    fn append_does_not_read_the_whole_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        let mut ev = NewEvent::new("write", "agent", "seed");
        ev.data = serde_json::json!({ "pad": "y".repeat(2000) });
        for _ in 0..400 {
            log.append(ev.clone()).unwrap();
        }
        // A ledger far larger than one backward chunk still chains correctly from a tip read.
        let path = dir.path().join(".marrow/episodic/log.jsonl");
        assert!(fs::metadata(&path).unwrap().len() > TAIL_CHUNK as u64);
        let next = log
            .append(NewEvent::new("write", "agent", "after"))
            .unwrap();
        assert_eq!(next.seq, 401);
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn carries_memory_id_and_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        let mut ev = NewEvent::new("write", "agent", "stored").memory("01ABC");
        ev.data = serde_json::json!({"topic": "auth"});
        let stored = log.append(ev).unwrap();
        assert_eq!(stored.memory_id.as_deref(), Some("01ABC"));
        assert_eq!(stored.data["topic"], "auth");
    }

    /// Rewrite a ledger file through `f`, one parsed event per line.
    fn rewrite(path: &Path, f: impl Fn(&mut Vec<Event>)) {
        let mut events: Vec<Event> = fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        f(&mut events);
        let out: String = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        fs::write(path, out).unwrap();
    }

    #[test]
    fn rehashing_an_edited_entry_and_patching_the_next_link_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        for s in ["original", "second", "third"] {
            log.append(NewEvent::new("write", "agent", s)).unwrap();
        }
        // The forger knows the algorithm: edit entry 1, recompute its hash, fix entry 2's link.
        rewrite(&dir.path().join(".marrow/episodic/log.jsonl"), |ev| {
            ev[0].summary = "forged".into();
            ev[0].content_hash = event_hash(&ev[0], true);
            ev[1].prev_hash = ev[0].content_hash.clone();
        });
        assert_eq!(log.verify(), Err(2), "entry 2's hash covers its prev_hash");
    }

    #[test]
    fn a_v1_ledger_still_verifies_and_continues_as_v2() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        for s in ["one", "two", "three"] {
            log.append(NewEvent::new("write", "agent", s)).unwrap();
        }
        // Turn it into what an older version wrote: hashes that don't cover prev_hash.
        rewrite(&dir.path().join(".marrow/episodic/log.jsonl"), |ev| {
            let mut prev = String::new();
            for e in ev.iter_mut() {
                e.prev_hash = prev.clone();
                e.content_hash = event_hash(e, false);
                prev = e.content_hash.clone();
            }
        });
        assert_eq!(log.verify(), Ok(()));

        let next = log.append(NewEvent::new("write", "agent", "four")).unwrap();
        assert_eq!(next.seq, 4);
        assert_eq!(next.content_hash, event_hash(&next, true));
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn v1_hash_matches_the_pre_v2_encoding() {
        // Golden v1 entry, hashed independently of this crate (sha256 of the compact JSON of the
        // seven content fields), so entries written before v2 keep verifying.
        let e: Event = serde_json::from_str(
            r#"{"seq":7,"ts":"2026-06-06T00:00:00Z","kind":"write","actor":"agent","memory_id":"01ABC","summary":"stored","data":{"topic":"auth"},"content_hash":"0f9cb72ce89f225a7b3dd186974d6d4a4c69a80e02182715dc5f6f5d0e68364f","prev_hash":"aa"}"#,
        )
        .unwrap();
        assert_eq!(e.content_hash, event_hash(&e, false));
    }

    #[test]
    fn a_torn_last_line_is_dropped_instead_of_blocking_appends() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        log.append(NewEvent::new("write", "agent", "one")).unwrap();
        log.append(NewEvent::new("write", "agent", "two")).unwrap();
        let path = dir.path().join(".marrow/episodic/log.jsonl");
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"seq":3,"ts":"2026-01-01T00:00:00Z","kind":"wri"#)
            .unwrap();

        // Readers ignore the fragment...
        assert_eq!(log.read_all().unwrap().len(), 2);
        assert_eq!(log.tail(1).unwrap()[0].seq, 2);
        assert_eq!(log.verify(), Ok(()));
        // ...and the next append removes it and carries the chain on.
        let next = log
            .append(NewEvent::new("write", "agent", "three"))
            .unwrap();
        assert_eq!(next.seq, 3);
        assert_eq!(log.read_all().unwrap().len(), 3);
        assert_eq!(log.verify(), Ok(()));
        assert!(!fs::read_to_string(&path).unwrap().contains("\"wri\""));
    }

    #[test]
    fn a_whole_last_line_missing_its_newline_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        log.append(NewEvent::new("write", "agent", "one")).unwrap();
        log.append(NewEvent::new("write", "agent", "two")).unwrap();
        let path = dir.path().join(".marrow/episodic/log.jsonl");
        let content = fs::read_to_string(&path).unwrap();
        fs::write(&path, content.trim_end()).unwrap();

        assert_eq!(log.read_all().unwrap().len(), 2);
        let next = log
            .append(NewEvent::new("write", "agent", "three"))
            .unwrap();
        assert_eq!(next.seq, 3);
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn corruption_in_the_middle_is_reported_not_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = EpisodicLog::open(dir.path()).unwrap();
        for s in ["one", "two", "three"] {
            log.append(NewEvent::new("write", "agent", s)).unwrap();
        }
        let path = dir.path().join(".marrow/episodic/log.jsonl");
        let content = fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = content.lines().collect();
        lines[1] = "{not json";
        fs::write(&path, lines.join("\n") + "\n").unwrap();

        assert!(log.read_all().is_err());
        assert_eq!(log.verify(), Err(2));
    }

    fn padded(i: usize) -> NewEvent {
        let mut ev = NewEvent::new("progress", "agent", &format!("event {i}"));
        ev.data = serde_json::json!({ "pad": "x".repeat(300) });
        ev
    }

    fn rotating(dir: &Path) -> EpisodicLog {
        EpisodicLog::open(dir).unwrap().with_segment_cap(4000)
    }

    /// Paths of the sealed segments, oldest first.
    fn segments(dir: &Path) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = fs::read_dir(dir.join(".marrow/episodic"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_str().unwrap();
                name.ends_with(".jsonl") && name != "log.jsonl"
            })
            .collect();
        paths.sort();
        paths
    }

    #[test]
    fn rotation_seals_segments_and_the_chain_continues_across_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = rotating(dir.path());
        for i in 0..100 {
            log.append(padded(i)).unwrap();
        }
        let sealed = segments(dir.path());
        assert!(sealed.len() >= 3, "expected several segments: {sealed:?}");
        for path in &sealed {
            let len = fs::metadata(path).unwrap().len();
            assert!(len < 5000, "{path:?} overshot the cap: {len}");
        }

        let seqs: Vec<u64> = log.read_all().unwrap().iter().map(|e| e.seq).collect();
        assert_eq!(seqs, (1..=100).collect::<Vec<u64>>());
        assert_eq!(log.verify(), Ok(()));

        // Tail and since cross segment boundaries.
        for n in [1usize, 15, 60, 100, 150] {
            let want: Vec<u64> = seqs.iter().rev().take(n).rev().copied().collect();
            let got: Vec<u64> = log.tail(n).unwrap().iter().map(|e| e.seq).collect();
            assert_eq!(got, want, "tail({n})");
        }
        for after in [0u64, 37, 99, 100] {
            let got: Vec<u64> = log.since(after).unwrap().iter().map(|e| e.seq).collect();
            assert_eq!(
                got,
                (after + 1..=100).collect::<Vec<u64>>(),
                "since({after})"
            );
        }
    }

    #[test]
    fn append_chains_from_a_sealed_segment_when_no_active_file_exists() {
        // The state a crash leaves between sealing a segment and writing the next event.
        let dir = tempfile::tempdir().unwrap();
        let mut log = rotating(dir.path());
        let a = log.append(padded(0)).unwrap();
        let b = log.append(padded(1)).unwrap();
        let active = dir.path().join(".marrow/episodic/log.jsonl");
        fs::rename(
            &active,
            active.with_file_name(format!("log.{:020}.jsonl", b.seq)),
        )
        .unwrap();

        let c = rotating(dir.path()).append(padded(2)).unwrap();
        assert_eq!((a.seq, c.seq), (1, 3));
        assert_eq!(c.prev_hash, b.content_hash);
        assert_eq!(log.verify(), Ok(()));
    }

    #[test]
    fn tampering_inside_a_sealed_segment_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = rotating(dir.path());
        for i in 0..40 {
            log.append(padded(i)).unwrap();
        }
        let first = &segments(dir.path())[0];
        let content = fs::read_to_string(first).unwrap();
        fs::write(first, content.replacen("event 2", "forged 2", 1)).unwrap();
        assert_eq!(log.verify(), Err(3));
    }

    #[test]
    fn tail_reads_never_reach_older_segments() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = rotating(dir.path());
        for i in 0..40 {
            log.append(padded(i)).unwrap();
        }
        // Wreck the oldest segment: since/tail/append must never get that far.
        fs::write(&segments(dir.path())[0], "garbage\n").unwrap();
        assert_eq!(log.since(38).unwrap().len(), 2);
        assert_eq!(log.tail(3).unwrap().len(), 3);
        assert_eq!(log.append(padded(40)).unwrap().seq, 41);
        assert!(log.read_all().is_err());
    }
}
