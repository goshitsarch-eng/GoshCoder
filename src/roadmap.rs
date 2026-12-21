//! Roadmap documents: the markdown the project owner authorizes, read into
//! phases with objectives and a completion status.
//!
//! Level-2 and level-3 headings (or level-1 headings named "Phase", "Milestone"
//! or "Stage") are phases; bullets and numbered items under them are
//! objectives; `(complete)` or `[x]` markers, or every checklist item being
//! checked, mark a phase done. Headings such as "Notes" or "Progress" are not
//! phases. A heading-free checklist makes one phase per top-level item.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_ROADMAP_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RoadmapPhaseStatus {
    #[default]
    AuthorizedPending,
    InProgress,
    Completed,
    Deferred,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AuthorizedRoadmapPhase {
    pub phase_id: String,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_document: Option<String>,
    pub status: RoadmapPhaseStatus,
    pub objectives: Vec<String>,
}

/// What a roadmap document parsed into.
#[derive(Clone, Debug, Default)]
pub struct ParsedRoadmapStructure {
    pub structural_keys: Vec<String>,
    pub structural_fingerprint: String,
    pub canonical_content_sha256: String,
    pub phases: Vec<AuthorizedRoadmapPhase>,
}

/// A stable slug for a phase heading.
pub fn slugify_phase_id(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 64 {
            break;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "phase".to_owned()
    } else {
        out
    }
}

fn normalize_structural_text_case_preserving(raw: &str) -> String {
    let mut s = raw.trim().to_owned();
    for prefix in ["[ ]", "[x]", "[X]", "[-]"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start().to_owned();
            break;
        }
    }
    for badge in [
        "✅",
        "✔",
        "☑",
        "⏳",
        "🔄",
        "[DONE]",
        "[COMPLETED]",
        "[WIP]",
        "[IN PROGRESS]",
    ] {
        s = s.replace(badge, " ");
    }
    loop {
        let lower = s.trim_end().to_ascii_lowercase();
        let trimmed = s.trim_end();
        let stripped = [
            "(done)",
            "(complete)",
            "(completed)",
            "(in progress)",
            "(in-progress)",
            "(verified)",
            "(wip)",
            "(passed)",
            "— done",
            "- done",
            "— completed",
            "- completed",
            "— verified",
            "- verified",
            "— in progress",
            "- in progress",
        ]
        .iter()
        .find_map(|suffix| {
            lower.ends_with(suffix).then(|| {
                trimmed[..trimmed.len() - suffix.len()]
                    .trim_end()
                    .to_owned()
            })
        });
        match stripped {
            Some(next) if next.len() < s.len() => s = next,
            _ => break,
        }
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_structural_text(raw: &str) -> String {
    normalize_structural_text_case_preserving(raw).to_ascii_lowercase()
}

fn is_allowed_status_metadata_value(value: &str) -> bool {
    let norm = value.trim().to_ascii_lowercase();
    if norm.is_empty() || norm.len() > 64 {
        return false;
    }
    let words: Vec<&str> = norm
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '/' && c != '%')
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() || words.len() > 8 {
        return false;
    }
    words.iter().all(|w| {
        matches!(
            *w,
            "pending"
                | "todo"
                | "open"
                | "planned"
                | "authorized"
                | "active"
                | "in"
                | "progress"
                | "in-progress"
                | "wip"
                | "done"
                | "complete"
                | "completed"
                | "verified"
                | "passed"
                | "blocked"
                | "paused"
                | "deferred"
                | "iteration"
                | "phase"
                | "of"
                | "clean"
        ) || w
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, '/' | '%' | '-' | '.'))
    })
}

/// One line with progress markers removed, structure kept.
fn canonicalize_line(raw_line: &str, in_code_fence: bool) -> String {
    let trimmed_end = raw_line.trim_end();
    if in_code_fence || trimmed_end.trim().is_empty() {
        return trimmed_end.to_owned();
    }
    let indent_len = trimmed_end.len() - trimmed_end.trim_start().len();
    let indent = &trimmed_end[..indent_len];
    let body = &trimmed_end[indent_len..];
    let hash_count = body.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hash_count)
        && body
            .as_bytes()
            .get(hash_count)
            .is_some_and(|b| b.is_ascii_whitespace())
    {
        let title_raw = body[hash_count..].trim().trim_end_matches('#').trim();
        let norm_title = normalize_structural_text_case_preserving(title_raw);
        return format!("{indent}{} {norm_title}", "#".repeat(hash_count));
    }
    let bullet_split: Option<(&str, &str)> = if let Some(rest) = body
        .strip_prefix("- ")
        .or_else(|| body.strip_prefix("* "))
        .or_else(|| body.strip_prefix("+ "))
    {
        Some(("-", rest.trim()))
    } else {
        let digits = body.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0
            && matches!(body.as_bytes().get(digits), Some(b'.' | b')'))
            && body
                .as_bytes()
                .get(digits + 1)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            Some((&body[..=digits], body[digits + 1..].trim()))
        } else {
            None
        }
    };
    if let Some((marker, item_body)) = bullet_split {
        let norm_item = normalize_structural_text_case_preserving(item_body);
        return format!("{indent}{marker} {norm_item}");
    }
    if let Some((label, value)) = body.split_once(':') {
        let label_norm = label.trim().trim_matches('*').trim().to_ascii_lowercase();
        if matches!(label_norm.as_str(), "status" | "progress" | "phase status")
            && is_allowed_status_metadata_value(value)
        {
            return format!("{indent}{label_norm}: <status>");
        }
    }
    format!(
        "{indent}{}",
        body.split_whitespace().collect::<Vec<_>>().join(" ")
    )
}

