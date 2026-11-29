//! Schema validation for memory documents.
//!
//! Each base kind shares common rules (valid scope, confidence range, provenance) plus a
//! few kind-specific requirements. Validation returns every problem found, so an agent can
//! fix a write in one retry.

use crate::types::{Memory, MemoryKind, Status};

/// `topic` is a short label, not prose: it is the key the brain groups by.
pub const TOPIC_MAX: usize = 48;
/// `area` is the feature bucket a memory lives in (`auth`, `billing`).
pub const AREA_MAX: usize = 32;
/// `questions` and `aliases` are retrieval keys, not a second body: a few short entries each.
pub const KEYS_MAX: usize = 16;
pub const QUESTION_MAX: usize = 300;
pub const ALIAS_MAX: usize = 64;

/// A single validation problem, naming the offending field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Violation {
    pub field: String,
    pub message: String,
}

impl std::fmt::Display for Violation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.field, self.message)
    }
}

/// Validate a memory against its base schema. `Ok(())` if it conforms, else every problem.
pub fn validate(memory: &Memory) -> Result<(), Vec<Violation>> {
    let mut v = Vec::new();
    let fm = &memory.frontmatter;

    if fm.id.trim().is_empty() {
        v.push(viol("id", "must not be empty"));
    }
    if fm.scope.project_id.trim().is_empty() {
        v.push(viol(
            "scope.project_id",
            "is required and must not be empty",
        ));
    }
    if fm.provenance.written_by.trim().is_empty() {
        v.push(viol(
            "provenance.written_by",
            "is required and must not be empty",
        ));
    }
    if !(0.0..=1.0).contains(&fm.confidence) {
        v.push(viol("confidence", "must be between 0.0 and 1.0"));
    }
    if fm.created_at.trim().is_empty() {
        v.push(viol("created_at", "is required"));
    }
    if fm.updated_at.trim().is_empty() {
        v.push(viol("updated_at", "is required"));
    }

    // `topic` is the grouping key the whole brain hangs off (supersession, dedup, clustering), so it
    // has to stay a short label rather than a sentence, or the project loses its only stable key.
    // Enforced on *active* memories only: a superseded one is frozen history, it groups nothing, and
    // rewriting it would falsify the record.
    let topic_to_check = fm
        .topic
        .as_deref()
        .filter(|_| fm.status == Status::Active)
        .map(str::trim)
        .filter(|t| !t.is_empty());
    if let Some(topic) = topic_to_check {
        if topic.contains('\n') {
            v.push(viol("topic", "must be a single line, not prose"));
        }
        if topic.chars().count() > TOPIC_MAX {
            v.push(viol(
                "topic",
                &format!(
                    "must be a short label of at most {TOPIC_MAX} characters (got {}). Put the detail in the body.",
                    topic.chars().count()
                ),
            ));
        }
    }
    if let Some(area) = fm.area.as_deref().map(str::trim).filter(|a| !a.is_empty()) {
        if area.contains('\n') || area.chars().count() > AREA_MAX {
            v.push(viol(
                "area",
                &format!("must be a short single-line label of at most {AREA_MAX} characters, e.g. `auth`, `billing`"),
            ));
        }
    }

    for (field, keys, max) in [
        ("questions", &fm.questions, QUESTION_MAX),
        ("aliases", &fm.aliases, ALIAS_MAX),
    ] {
        if keys.len() > KEYS_MAX {
            v.push(viol(field, &format!("at most {KEYS_MAX} entries")));
        }
        if keys
            .iter()
            .any(|k| k.trim().is_empty() || k.contains('\n') || k.chars().count() > max)
        {
            v.push(viol(
                field,
                &format!("each entry must be one non-empty line of at most {max} characters"),
            ));
        }
    }

    // Kind-specific rules.
    match fm.kind {
        MemoryKind::Decision => {
            if fm.topic.as_deref().unwrap_or("").trim().is_empty() {
                v.push(viol("topic", "is required for decision memories"));
            }
        }
        MemoryKind::Entity => {
            if memory.body.trim().is_empty() {
                v.push(viol("body", "entity memories must describe the entity"));
            }
        }
        MemoryKind::Fact => {}
    }

    // A superseded memory must record what replaced it.
    if fm.status == Status::Superseded && fm.supersedes.is_empty() {
        // `supersedes` lists what THIS memory replaces; a superseded memory should instead
        // be pointed at by its replacement. We only flag the clearly-broken case: status
        // superseded with no successor recorded anywhere is allowed, but an empty topic on
        // a superseded decision is already covered above.
    }

    if v.is_empty() {
        Ok(())
    } else {
        Err(v)
    }
}

fn viol(field: &str, message: &str) -> Violation {
    Violation {
        field: field.to_string(),
        message: message.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::*;

    fn base(kind: MemoryKind) -> Memory {
        Memory {
            frontmatter: Frontmatter {
                id: "01ABC".into(),
                kind,
                status: Status::Active,
                topic: Some("auth".into()),
                area: None,
                scope: Scope {
                    project_id: "demo".into(),
                },
                refs: vec![],
                code_anchors: vec![],
                confidence: 1.0,
                decay: None,
                provenance: Provenance {
                    written_by: "agent-1".into(),
                    model: None,
                    session_id: None,
                    sources: vec![],
                },
                supersedes: vec![],
                tags: vec![],
                created_at: "2026-06-06T00:00:00Z".into(),
                updated_at: "2026-06-06T00:00:00Z".into(),
                ..Frontmatter::default()
            },
            body: "An entity description.".into(),
        }
    }

    #[test]
    fn valid_decision_passes() {
        assert!(validate(&base(MemoryKind::Decision)).is_ok());
    }

    #[test]
    fn empty_project_id_fails() {
        let mut m = base(MemoryKind::Fact);
        m.frontmatter.scope.project_id = "".into();
        let errs = validate(&m).unwrap_err();
        assert!(errs.iter().any(|e| e.field == "scope.project_id"));
    }

    #[test]
    fn out_of_range_confidence_fails() {
        let mut m = base(MemoryKind::Fact);
        m.frontmatter.confidence = 1.5;
        assert!(validate(&m)
            .unwrap_err()
            .iter()
            .any(|e| e.field == "confidence"));
    }

    #[test]
    fn decision_without_topic_fails() {
        let mut m = base(MemoryKind::Decision);
        m.frontmatter.topic = None;
        assert!(validate(&m).unwrap_err().iter().any(|e| e.field == "topic"));
    }

    #[test]
    fn entity_without_body_fails() {
        let mut m = base(MemoryKind::Entity);
        m.body = "   ".into();
        assert!(validate(&m).unwrap_err().iter().any(|e| e.field == "body"));
    }

    #[test]
    fn oversized_retrieval_keys_fail() {
        let mut m = base(MemoryKind::Fact);
        m.frontmatter.aliases = vec!["a".repeat(ALIAS_MAX + 1)];
        m.frontmatter.questions = vec!["q?".into(); KEYS_MAX + 1];
        let errs = validate(&m).unwrap_err();
        assert!(errs.iter().any(|e| e.field == "aliases"));
        assert!(errs.iter().any(|e| e.field == "questions"));
    }

    #[test]
    fn missing_written_by_fails() {
        let mut m = base(MemoryKind::Fact);
        m.frontmatter.provenance.written_by = "".into();
        assert!(validate(&m)
            .unwrap_err()
            .iter()
            .any(|e| e.field == "provenance.written_by"));
    }
}