/// The document with progress markers removed, so a roadmap that only
/// recorded progress has the same canonical form as the authorized one.
pub fn canonicalize_roadmap_for_progress_only(content: &str) -> String {
    let mut out = Vec::new();
    let mut in_code_fence = false;
    for raw_line in content.replace("\r\n", "\n").split('\n') {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            out.push(trimmed.to_owned());
            in_code_fence = !in_code_fence;
            continue;
        }
        let canon = canonicalize_line(raw_line, in_code_fence);
        if !canon.trim().is_empty() || in_code_fence {
            out.push(canon);
        }
    }
    out.join("\n")
}

/// Parses headings and checklist items into phases.
pub fn parse_roadmap_markdown(content: &str, source_doc: Option<&str>) -> ParsedRoadmapStructure {
    let mut keys = BTreeSet::new();
    let mut phases: Vec<AuthorizedRoadmapPhase> = Vec::new();
    // Ticked and open items per phase.
    let mut checkboxes: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();
    let mut in_code_fence = false;
    let mut seen_any_heading = false;
    let mut in_non_phase_notes = false;
    let mut non_phase_notes_level = 0usize;
    let mut used_ids = BTreeSet::new();

    for raw_line in content.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_code_fence = !in_code_fence;
            continue;
        }
        if in_code_fence || trimmed.is_empty() {
            continue;
        }
        let hash_count = trimmed.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hash_count)
            && trimmed
                .as_bytes()
                .get(hash_count)
                .is_some_and(|b| b.is_ascii_whitespace())
        {
            let title_raw = trimmed[hash_count..].trim().trim_end_matches('#').trim();
            let norm = normalize_structural_text(title_raw);
            if norm.is_empty() {
                continue;
            }
            seen_any_heading = true;
            keys.insert(format!("h:{hash_count}:{norm}"));
            let is_meta = matches!(
                norm.as_str(),
                "notes"
                    | "progress"
                    | "status"
                    | "changelog"
                    | "history"
                    | "log"
                    | "progress log"
                    | "current status"
                    | "exclusions"
                    | "constraints"
                    | "non-goals"
            );
            if is_meta {
                in_non_phase_notes = true;
                non_phase_notes_level = hash_count;
                continue;
            }
            if in_non_phase_notes && hash_count <= non_phase_notes_level {
                in_non_phase_notes = false;
            }
            if in_non_phase_notes {
                continue;
            }
            let is_phase_heading = hash_count == 2
                || hash_count == 3
                || norm.starts_with("phase ")
                || norm.starts_with("milestone ")
                || norm.starts_with("stage ");
            if is_phase_heading {
                let mut pid = slugify_phase_id(&norm);
                let base = pid.clone();
                let mut suffix = 2u32;
                while !used_ids.insert(pid.clone()) {
                    pid = format!("{base}-{suffix}");
                    suffix += 1;
                }
                let lower_raw = title_raw.to_ascii_lowercase();
                let status = if lower_raw.contains("(done)")
                    || lower_raw.contains("(complete)")
                    || lower_raw.contains("(completed)")
                    || lower_raw.contains("(finished)")
                    || lower_raw.contains("[done]")
                    || lower_raw.contains("[complete]")
                    || lower_raw.contains("[completed]")
                    || lower_raw.contains("[finished]")
                    || lower_raw.starts_with("[x]")
                    || title_raw.contains('✅')
                {
                    RoadmapPhaseStatus::Completed
                } else if lower_raw.contains("(deferred)") || lower_raw.contains("[deferred]") {
                    RoadmapPhaseStatus::Deferred
                } else {
                    RoadmapPhaseStatus::AuthorizedPending
                };
                phases.push(AuthorizedRoadmapPhase {
                    phase_id: pid,
                    title: title_raw.to_owned(),
                    source_document: source_doc.map(ToOwned::to_owned),
                    status,
                    objectives: Vec::new(),
                });
            }
            continue;
        }
        let indent_len = raw_line.len() - raw_line.trim_start().len();
        let item_body = if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            Some(rest.trim())
        } else {
            let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digits > 0
                && matches!(trimmed.as_bytes().get(digits), Some(b'.' | b')'))
                && trimmed
                    .as_bytes()
                    .get(digits + 1)
                    .is_some_and(|b| b.is_ascii_whitespace())
            {
                Some(trimmed[digits + 1..].trim())
            } else {
                None
            }
        };
        if let Some(body) = item_body {
            let norm = normalize_structural_text(body);
            if norm.is_empty() {
                continue;
            }
            let parent_key = phases
                .last()
                .map(|p| p.phase_id.as_str())
                .unwrap_or("_root");
            keys.insert(format!("i:{parent_key}:{norm}"));
            if in_non_phase_notes {
                continue;
            }
            let synthesize_per_item = !seen_any_heading && indent_len == 0;
            if !synthesize_per_item && let Some(current) = phases.last_mut() {
                // Counted before the list is cut short: the items that do not
                // fit may be the ones still to do.
                let boxes = checkboxes.entry(current.phase_id.clone()).or_default();
                if body.starts_with("[x]") || body.starts_with("[X]") {
                    boxes.0 += 1;
                } else if body.starts_with("[ ]") {
                    boxes.1 += 1;
                }
                if current.objectives.len() < 32 {
                    current.objectives.push(body.to_owned());
                }
            } else {
                let mut pid = slugify_phase_id(&norm);
                let base = pid.clone();
                let mut suffix = 2u32;
                while !used_ids.insert(pid.clone()) {
                    pid = format!("{base}-{suffix}");
                    suffix += 1;
                }
                let done = body.starts_with("[x]") || body.starts_with("[X]");
                phases.push(AuthorizedRoadmapPhase {
                    phase_id: pid,
                    title: body
                        .trim_start_matches("[ ]")
                        .trim_start_matches("[x]")
                        .trim_start_matches("[X]")
                        .trim()
                        .to_owned(),
                    source_document: source_doc.map(ToOwned::to_owned),
                    status: if done {
                        RoadmapPhaseStatus::Completed
                    } else {
                        RoadmapPhaseStatus::AuthorizedPending
                    },
                    objectives: vec![body.to_owned()],
                });
            }
        }
    }
    for phase in &mut phases {
        if phase.status == RoadmapPhaseStatus::AuthorizedPending
            && checkboxes
                .get(&phase.phase_id)
                .is_some_and(|(checked, unchecked)| *checked > 0 && *unchecked == 0)
        {
            phase.status = RoadmapPhaseStatus::Completed;
        }
    }
    let structural_keys: Vec<String> = keys.into_iter().collect();
    let mut hasher = Sha256::new();
    hasher.update(b"goshcoder-roadmap-struct-v2\0");
    for key in &structural_keys {
        hasher.update(key.as_bytes());
        hasher.update([0]);
    }
    let structural_fingerprint = hex_digest(&hasher.finalize());
    let canonical = canonicalize_roadmap_for_progress_only(content);
    let mut canonical_hasher = Sha256::new();
    canonical_hasher.update(b"goshcoder-roadmap-canon-v1\0");
    canonical_hasher.update(canonical.as_bytes());
    ParsedRoadmapStructure {
        structural_keys,
        structural_fingerprint,
        canonical_content_sha256: hex_digest(&canonical_hasher.finalize()),
        phases,
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headings_become_phases_with_objectives_and_statuses() {
        let parsed = parse_roadmap_markdown(
            "# Roadmap\n\n## Phase 1: Parser (complete)\n- [x] tokens\n\n## Phase 2: Evaluator\n- [ ] arithmetic\n- [ ] variables\n\n## Notes\n- not a phase\n\n## Phase 3\n- [x] a\n- [x] b\n",
            Some("ROADMAP.md"),
        );
        assert_eq!(parsed.phases.len(), 3);
        assert_eq!(parsed.phases[0].status, RoadmapPhaseStatus::Completed);
        assert_eq!(
            parsed.phases[1].status,
            RoadmapPhaseStatus::AuthorizedPending
        );
        assert_eq!(parsed.phases[1].objectives.len(), 2);
        assert_eq!(
            parsed.phases[2].status,
            RoadmapPhaseStatus::Completed,
            "all items checked"
        );
        assert_eq!(
            parsed.phases[0].source_document.as_deref(),
            Some("ROADMAP.md")
        );
    }

    #[test]
    fn heading_free_checklist_makes_one_phase_per_item() {
        let parsed = parse_roadmap_markdown("- [x] first\n- [ ] second\n  - sub\n", None);
        assert_eq!(parsed.phases.len(), 2);
        assert_eq!(parsed.phases[0].status, RoadmapPhaseStatus::Completed);
        assert_eq!(parsed.phases[1].title, "second");
        assert_eq!(parsed.phases[1].objectives.len(), 2);
    }

    #[test]
    fn progress_only_edits_keep_the_canonical_form() {
        let before = "## Phase 1\n- [ ] do it\nStatus: pending\n";
        let after = "## Phase 1 (done)\n- [x] do it\nStatus: completed\n";
        assert_eq!(
            canonicalize_roadmap_for_progress_only(before),
            canonicalize_roadmap_for_progress_only(after)
        );
        let changed = "## Phase 1\n- [ ] do something else\n";
        assert_ne!(
            canonicalize_roadmap_for_progress_only(before),
            canonicalize_roadmap_for_progress_only(changed)
        );
        assert_eq!(slugify_phase_id("Phase 1: Parser!"), "phase-1-parser");
    }
}
