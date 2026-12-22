//! Overlapping changes on one segment (dynamic-orchestration task 22,
//! §3.6 pt 2 — REQ-05/08; AC-05): what happens when two requirements
//! land on the same lines of one file.
//!
//! The version check (task 17) only sees data — a file moved since a
//! conversation read it. This slice reads that move against what the
//! refused write meant to change, and tells three cases apart:
//!
//! - **stale content** — a whole-file write built on an older version.
//!   Refused with the diff; recorded only when it would undo the lines
//!   another side changed.
//! - **different segments** — the other side changed lines this write
//!   does not touch. Refused with the diff, nothing recorded: the re-read
//!   and the redo the refusal asks for land.
//! - **overlapping** — the write would rewrite or bring back the lines
//!   the other side changed. The refusal returns the diff and names the
//!   conflict; both sides, the target, the three versions, and the
//!   evidence are recorded. The executor then chooses: a change that
//!   leaves the other side's lines alone lands after its re-read; the
//!   same change again — the requirements really are mutually exclusive
//!   — is FROZEN. Nothing waits inside the write guard: the task parks on
//!   the conflict with its slots and every permit given back, and only
//!   the user's ruling moves it. A re-read never clears it.
//!
//! A ruling is checked against the latest version before it is applied.
//! "Take mine" on a file that moved since the conflict was recorded is
//! void: nothing is written, the record is refreshed to the current
//! content, and the user rules again on what is actually there. A ruling
//! applies once — a replay of the same request reports the first
//! outcome, and any other answer for a decided conflict is refused. A
//! stop retires the stopped side's conflicts, so no late ruling reuses a
//! decision its task no longer stands behind. "Keep theirs" holds for
//! the rest of the run that was refused: that run cannot write the
//! disputed lines again; a later run starts from a fresh read.
//!
//! The hook for the main agent's review (phase 4 — "主 Agent 先判断可否
//! 兼容") is [`RootConflicts::undecided`]: every undecided conflict of a
//! root with both sides on record is what a reviewer reads before the
//! user is asked. Until that slice lands, the executor's own compatible
//! redo is the only plan that settles a conflict without the user.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use holt_core::agent::harness::tools::edit_diff::{
    detect_line_ending, diff_lines, normalize_to_lf, restore_line_endings,
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use super::evidence::{EvidenceSource, EvidenceStore, OpEvidence, keep_file};
use super::store::collection_dir;
use super::writes::{ContentVersion, WriteCoordinator, Writer, disk_version, hash};
use crate::store::write_atomic;

/// The largest file (in lines) the slice reads line by line. The line
/// diff behind it is quadratic; a bigger file gets the plain stale
/// refusal and records no conflict.
const LINE_LIMIT: usize = 2000;
/// How much of a demand or a change a record's short text keeps.
const EXCERPT_LIMIT: usize = 240;
/// How many decided records a ledger keeps beside its undecided ones.
const DECIDED_KEEP: usize = 64;
/// How long a ruling waits for the workspace's permits.
const RULING_WAIT: Duration = Duration::from_secs(10);
/// How long a ruling waits for a frozen write to land once it wakes.
const LANDING_WAIT: Duration = Duration::from_secs(30);

/// A half-open range of lines in one version of a file (0-based).
/// `start == end` is a gap: an insertion point, or where a block was
/// deleted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Lines {
    pub(crate) start: usize,
    pub(crate) end: usize,
}

impl Lines {
    pub(crate) fn gap(at: usize) -> Self {
        Self { start: at, end: at }
    }

    pub(crate) fn is_gap(self) -> bool {
        self.start == self.end
    }

    fn len(self) -> usize {
        self.end.saturating_sub(self.start)
    }

    /// The smallest range holding both.
    fn hull(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    /// The span as a person reads it: 1-based, and a gap is the point
    /// after a line.
    pub(crate) fn display(self) -> String {
        if self.is_gap() {
            return if self.start == 0 {
                "the top of the file".to_owned()
            } else {
                format!("after line {}", self.start)
            };
        }
        match self.len() {
            1 => format!("line {}", self.start + 1),
            count => format!("lines {}–{}", self.start + 1, self.start + count),
        }
    }
}

/// Whether two line ranges touch the same lines: two ranges share a line,
/// a gap lies strictly inside a range, or two gaps sit at one point.
/// Ranges that only touch at an edge do not meet — a change next to
/// another change is a different segment.
fn meets(a: Lines, b: Lines) -> bool {
    match (a.is_gap(), b.is_gap()) {
        (true, true) => a.start == b.start,
        (true, false) => b.start < a.start && a.start < b.end,
        (false, true) => a.start < b.start && b.start < a.end,
        (false, false) => a.start < b.end && b.start < a.end,
    }
}

/// The lines of `text`, each with its ending; an empty text has none.
fn lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

/// The line the byte at `at` starts in.
fn line_index(text: &str, at: usize) -> usize {
    text[..at].bytes().filter(|byte| *byte == b'\n').count()
}

/// The lines a text match covers: from the line it starts in to the line
/// it ends in. The first occurrence; `None` for an empty or absent text.
fn line_range(text: &str, needle: &str) -> Option<Lines> {
    let at = text.find(needle).filter(|_| !needle.is_empty())?;
    let end = at + needle.len();
    let last = line_index(text, end);
    let end = if text[..end].ends_with('\n') {
        last
    } else {
        last + 1
    };
    Some(Lines {
        start: line_index(text, at),
        end,
    })
}

/// One changed block between two versions: the lines it replaced in the
/// base and the lines it left in the other version.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub(crate) base: Lines,
    pub(crate) other: Lines,
}

/// Every changed block between `base` and `other`, in order. A line diff
/// puts two changed lines in a row into one block; where both sides of a
/// block hold lines, the lines that differ only in detail are paired up
/// first, so a block that rewrites two unrelated lines reads as two.
/// `None` for a file past [`LINE_LIMIT`] — too large to read line by line
/// here.
pub(crate) fn changes(base: &str, other: &str) -> Option<Vec<Change>> {
    let (base_lines, other_lines) = (lines(base), lines(other));
    if base_lines.len() > LINE_LIMIT || other_lines.len() > LINE_LIMIT {
        return None;
    }
    let mut blocks: Vec<Change> = Vec::new();
    let (mut at_base, mut at_other, mut open) = (0, 0, false);
    for part in diff_lines(base, other) {
        if !part.added && !part.removed {
            at_base += part.count;
            at_other += part.count;
            open = false;
            continue;
        }
        if !open {
            blocks.push(Change {
                base: Lines::gap(at_base),
                other: Lines::gap(at_other),
            });
            open = true;
        }
        let change = blocks.last_mut().expect("a change was just pushed");
        if part.removed {
            at_base += part.count;
            change.base.end = at_base;
        }
        if part.added {
            at_other += part.count;
            change.other.end = at_other;
        }
    }
    let mut budget = REFINE_BLOCKS;
    let mut out = Vec::with_capacity(blocks.len());
    for block in blocks {
        let worth = budget > 0
            && !block.base.is_gap()
            && !block.other.is_gap()
            && block.base.len() + block.other.len() > 2
            && block.base.len() * block.other.len() <= REFINE_CELLS;
        if worth {
            budget -= 1;
            out.extend(refine(&base_lines, &other_lines, block));
        } else {
            out.push(block);
        }
    }
    Some(out)
}

/// How many blocks one diff pairs up line by line, and the largest block
/// (in line pairs) it does — the pairing is quadratic in both.
const REFINE_BLOCKS: usize = 64;
const REFINE_CELLS: usize = 100;

/// Split one changed block: each base line pairs with the other side's
/// line it is closest to — in order, taking the pairing that scores best
/// overall — and a pair reads as that one line modified. Lines left
/// without a pair form the replacement block around them.
fn refine(base_lines: &[&str], other_lines: &[&str], block: Change) -> Vec<Change> {
    let (n, m) = (block.base.len(), block.other.len());
    let row = |index: usize| base_lines[block.base.start + index];
    let column = |index: usize| other_lines[block.other.start + index];
    // `score[i][j]`: the best total similarity aligning the first `i`
    // base lines with the first `j` other lines.
    let mut score = vec![vec![0.0_f64; m + 1]; n + 1];
    let mut pair = vec![vec![0.0_f64; m]; n];
    for i in 0..n {
        for j in 0..m {
            pair[i][j] = similarity(row(i), column(j));
            // Only a pair alike enough is a modification; anything else
            // is a removed line and an added one.
            let paired = if pair[i][j] >= SIMILAR {
                score[i][j] + pair[i][j]
            } else {
                f64::NEG_INFINITY
            };
            score[i + 1][j + 1] = score[i][j + 1].max(score[i + 1][j]).max(paired);
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        if score[i][j] == score[i - 1][j] {
            i -= 1;
        } else if score[i][j] == score[i][j - 1] {
            j -= 1;
        } else {
            pairs.push((i - 1, j - 1));
            i -= 1;
            j -= 1;
        }
    }
    pairs.reverse();
    if pairs.is_empty() {
        return vec![block];
    }
    let mut out = Vec::new();
    let (mut at_base, mut at_other) = (0, 0);
    for (i, j) in pairs {
        if i > at_base || j > at_other {
            out.push(Change {
                base: Lines {
                    start: block.base.start + at_base,
                    end: block.base.start + i,
                },
                other: Lines {
                    start: block.other.start + at_other,
                    end: block.other.start + j,
                },
            });
        }
        out.push(Change {
            base: Lines {
                start: block.base.start + i,
                end: block.base.start + i + 1,
            },
            other: Lines {
                start: block.other.start + j,
                end: block.other.start + j + 1,
            },
        });
        at_base = i + 1;
        at_other = j + 1;
    }
    if at_base < n || at_other < m {
        out.push(Change {
            base: Lines {
                start: block.base.start + at_base,
                end: block.base.end,
            },
            other: Lines {
                start: block.other.start + at_other,
                end: block.other.end,
            },
        });
    }
    out
}

/// How alike two lines must be to read as one modified line.
const SIMILAR: f64 = 0.5;
/// The longest line compared character by character; a longer one is
/// compared by its head alone.
const COMPARED: usize = 160;

/// How alike two lines are, 0 to 1: 1 less the share of characters that
/// differ.
fn similarity(a: &str, b: &str) -> f64 {
    let (a, b) = (a.trim_end(), b.trim_end());
    if a == b {
        return 1.0;
    }
    let (short, long) = if a.chars().count() <= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    };
    let width = short.chars().count();
    if width == 0 {
        return 0.0;
    }
    if long.chars().count() > COMPARED {
        return if short.chars().take(40).eq(long.chars().take(40)) {
            SIMILAR
        } else {
            0.0
        };
    }
    let short: Vec<char> = short.chars().collect();
    let long: Vec<char> = long.chars().collect();
    // One row of the edit-distance table at a time.
    let mut row: Vec<usize> = (0..=long.len()).collect();
    for (i, left) in short.iter().enumerate() {
        let mut next = vec![i + 1];
        for (j, right) in long.iter().enumerate() {
            next.push(
                (row[j] + usize::from(left != right))
                    .min(row[j + 1] + 1)
                    .min(next[j] + 1),
            );
        }
        row = next;
    }
    1.0 - row[long.len()] as f64 / long.len().max(1) as f64
}

/// What one known-path write means to change, read off the call's
/// arguments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum Intent {
    /// `edit`: targeted replacements, each matched against the content
    /// the writer read.
    Replace { edits: Vec<Edit> },
    /// `write`: the whole file.
    Whole { content: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Edit {
    pub(crate) from: String,
    pub(crate) to: String,
}

impl Intent {
    /// The intent of a `write` or `edit` call; `None` for any other kind
    /// of call, or one that carries no text to change.
    pub(crate) fn of_call(kind: &str, params: &serde_json::Value) -> Option<Self> {
        let text = |key: &str| {
            params
                .get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        match kind {
            "write" => Some(Self::Whole {
                content: text("content")?,
            }),
            "edit" => {
                let mut edits = Vec::new();
                if let Some(list) = params.get("edits").and_then(serde_json::Value::as_array) {
                    for edit in list {
                        edits.push(Edit {
                            from: edit.get("oldText")?.as_str()?.to_owned(),
                            to: edit.get("newText")?.as_str()?.to_owned(),
                        });
                    }
                }
                if let (Some(from), Some(to)) = (text("oldText"), text("newText")) {
                    edits.push(Edit { from, to });
                }
                (!edits.is_empty()).then_some(Self::Replace { edits })
            }
            _ => None,
        }
    }

    /// The intent with its texts read the way the edit tool reads a file:
    /// line endings normalized.
    fn normalized(&self) -> Self {
        match self {
            Self::Replace { edits } => Self::Replace {
                edits: edits
                    .iter()
                    .map(|edit| Edit {
                        from: normalize_to_lf(&edit.from),
                        to: normalize_to_lf(&edit.to),
                    })
                    .collect(),
            },
            whole @ Self::Whole { .. } => whole.clone(),
        }
    }

    /// Where this intent would change `disk` (both normalized): the lines
    /// it replaces, and the points it inserts at — not the whole text it
    /// matches, so an edit that only inserts after a line touches the
    /// point after that line and not the line. A replacement whose text
    /// is no longer there changes nothing (the tool itself fails).
    /// `None` for a file past [`LINE_LIMIT`].
    fn effect(&self, disk: &str) -> Option<Vec<Lines>> {
        match self {
            Self::Replace { edits } => {
                let mut effect = Vec::new();
                for edit in edits {
                    let (from, to) = (normalize_to_lf(&edit.from), normalize_to_lf(&edit.to));
                    let Some(at) = disk.find(&from).filter(|_| !from.is_empty()) else {
                        continue;
                    };
                    let first = line_index(disk, at);
                    for change in changes(&from, &to)? {
                        effect.push(Lines {
                            start: first + change.base.start,
                            end: first + change.base.end,
                        });
                    }
                }
                Some(effect)
            }
            Self::Whole { content } => Some(
                changes(disk, content)?
                    .into_iter()
                    .map(|change| change.base)
                    .collect(),
            ),
        }
    }
}

/// What a stale version check says about a write with an intent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Classification {
    /// The change lies outside what this write touches: a re-read and a
    /// redo land.
    Apart,
    /// This write would rewrite or bring back the lines another side
    /// changed. `region` is those lines in the disk's version.
    Overlapping { region: Lines },
}

/// Read the other side's change (`read` → `disk`) against what `intent`
/// means to change. `None` when the file cannot be read line by line, or
/// a replacement's text is in neither version — the plain stale refusal
/// answers those.
pub(crate) fn classify(read: &str, disk: &str, intent: &Intent) -> Option<Classification> {
    let (read, disk, intent) = (
        normalize_to_lf(read),
        normalize_to_lf(disk),
        intent.normalized(),
    );
    let theirs = changes(&read, &disk)?;
    let mut overlap: Option<Lines> = None;
    let mut note = |region: Lines| {
        overlap = Some(overlap.map_or(region, |so_far| so_far.hull(region)));
    };
    match &intent {
        Intent::Replace { edits } => {
            for edit in edits {
                // Where the text sat in the version the writer read. A
                // text that was never there is nothing this slice can
                // locate.
                let target = line_range(&read, &edit.from)?;
                // Still on disk: the tool would change exactly where it
                // sits now. Gone: the other side's change removed or
                // rewrote the lines it sat on.
                let region = |change: &Change| {
                    if line_range(&disk, &edit.from).is_some() {
                        change.other
                    } else {
                        change.base
                    }
                };
                for change in &theirs {
                    if meets(target, region(change)) {
                        note(change.other);
                    }
                }
            }
        }
        Intent::Whole { content } => {
            // What the write would change on disk, against what the other
            // side changed there.
            for mine in changes(&disk, content)? {
                for change in &theirs {
                    if meets(mine.base, change.other) {
                        note(change.other);
                    }
                }
            }
        }
    }
    Some(overlap.map_or(Classification::Apart, |region| {
        Classification::Overlapping { region }
    }))
}

/// The content an intent produces from `read` — what the write would have
/// written had the file not moved. `None` when a replacement's text is
/// not in `read`.
fn intended(read: &str, intent: &Intent) -> Option<String> {
    match intent.normalized() {
        Intent::Whole { content } => Some(content),
        Intent::Replace { edits } => {
            let mut text = normalize_to_lf(read);
            for edit in edits {
                let at = text.find(&edit.from)?;
                text.replace_range(at..at + edit.from.len(), &edit.to);
            }
            Some(restore_line_endings(&text, detect_line_ending(read)))
        }
    }
}

/// The content a "take mine" ruling writes when nothing is frozen to
/// land it: the intent's content, with every change of the other side
/// outside the dispute kept. Where the two meet, the intent wins. All
/// three normalized; `None` for a file past [`LINE_LIMIT`].
pub(crate) fn merge_mine(base: &str, mine: &str, theirs: &str) -> Option<String> {
    let base_lines = lines(base);
    let mine_changes = changes(base, mine)?;
    let their_changes = changes(base, theirs)?;
    // Two insertions at one point are both kept: neither undoes the
    // other. Everything else that meets this side's change gives way.
    let superseded = |their: &Change| {
        !their.base.is_gap() && mine_changes.iter().any(|mine| meets(mine.base, their.base))
    };
    let replaced = |changes: &[Change], skip: &dyn Fn(&Change) -> bool, line: usize| {
        changes.iter().any(|change| {
            !skip(change)
                && !change.base.is_gap()
                && change.base.start <= line
                && line < change.base.end
        })
    };
    let block = |text: &str, range: Lines| -> String {
        let lines = lines(text);
        if range.is_gap() || range.end > lines.len() {
            String::new()
        } else {
            lines[range.start..range.end].concat()
        }
    };
    let mut out = String::new();
    for at in 0..=base_lines.len() {
        // What sits before base line `at`, in the order the lines had:
        // the other side's insertion, this side's replacement, the other
        // side's replacement of the line that follows.
        for change in &their_changes {
            if !superseded(change) && change.base.is_gap() && change.base.start == at {
                out.push_str(&block(theirs, change.other));
            }
        }
        for change in &mine_changes {
            if !change.other.is_gap() && change.base.start == at {
                out.push_str(&block(mine, change.other));
            }
        }
        for change in &their_changes {
            if !superseded(change)
                && !change.base.is_gap()
                && !change.other.is_gap()
                && change.base.start == at
            {
                out.push_str(&block(theirs, change.other));
            }
        }
        if at < base_lines.len()
            && !replaced(&mine_changes, &|_| false, at)
            && !replaced(&their_changes, &superseded, at)
        {
            out.push_str(base_lines[at]);
        }
    }
    Some(out)
}

/// Where a line range of `from` sits in `to` once the file moved on
/// (both normalized): lines the move kept shift by what came before
/// them, a replaced block maps onto its replacement, a deleted block
/// becomes the gap it left. `None` for a file past [`LINE_LIMIT`].
pub(crate) fn carry(region: Lines, from: &str, to: &str) -> Option<Lines> {
    let changes = changes(from, to)?;
    let boundary = |at: usize, include_gap: bool| -> usize {
        let mut delta: isize = 0;
        for change in &changes {
            if change.base.end < at
                || (change.base.end == at && (!change.base.is_gap() || include_gap))
            {
                delta += change.other.len() as isize - change.base.len() as isize;
            } else if change.base.start < at && at < change.base.end {
                return change.other.start + (at - change.base.start).min(change.other.len());
            }
        }
        (at as isize + delta) as usize
    };
    // A gap at `start` lies before the range, a gap at `end` after it.
    let (start, end) = (boundary(region.start, true), boundary(region.end, false));
    Some(if start <= end {
        Lines { start, end }
    } else {
        Lines {
            start: end,
            end: start,
        }
    })
}

/// A record's short text, bounded.
fn bounded(text: &str) -> String {
    if text.chars().count() <= EXCERPT_LIMIT {
        return text.to_owned();
    }
    let mut kept: String = text.chars().take(EXCERPT_LIMIT).collect();
    kept.push('…');
    kept
}

/// A text as one short line: what a demand quotes, with a line ending
/// shown as `⏎`.
fn excerpt(text: &str) -> String {
    bounded(&text.replace('\n', "⏎"))
}

/// What an intent means to change, in the few words a refusal and a card
/// carry.
fn demand(intent: &Intent) -> String {
    match intent {
        Intent::Whole { .. } => "rewrite the whole file".to_owned(),
        Intent::Replace { edits } => excerpt(
            &edits
                .iter()
                .map(|edit| {
                    format!(
                        "replace \"{}\" with \"{}\"",
                        excerpt(&edit.from),
                        excerpt(&edit.to)
                    )
                })
                .collect::<Vec<_>>()
                .join("; "),
        ),
    }
}

/// The other side's change on a region, as the lines it removed and the
/// lines it left — the evidence a card shows next to the demand.
pub(crate) fn their_change(read: &str, disk: &str, region: Lines) -> String {
    line_diff_excerpt(read, disk, Some(region))
        .unwrap_or_else(|| format!("changed {}", region.display()))
}

/// Bounded `-` / `+` line diff between `base` and `other`, optionally
/// narrowed to changes intersecting `filter` on `other`.
fn line_diff_excerpt(base: &str, other: &str, filter: Option<Lines>) -> Option<String> {
    let (base, other) = (normalize_to_lf(base), normalize_to_lf(other));
    let text: Vec<String> = changes(&base, &other)?
        .into_iter()
        .filter(|change| filter.is_none_or(|region| meets(change.other, region)))
        .flat_map(|change| {
            let shown = |text: &str, range: Lines, marker: char| {
                lines(text)
                    .get(range.start..range.end)
                    .unwrap_or_default()
                    .iter()
                    .map(move |line| format!("{marker} {}", line.trim_end_matches('\n')))
                    .collect::<Vec<_>>()
            };
            [
                shown(&base, change.base, '-'),
                shown(&other, change.other, '+'),
            ]
        })
        .flatten()
        .collect();
    (!text.is_empty()).then(|| bounded(&text.join("\n")))
}

/// One undecided conflict enriched with wait state and readable diffs so
/// the main agent (or reviewer) can judge requirement compatibility.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ConflictDetail {
    pub(crate) conflict: Conflict,
    pub(crate) waiting: bool,
    pub(crate) disk_diff: Option<String>,
    pub(crate) refused_diff: Option<String>,
}

/// One side of a conflict.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Side {
    pub(crate) writer: Writer,
    /// The run or Turn that made the call.
    pub(crate) run_id: Option<String>,
    /// What the side meant to change, in a few words.
    pub(crate) change: String,
}

/// The user's decision on a conflict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Ruling {
    /// The change on disk stays; the refused change is not made.
    KeepTheirs,
    /// The refused change is made — onto the current content.
    TakeMine,
}

impl Ruling {
    fn describe(self) -> &'static str {
        match self {
            Self::KeepTheirs => "keep the other side's change",
            Self::TakeMine => "apply the refused change",
        }
    }
}

/// Where a conflict stands.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum State {
    /// Recorded and undecided.
    Open,
    /// The user decided.
    Ruled {
        ruling: Ruling,
        at: i64,
        /// The request the ruling rode — what a replay is recognized by.
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        note: Option<String>,
        /// Whether "take mine" was written; "keep theirs" never writes.
        applied: bool,
    },
    /// The side whose write was refused stopped before a ruling.
    Retired { at: i64 },
}

impl State {
    fn is_decided(&self) -> bool {
        !matches!(self, Self::Open)
    }
}

/// Whether a writer is the task `task_id`.
fn is_task(writer: &Writer, task_id: &str) -> bool {
    matches!(writer, Writer::Task { task_id: mine, .. } if mine == task_id)
}

/// One overlapping change: the refused side, the side on disk, the
/// target, the three versions, and where it stands. The contents are
/// evidence objects, named by their digests.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Conflict {
    pub(crate) id: String,
    pub(crate) path: PathBuf,
    /// The refused side's own working directory — the workspace root its
    /// guard wrote under, and the one its ruling writes under.
    pub(crate) root: PathBuf,
    /// The disputed lines, in the lines of `disk`.
    pub(crate) region: Lines,
    pub(crate) mine: Side,
    /// The side whose change is on disk; `None` when it cannot be
    /// attributed (a change outside the app).
    pub(crate) theirs: Option<Side>,
    /// The refused change — the last one this side made on these lines.
    pub(crate) intent: Intent,
    /// The content the change was formed on.
    pub(crate) base: ContentVersion,
    /// What the change produces from `base`.
    pub(crate) intent_content: ContentVersion,
    /// The content on disk when the conflict was recorded or last
    /// refreshed — what a ruling is checked against.
    pub(crate) disk: ContentVersion,
    pub(crate) at: i64,
    pub(crate) state: State,
}

impl Conflict {
    /// The other side, in the words a refusal uses.
    pub(crate) fn other(&self) -> String {
        self.theirs
            .as_ref()
            .map(|side| side.writer.label())
            .unwrap_or_else(|| "a change outside this app".to_owned())
    }
}

/// One write the guard is judging: who, where, and what it means to
/// change.
pub(crate) struct Attempt {
    pub(crate) writer: Writer,
    pub(crate) run_id: String,
    pub(crate) path: PathBuf,
    pub(crate) root: PathBuf,
    pub(crate) intent: Intent,
    /// The content on disk under the write's lock.
    pub(crate) disk: String,
}

impl Attempt {
    fn side(&self) -> Side {
        Side {
            writer: self.writer.clone(),
            run_id: (!self.run_id.is_empty()).then(|| self.run_id.clone()),
            change: demand(&self.intent),
        }
    }
}

/// How a parked write's wait ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Resolution {
    /// The user ruled to apply it: the write lands.
    Apply,
    /// The user ruled to keep the other side's change; the note is what
    /// they wrote.
    Keep { note: Option<String> },
    /// The side was stopped before any ruling.
    Retired,
}

/// A write parked on a conflict: counted while it lives, and the channel
/// its ruling waits on for the landing. Dropped without [`Self::finish`]
/// — a cancelled write — it reports nothing landed.
pub(crate) struct FrozenWrite {
    ledger: Arc<RootConflicts>,
    id: String,
    key: u64,
}

impl FrozenWrite {
    /// Report how the parked write ended: `true` when its change landed.
    pub(crate) fn finish(self, landed: bool) {
        self.settle(Some(landed));
    }

    fn settle(&self, landed: Option<bool>) {
        let mut frozen = self
            .ledger
            .frozen
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(parked) = frozen.get_mut(&self.id) {
            parked.retain_mut(|entry| {
                if entry.key != self.key {
                    return true;
                }
                if let (Some(landed), Some(sender)) = (landed, entry.sender.take()) {
                    let _ = sender.send(landed);
                }
                false
            });
            if parked.is_empty() {
                frozen.remove(&self.id);
            }
        }
    }
}

impl Drop for FrozenWrite {
    fn drop(&mut self) {
        self.settle(None);
    }
}

struct Parked {
    key: u64,
    sender: Option<tokio::sync::oneshot::Sender<bool>>,
    receiver: Option<tokio::sync::oneshot::Receiver<bool>>,
}

/// Keeps a conflict marked in flight across async ruling checks/writes.
struct ApplyingGuard<'a> {
    applying: &'a Mutex<HashSet<String>>,
    id: String,
}

impl Drop for ApplyingGuard<'_> {
    fn drop(&mut self) {
        self.applying
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.id);
    }
}

enum RulingClaim<'a> {
    Open(Conflict, ApplyingGuard<'a>),
    Replayed(Conflict, bool),
}

/// What a fresh write meets in the ledger.
pub(crate) enum Block {
    /// An undecided conflict on these lines: the write is frozen on it
    /// for as long as `frozen` lives.
    Frozen {
        conflict: Box<Conflict>,
        frozen: FrozenWrite,
    },
    /// A "keep theirs" ruling already turned this change down for this
    /// run — the refusal's text.
    Refused(String),
}

/// One root chat's conflicts: the durable records, the parked writes,
/// and the wake-up a parked write waits on.
pub(crate) struct RootConflicts {
    /// `<collection>/conflicts.json`; `None` for a ledger with no storage
    /// behind it — it still protects for as long as the process runs.
    path: Option<PathBuf>,
    records: Mutex<Vec<Conflict>>,
    /// The root's evidence store: every version a conflict names is an
    /// object in it.
    objects: Option<Arc<EvidenceStore>>,
    /// Versions kept only in memory — a ledger with no store, or a store
    /// that refused an object — by digest.
    memory: Mutex<HashMap<String, String>>,
    /// The writes parked per conflict.
    frozen: Mutex<HashMap<String, Vec<Parked>>>,
    /// Conflict ids whose ruling is currently in flight so concurrent
    /// rulings cannot double-apply while `apply()` runs before
    /// `State::Ruled` is committed.
    applying: Mutex<HashSet<String>>,
    /// Bumped by every change — what a parked write wakes on.
    version: watch::Sender<u64>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Document {
    conflicts: Vec<Conflict>,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// Why a ruling could not read what it needed: the file is past the size
/// this slice reads line by line.
fn too_large(conflict: &str, path: &Path) -> String {
    format!(
        "{conflict}: {} grew past the size a ruling reads, so the change was not applied; \
         continue the task to have it made again",
        path.display()
    )
}

impl RootConflicts {
    /// The root chat's ledger under its collection, with the records the
    /// last process left.
    pub(crate) fn open(data_dir: &Path, root_chat_id: &str) -> Result<Self, String> {
        let dir = collection_dir(data_dir, root_chat_id)
            .ok_or_else(|| format!("root chat id {root_chat_id} is not path-safe"))?;
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let path = dir.join("conflicts.json");
        let records = match std::fs::read(&path) {
            Ok(bytes) if bytes.is_empty() => Vec::new(),
            Ok(bytes) => match serde_json::from_slice::<Document>(&bytes) {
                Ok(document) => document.conflicts,
                // A document that no longer parses is kept beside the
                // fresh one: the bytes stay for recovery, and the ledger
                // moves on rather than refusing every later write.
                Err(error) => {
                    let aside = path.with_extension(format!("corrupt-{}", now()));
                    tracing::warn!(
                        target: "holt::orchestration",
                        %error,
                        aside = %aside.display(),
                        "a conflict ledger could not be read; starting a fresh one beside it"
                    );
                    let _ = std::fs::rename(&path, &aside);
                    Vec::new()
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.to_string()),
        };
        Ok(Self::assembled(
            Some(path),
            records,
            EvidenceStore::open(data_dir, root_chat_id)
                .ok()
                .map(Arc::new),
        ))
    }

    /// A ledger with no storage behind it — for a root whose collection
    /// cannot be opened. It protects exactly as long as the process runs
    /// and keeps nothing for a restart.
    pub(crate) fn volatile() -> Self {
        Self::assembled(None, Vec::new(), None)
    }

    fn assembled(
        path: Option<PathBuf>,
        records: Vec<Conflict>,
        objects: Option<Arc<EvidenceStore>>,
    ) -> Self {
        Self {
            path,
            records: Mutex::new(records),
            objects,
            memory: Mutex::new(HashMap::new()),
            frozen: Mutex::new(HashMap::new()),
            applying: Mutex::new(HashSet::new()),
            version: watch::channel(0).0,
        }
    }

    /// Every change to the ledger, for a parked write to wake on.
    pub(crate) fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    /// The undecided conflicts, oldest first — what a ruling addresses
    /// and what the main agent's review (phase 4) reads.
    pub(crate) fn undecided(&self) -> Vec<Conflict> {
        self.records
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .filter(|conflict| !conflict.state.is_decided())
            .cloned()
            .collect()
    }

    /// The undecided conflicts paired with readable line diffs from
    /// evidence storage and whether a write is currently waiting on each.
    pub(crate) fn undecided_details(&self) -> Vec<ConflictDetail> {
        self.undecided()
            .into_iter()
            .map(|conflict| self.describe(conflict))
            .collect()
    }

    /// Attach readable diffs and wait status to one conflict record.
    pub(crate) fn describe(&self, conflict: Conflict) -> ConflictDetail {
        let base = self.content(&conflict.base);
        let disk = self.content(&conflict.disk);
        let intent = self.content(&conflict.intent_content);
        let disk_diff = base
            .as_deref()
            .zip(disk.as_deref())
            .and_then(|(b, d)| line_diff_excerpt(b, d, Some(conflict.region)));
        let refused_diff = base
            .as_deref()
            .zip(intent.as_deref())
            .and_then(|(b, i)| line_diff_excerpt(b, i, None));
        let waiting = self.is_waiting(&conflict.id);
        ConflictDetail {
            conflict,
            waiting,
            disk_diff,
            refused_diff,
        }
    }

    /// One record, decided or not.
    pub(crate) fn get(&self, id: &str) -> Option<Conflict> {
        self.records
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .iter()
            .find(|conflict| conflict.id == id)
            .cloned()
    }

    /// Whether a write is parked on the conflict right now.
    pub(crate) fn is_waiting(&self, id: &str) -> bool {
        self.frozen
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(id)
            .is_some_and(|parked| !parked.is_empty())
    }

    fn locked_records(&self) -> std::sync::MutexGuard<'_, Vec<Conflict>> {
        self.records
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    /// Store `text` and name it by its digest — the id of its object in
    /// the evidence store. A store that refuses keeps the content in
    /// memory instead: a conflict is recorded whatever the disk does.
    fn put(&self, text: &str) -> ContentVersion {
        let bytes = text.as_bytes();
        let stored = self
            .objects
            .as_ref()
            .and_then(|store| store.put(bytes).ok());
        let hash = stored.clone().unwrap_or_else(|| hash(bytes));
        if stored.is_none() {
            self.memory
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(hash.clone(), text.to_owned());
        }
        ContentVersion::Present {
            hash,
            len: bytes.len() as u64,
        }
    }

    /// A stored content, by digest.
    fn content(&self, version: &ContentVersion) -> Option<String> {
        let ContentVersion::Present { hash, .. } = version else {
            return None;
        };
        if let Some(text) = self
            .memory
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(hash)
        {
            return Some(text.clone());
        }
        let bytes = self.objects.as_ref()?.get(hash).ok()?;
        String::from_utf8(bytes).ok()
    }

    /// Trim oldest decided records past [`DECIDED_KEEP`] in place.
    fn trim_decided(records: &mut Vec<Conflict>) {
        let excess = records
            .iter()
            .filter(|conflict| conflict.state.is_decided())
            .count()
            .saturating_sub(DECIDED_KEEP);
        let mut dropped = 0;
        records.retain(|conflict| {
            !conflict.state.is_decided() || {
                dropped += 1;
                dropped > excess
            }
        });
    }

    /// Commit `records` in place while the caller still holds
    /// `self.records`, so concurrent mutators serialize both memory and
    /// disk writes in one order and an older snapshot never overwrites a
    /// newer one. The in-memory state is what protects; a file that
    /// cannot be written is logged, never a refused change.
    fn commit_locked(&self, records: &mut Vec<Conflict>) {
        Self::trim_decided(records);
        if let Some(path) = &self.path {
            let bytes = serde_json::to_vec_pretty(&Document {
                conflicts: records.clone(),
            })
            .unwrap_or_else(|error| {
                tracing::error!(
                    target: "holt::orchestration",
                    %error,
                    "a conflict ledger failed to serialize"
                );
                Vec::new()
            });
            if let Err(error) = write_atomic(path, &bytes) {
                tracing::warn!(
                    target: "holt::orchestration",
                    %error,
                    path = %path.display(),
                    "a conflict record could not be written; it holds for this session only"
                );
            }
        }
        self.version.send_modify(|version| *version += 1);
    }

    /// The disputed lines of `conflict` in the version `disk` holds
    /// (whose text is `text`), carried over the moves in between when the
    /// file moved on. `None` when that cannot be read: too large, or a
    /// version that was not kept.
    fn region_now(&self, conflict: &Conflict, disk: &ContentVersion, text: &str) -> Option<Lines> {
        if &conflict.disk == disk {
            return Some(conflict.region);
        }
        let before = normalize_to_lf(&self.content(&conflict.disk)?);
        carry(conflict.region, &before, &normalize_to_lf(text))
    }

    /// Whether a write's effect on these lines falls inside the conflict.
    fn touches(
        &self,
        conflict: &Conflict,
        effect: &[Lines],
        disk: &ContentVersion,
        text: &str,
    ) -> bool {
        // A record whose lines cannot be read any more still holds: the
        // user decides rather than a guess.
        self.region_now(conflict, disk, text)
            .is_none_or(|region| effect.iter().any(|lines| meets(*lines, region)))
    }

    /// Record an overlapping refusal, or refresh the undecided conflict
    /// the same dispute already has. `read` is the content the refused
    /// write was formed on; `theirs` the side on disk when it can be
    /// named.
    pub(crate) fn record_overlap(
        &self,
        attempt: &Attempt,
        region: Lines,
        read: &str,
        theirs: Option<Side>,
    ) -> Conflict {
        let fresh = Conflict {
            id: format!("conflict-{}", uuid::Uuid::new_v4()),
            path: attempt.path.clone(),
            root: attempt.root.clone(),
            region,
            mine: attempt.side(),
            theirs,
            intent: attempt.intent.clone(),
            base: self.put(read),
            // What the write would have produced; a text the intent cannot
            // apply stands for no change at all.
            intent_content: self
                .put(&intended(read, &attempt.intent).unwrap_or_else(|| read.to_owned())),
            disk: self.put(&attempt.disk),
            at: now(),
            state: State::Open,
        };
        let mut records = self.locked_records();
        // The same dispute: this side's undecided conflict on the path
        // whose disputed lines meet this one's — the same change again,
        // or another change on the same lines.
        let existing = records.iter().position(|conflict| {
            !conflict.state.is_decided()
                && conflict.mine.writer == fresh.mine.writer
                && conflict.path == fresh.path
                && (conflict.intent == fresh.intent
                    || self.touches(conflict, &[fresh.region], &fresh.disk, &attempt.disk))
        });
        let conflict = match existing {
            Some(index) => {
                let kept = &mut records[index];
                // The record shows the latest attempt on the latest
                // content; the first refusal's id stays what the card
                // and every ruling name.
                kept.region = self
                    .region_now(kept, &fresh.disk, &attempt.disk)
                    .unwrap_or(fresh.region);
                kept.base = fresh.base.clone();
                kept.intent_content = fresh.intent_content.clone();
                kept.disk = fresh.disk.clone();
                kept.theirs = fresh.theirs.clone();
                kept.intent = fresh.intent.clone();
                kept.mine.run_id = fresh.mine.run_id.clone();
                kept.at = fresh.at;
                kept.clone()
            }
            None => {
                records.push(fresh.clone());
                fresh
            }
        };
        self.commit_locked(&mut records);
        conflict
    }

    /// The undecided conflict a fresh write of `attempt` walks into —
    /// which it is then frozen on — or the refusal of a change a "keep
    /// theirs" ruling already turned down for this run. `None` when
    /// nothing in the ledger holds the write.
    pub(crate) fn block(
        self: &Arc<Self>,
        attempt: &Attempt,
        disk: &ContentVersion,
    ) -> Option<Block> {
        let effect = attempt.intent.effect(&normalize_to_lf(&attempt.disk))?;
        let mut records = self.locked_records();
        if let Some(index) = records.iter().position(|conflict| {
            matches!(conflict.state, State::Open)
                && conflict.mine.writer == attempt.writer
                && conflict.path == attempt.path
                && self.touches(conflict, &effect, disk, &attempt.disk)
        }) {
            // The record takes this write's change — it is what a ruling
            // applies — and the read the write was checked against, the
            // content a ruling is verified on. Register the parked write
            // and update the record while holding `self.records` so a
            // concurrent ruling cannot decide the conflict in between and
            // leave this write frozen on a ruled conflict.
            // A call whose text is not all on disk cannot be applied as it
            // stands (the tool fails it): the record keeps what it had.
            let stood = intended(&attempt.disk, &attempt.intent);
            let parked = self.freeze(&records[index].id);
            let conflict = if let Some(text) = stood {
                let base = self.put(&attempt.disk);
                let intent_content = self.put(&text);
                let kept = &mut records[index];
                kept.base = base;
                kept.intent_content = intent_content;
                kept.disk = disk.clone();
                kept.intent = attempt.intent.clone();
                kept.mine.run_id = attempt.side().run_id;
                let updated = kept.clone();
                self.commit_locked(&mut records);
                updated
            } else {
                records[index].clone()
            };
            return Some(Block::Frozen {
                conflict: Box::new(conflict),
                frozen: parked,
            });
        }
        let refused = records
            .iter()
            .find(|conflict| {
                matches!(
                    &conflict.state,
                    State::Ruled {
                        ruling: Ruling::KeepTheirs,
                        ..
                    }
                ) && conflict.mine.writer == attempt.writer
                    && conflict.path == attempt.path
                    && conflict.mine.run_id.as_deref() == Some(attempt.run_id.as_str())
                    && self.touches(conflict, &effect, disk, &attempt.disk)
            })
            .map(|conflict| kept_refusal(conflict, kept_note(conflict)));
        drop(records);
        refused.map(Block::Refused)
    }

    /// Park a write on `id`.
    fn freeze(self: &Arc<Self>, id: &str) -> FrozenWrite {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let key = NEXT.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = tokio::sync::oneshot::channel();
        self.frozen
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(id.to_owned())
            .or_default()
            .push(Parked {
                key,
                sender: Some(sender),
                receiver: Some(receiver),
            });
        FrozenWrite {
            ledger: Arc::clone(self),
            id: id.to_owned(),
            key,
        }
    }

    /// Wait until the conflict is decided or `cancel` ends the wait —
    /// what a parked write does with none of the write guard's locks
    /// held.
    pub(crate) async fn wait_decided(
        &self,
        id: &str,
        cancel: Option<&tokio_util::sync::CancellationToken>,
    ) -> Result<Resolution, ()> {
        let mut changes = self.subscribe();
        loop {
            if let Some(resolution) = self.get(id).and_then(|conflict| match conflict.state {
                State::Open => None,
                State::Ruled {
                    ruling: Ruling::TakeMine,
                    ..
                } => Some(Resolution::Apply),
                State::Ruled {
                    ruling: Ruling::KeepTheirs,
                    note,
                    ..
                } => Some(Resolution::Keep { note }),
                State::Retired { .. } => Some(Resolution::Retired),
            }) {
                return Ok(resolution);
            }
            let changed = async {
                let _ = changes.changed().await;
            };
            match cancel {
                Some(cancel) => {
                    tokio::select! {
                        () = changed => {}
                        () = cancel.cancelled() => return Err(()),
                    }
                }
                None => changed.await,
            }
        }
    }

    /// The channels of the writes parked on `id`, taken so a ruling can
    /// wait for their landing.
    fn waiters(&self, id: &str) -> Vec<tokio::sync::oneshot::Receiver<bool>> {
        self.frozen
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_mut(id)
            .map(|parked| {
                parked
                    .iter_mut()
                    .filter_map(|entry| entry.receiver.take())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn claim_for_ruling(
        &self,
        task_id: &str,
        id: &str,
        ruling: Ruling,
        request_id: &str,
    ) -> Result<RulingClaim<'_>, String> {
        let records = self.locked_records();
        let conflict = records
            .iter()
            .find(|conflict| conflict.id == id)
            .ok_or_else(|| format!("conflict {id} is not recorded under this chat"))?;
        if !is_task(&conflict.mine.writer, task_id) {
            return Err(format!(
                "conflict {id} belongs to another task; the ruling reached no write"
            ));
        }
        match &conflict.state {
            State::Retired { .. } => Err(format!(
                "conflict {id} was retired when its task stopped, so the ruling was not \
                 applied; continue the task to have the change made on a fresh read"
            )),
            State::Ruled {
                ruling: prior,
                request_id: prior_request,
                applied,
                ..
            } => {
                if prior_request == request_id && *prior == ruling {
                    Ok(RulingClaim::Replayed(conflict.clone(), *applied))
                } else {
                    Err(format!(
                        "conflict {id} was already ruled to {}; a ruling applies once",
                        prior.describe()
                    ))
                }
            }
            State::Open => {
                let mut applying = self
                    .applying
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if !applying.insert(id.to_owned()) {
                    return Err(format!(
                        "conflict {id} is already being ruled; try again in a moment"
                    ));
                }
                Ok(RulingClaim::Open(
                    conflict.clone(),
                    ApplyingGuard {
                        applying: &self.applying,
                        id: id.to_owned(),
                    },
                ))
            }
        }
    }

    /// Rule on a conflict (task 22). Root ownership and the task revision
    /// are the caller's check; this verifies the record is this task's
    /// undecided conflict, checks "take mine" against the content on
    /// disk, and applies exactly once. A replay of the same request
    /// reports the first outcome. Returns the record as it stands and
    /// whether the refused change was written.
    pub(crate) async fn rule(
        self: &Arc<Self>,
        coordinator: &Arc<WriteCoordinator>,
        task_id: &str,
        id: &str,
        ruling: Ruling,
        note: Option<String>,
        request_id: &str,
    ) -> Result<(Conflict, bool), String> {
        let (conflict, _applying) = match self.claim_for_ruling(task_id, id, ruling, request_id)? {
            RulingClaim::Replayed(conflict, applied) => return Ok((conflict, applied)),
            RulingClaim::Open(conflict, guard) => (conflict, guard),
        };
        let path = conflict.path.clone();
        // "Take mine" writes: the same locks every writer takes, from the
        // check of the disk to the end of the write.
        let mut locks = None;
        if ruling == Ruling::TakeMine {
            let held = coordinator
                .hold_undo(&conflict.root, std::slice::from_ref(&path), RULING_WAIT)
                .await
                .map_err(|holders| {
                    format!(
                        "the workspace is busy — {} — so the ruling was not applied; rule again \
                         when it finishes",
                        holders.join(", ")
                    )
                })?;
            let latest = self
                .get(id)
                .ok_or_else(|| format!("conflict {id} left the ledger while it was ruled"))?;
            if !matches!(latest.state, State::Open) {
                return Err(format!(
                    "conflict {id} was decided while its ruling was checked"
                ));
            }
            let current = disk_version(&path);
            if current != latest.disk {
                // Decided on outdated content: nothing is written, and the
                // record shows what is on disk now.
                drop(held);
                let by = coordinator
                    .last_other_writer(&path, &latest.mine.writer)
                    .filter(|record| record.after == current)
                    .map(|record| record.writer.label())
                    .unwrap_or_else(|| "outside this app".to_owned());
                self.refresh(coordinator, &latest, current)?;
                return Err(format!(
                    "conflict {id} was not applied: {} changed again (by {by}) after the conflict \
                     was recorded, so the ruling was made on outdated content. The conflict now \
                     shows the current content — review it and rule again",
                    path.display()
                ));
            }
            locks = Some(held);
        }
        // Check the record and take parked writes together under
        // `self.records`: a write that meets the record after this finds it
        // decided (or is blocked by `locks` while `TakeMine` applies).
        let (marked, waiters, apply_now) = {
            let mut records = self.locked_records();
            let Some(kept) = records
                .iter_mut()
                .find(|kept| kept.id == id && matches!(kept.state, State::Open))
            else {
                return Err(format!(
                    "conflict {id} was decided while its ruling was checked"
                ));
            };
            let waiters = self.waiters(id);
            if ruling == Ruling::TakeMine && waiters.is_empty() {
                (kept.clone(), waiters, true)
            } else {
                kept.state = State::Ruled {
                    ruling,
                    at: now(),
                    request_id: request_id.to_owned(),
                    note: note.clone(),
                    applied: false,
                };
                let marked = kept.clone();
                self.commit_locked(&mut records);
                (marked, waiters, false)
            }
        };
        if apply_now {
            // Nothing is parked to land it — the run that was refused is
            // over. Apply under the held write locks first and leave the
            // conflict `Open` if applying fails so the user can retry.
            let (_, _, chain) = locks
                .as_ref()
                .expect("take mine holds the write locks since the check");
            self.apply(coordinator, &marked, chain).await?;
            let mut records = self.locked_records();
            let settled = records
                .iter_mut()
                .find(|kept| kept.id == id)
                .map(|kept| {
                    kept.state = State::Ruled {
                        ruling,
                        at: now(),
                        request_id: request_id.to_owned(),
                        note: note.clone(),
                        applied: true,
                    };
                    kept.clone()
                })
                .ok_or_else(|| format!("conflict {id} left the ledger while it was ruled"))?;
            self.commit_locked(&mut records);
            return Ok((settled, true));
        }
        if ruling == Ruling::KeepTheirs {
            return Ok((marked, false));
        }
        // The parked writes land their own change once they wake.
        drop(locks);
        let mut landed = true;
        for waiter in waiters {
            landed &= matches!(
                tokio::time::timeout(LANDING_WAIT, waiter).await,
                Ok(Ok(true))
            );
        }
        let mut records = self.locked_records();
        let settled = records
            .iter_mut()
            .find(|kept| kept.id == id)
            .map(|kept| {
                if let State::Ruled { applied: state, .. } = &mut kept.state {
                    *state = landed;
                }
                kept.clone()
            })
            .ok_or_else(|| format!("conflict {id} left the ledger while it was ruled"))?;
        self.commit_locked(&mut records);
        Ok((settled, landed))
    }

    /// Bring the record up to the content on disk now — after a ruling
    /// made on outdated content.
    fn refresh(
        &self,
        coordinator: &WriteCoordinator,
        conflict: &Conflict,
        current: ContentVersion,
    ) -> Result<(), String> {
        let text = std::fs::read_to_string(&conflict.path)
            .map_err(|error| format!("conflict {}: {error}", conflict.id))?;
        let Some(before) = self.content(&conflict.disk) else {
            return Err(format!(
                "conflict {} kept no copy of the version it was recorded on; rule to keep the \
                 other side's change, or continue the task to have the change made again",
                conflict.id
            ));
        };
        let region = carry(
            conflict.region,
            &normalize_to_lf(&before),
            &normalize_to_lf(&text),
        )
        .ok_or_else(|| too_large(&conflict.id, &conflict.path))?;
        let theirs = coordinator
            .last_other_writer(&conflict.path, &conflict.mine.writer)
            .filter(|record| record.after == current)
            .map(|record| Side {
                writer: record.writer.clone(),
                run_id: Some(record.run_id.clone()),
                change: their_change(&before, &text, region),
            });
        let stored_disk = self.put(&text);
        let mut records = self.locked_records();
        let Some(kept) = records
            .iter_mut()
            .find(|kept| kept.id == conflict.id && matches!(kept.state, State::Open))
        else {
            return Err(format!(
                "conflict {} was decided while its ruling was checked",
                conflict.id
            ));
        };
        kept.region = region;
        kept.disk = stored_disk;
        kept.theirs = theirs;
        kept.at = now();
        self.commit_locked(&mut records);
        Ok(())
    }

    /// Write the recorded intent onto the current content, under the
    /// locks the ruling holds: the intent's change with every change of
    /// the other side outside the dispute kept.
    async fn apply(
        &self,
        coordinator: &Arc<WriteCoordinator>,
        conflict: &Conflict,
        chain: &[Arc<crate::orchestration::writes::Workspace>],
    ) -> Result<(), String> {
        let versions = (
            self.content(&conflict.base),
            self.content(&conflict.intent_content),
            self.content(&conflict.disk),
        );
        let (Some(base), Some(intended), Some(disk)) = versions else {
            return Err(format!(
                "conflict {} kept no readable copy of its versions, so the change was not \
                 applied; keep the other side's change, or continue the task to have it made \
                 again",
                conflict.id
            ));
        };
        let merged = merge_mine(
            &normalize_to_lf(&base),
            &normalize_to_lf(&intended),
            &normalize_to_lf(&disk),
        )
        .ok_or_else(|| too_large(&conflict.id, &conflict.path))?;
        let merged = restore_line_endings(&merged, detect_line_ending(&disk));
        let path = &conflict.path;
        let before = std::fs::read(path).ok();
        let run_id = conflict
            .mine
            .run_id
            .clone()
            .unwrap_or_else(|| "ruling".to_owned());
        coordinator
            .write_locked(
                &conflict.mine.writer,
                &run_id,
                std::slice::from_ref(path),
                "ruling",
                chain,
                async {
                    std::fs::write(path, merged.as_bytes()).map_err(|error| error.to_string())?;
                    Ok::<(), String>(())
                },
            )
            .await
            .0?;
        let after = std::fs::read(path).ok();
        self.record_evidence(conflict, path, before, after);
        Ok(())
    }

    /// The evidence of a ruling's write: the change under the refused
    /// side's name, with the conflict it settles.
    fn record_evidence(
        &self,
        conflict: &Conflict,
        path: &Path,
        before: Option<Vec<u8>>,
        after: Option<Vec<u8>>,
    ) {
        let version = |bytes: &Option<Vec<u8>>| {
            bytes.as_ref().map(|bytes| ContentVersion::Present {
                hash: hash(bytes),
                len: bytes.len() as u64,
            })
        };
        let Some(store) = &self.objects else {
            return;
        };
        let run_id = conflict.mine.run_id.clone().unwrap_or_default();
        let mut evidence = OpEvidence::new(
            EvidenceSource::from_writer(&conflict.mine.writer, &run_id),
            &format!("ruling-{}", conflict.id),
            "conflict-ruling",
        );
        keep_file(
            store,
            &mut evidence,
            path,
            (
                version(&before).unwrap_or(ContentVersion::Unseen),
                before.clone(),
            ),
            (
                version(&after).unwrap_or(ContentVersion::Unseen),
                after.clone(),
            ),
        );
        if let Err(error) = store.record(&evidence) {
            tracing::warn!(
                target: "holt::orchestration",
                %error,
                conflict = %conflict.id,
                "a ruling's evidence could not be recorded"
            );
        }
    }

    /// Retire every undecided conflict of a task — a stop. No late ruling
    /// reuses a decision its task no longer stands behind, and a write the
    /// task makes after an explicit continue is judged on its fresh read.
    pub(crate) fn retire_task(&self, task_id: &str) {
        let mut records = self.locked_records();
        let mut retired = false;
        for conflict in records.iter_mut() {
            if matches!(conflict.state, State::Open) && is_task(&conflict.mine.writer, task_id) {
                conflict.state = State::Retired { at: now() };
                retired = true;
            }
        }
        if retired {
            self.commit_locked(&mut records);
        }
    }
}

/// What an overlapping refusal adds to the stale one: the dispute, the
/// record, and the choice the executor has.
pub(crate) fn overlap_paragraph(conflict: &Conflict) -> String {
    format!(
        "The change overlaps what this write means to change ({}) — two requirements on the same \
         lines. Both sides, the file versions, and the evidence are recorded as conflict {}. \
         Re-read the file, then decide: a change that leaves their lines as they are lands; the \
         same change again — the requirements really are mutually exclusive — is frozen until the \
         user rules on it, and nothing is written until then. A re-read alone does not settle it.",
        conflict.region.display(),
        conflict.id
    )
}

/// The refusal of a write that walks into an undecided conflict from a
/// conversation with no user wait to park on.
pub(crate) fn frozen_refusal(conflict: &Conflict) -> String {
    format!(
        "This change overlaps {} on {} — conflict {} is recorded and undecided, so nothing was \
         written. A re-read does not settle it: only the user's ruling does. Leave their lines as \
         they are, or hand the decision to the user.",
        conflict.other(),
        conflict.region.display(),
        conflict.id
    )
}

/// The note a decided "keep theirs" carries.
fn kept_note(conflict: &Conflict) -> Option<&str> {
    match &conflict.state {
        State::Ruled { note, .. } => note.as_deref(),
        _ => None,
    }
}

/// The refusal of a change a "keep theirs" ruling turned down.
fn kept_refusal(conflict: &Conflict, note: Option<&str>) -> String {
    format!(
        "The user ruled to keep {} on {} (conflict {}): this change was not written and is not \
         retried on those lines in this run.{}",
        conflict.other(),
        conflict.region.display(),
        conflict.id,
        note.map(|note| format!(" The user's note: {note}"))
            .unwrap_or_default()
    )
}

/// What a parked write returns once its wait ended without a ruling that
/// lets it land. The record it was frozen on is the snapshot from before
/// the wait, so the ruling's note rides the resolution.
pub(crate) fn resolution_refusal(conflict: &Conflict, resolution: &Resolution) -> Option<String> {
    match resolution {
        Resolution::Apply => None,
        Resolution::Keep { note } => Some(kept_refusal(conflict, note.as_deref())),
        Resolution::Retired => Some(format!(
            "Conflict {} was retired when the task was stopped, so this change was not written. \
             Made again after a fresh read, it is judged on its own.",
            conflict.id
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::orchestration::evidence::EvidenceStore;
    use crate::orchestration::writes::{WriteCoordinator, WriteGuard};

    const ROOT: &str = "chat-1";
    const SETTINGS: &str = "port = 8080\ndebug = true\nlog = \"info\"\n";
    const WITHOUT: &str = "port = 8080\nlog = \"info\"\n";

    fn span(start: usize, end: usize) -> Lines {
        Lines { start, end }
    }

    fn task(task_id: &str) -> Writer {
        Writer::Task {
            root_chat_id: ROOT.into(),
            task_id: task_id.into(),
        }
    }

    /// A workspace with its ledger and evidence store: a Git checkout, or
    /// a No Project folder.
    struct Space {
        _dir: tempfile::TempDir,
        data: PathBuf,
        root: PathBuf,
        coordinator: Arc<WriteCoordinator>,
        evidence: Arc<EvidenceStore>,
        conflicts: Arc<RootConflicts>,
    }

    impl Space {
        /// A No Project folder: the workspace is the plain directory.
        fn plain() -> Self {
            Self::in_workspace(false)
        }

        /// A Git checkout: the workspace is the whole tree at its root.
        fn git() -> Self {
            Self::in_workspace(true)
        }

        fn in_workspace(git: bool) -> Self {
            let dir = tempfile::tempdir().expect("a scratch directory");
            let base = dir.path().canonicalize().expect("the canonical path");
            let (data, root) = (base.join("data"), base.join("work"));
            std::fs::create_dir_all(&root).expect("the workspace");
            if git {
                crate::git::init_test_repo(&root);
            }
            let evidence = Arc::new(EvidenceStore::open(&data, ROOT).expect("the evidence store"));
            let conflicts = Arc::new(RootConflicts::open(&data, ROOT).expect("the ledger"));
            Self {
                _dir: dir,
                data,
                root,
                coordinator: Arc::new(WriteCoordinator::default()),
                evidence,
                conflicts,
            }
        }

        fn file(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        /// A task's guard in this workspace, on its first run.
        fn guard(&self, task_id: &str) -> Arc<WriteGuard> {
            self.guard_on(task_id, &format!("run-{task_id}"))
        }

        fn guard_on(&self, task_id: &str, run_id: &str) -> Arc<WriteGuard> {
            WriteGuard::with_conflicts(
                Arc::clone(&self.coordinator),
                task(task_id),
                run_id,
                &self.root,
                Arc::clone(&self.evidence),
                Arc::clone(&self.conflicts),
            )
        }
    }

    async fn read(guard: &WriteGuard, path: &Path) -> String {
        guard
            .read(path, async {
                std::fs::read_to_string(path).map_err(|error| error.to_string())
            })
            .await
            .expect("the read lands")
    }

    /// An edit the way the edit tool makes one — a targeted replacement on
    /// the disk's current content — carrying the intent of its call.
    async fn edit(
        guard: &WriteGuard,
        path: &Path,
        call: &str,
        edits: &[(&str, &str)],
    ) -> Result<(), String> {
        let intent = Intent::Replace {
            edits: edits
                .iter()
                .map(|(from, to)| Edit {
                    from: (*from).to_owned(),
                    to: (*to).to_owned(),
                })
                .collect(),
        };
        guard
            .write_intent(path, "edit", call, Some(&intent), None, async {
                let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
                let mut next = text.clone();
                for (from, to) in edits {
                    if !next.contains(from) {
                        return Err(format!("{} was not found in {}", from, path.display()));
                    }
                    next = next.replacen(from, to, 1);
                }
                std::fs::write(path, next).map_err(|error| error.to_string())
            })
            .await
    }

    /// A whole-file write, carrying the intent of its call.
    async fn rewrite(
        guard: &WriteGuard,
        path: &Path,
        call: &str,
        content: &str,
    ) -> Result<(), String> {
        let intent = Intent::Whole {
            content: content.to_owned(),
        };
        guard
            .write_intent(path, "write", call, Some(&intent), None, async {
                std::fs::write(path, content).map_err(|error| error.to_string())
            })
            .await
    }

    fn disk(path: &Path) -> String {
        std::fs::read_to_string(path).expect("the file reads back")
    }

    /// The one conflict on record.
    fn the_conflict(space: &Space) -> Conflict {
        let mut undecided = space.conflicts.undecided();
        assert_eq!(undecided.len(), 1, "exactly one conflict is on record");
        undecided.pop().expect("just counted")
    }

    fn version(text: &str) -> ContentVersion {
        ContentVersion::Present {
            hash: hash(text.as_bytes()),
            len: text.len() as u64,
        }
    }

    /// The bytes an evidence object holds.
    fn kept(space: &Space, version: &ContentVersion) -> String {
        let ContentVersion::Present { hash, .. } = version else {
            panic!("a version with no object");
        };
        String::from_utf8(space.evidence.get(hash).expect("the object was kept")).unwrap()
    }

    /// AC-05 (REQ-05: 对同一设置同时要求保留和删除时提出冲突，不静默覆盖，不阻塞第三项
    /// 独立工作): one setting, two requirements. A task deletes it; another, from the
    /// same version, wants it changed. The second is refused with the conflict on
    /// record — both sides, the versions, the evidence — a re-read does not clear
    /// it, a third task's work goes on, and the user's ruling writes the change onto
    /// the current content under the refused side's name.
    async fn keep_versus_delete(space: Space) {
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper, third) = (
            space.guard("remover"),
            space.guard("keeper"),
            space.guard("third"),
        );
        assert_eq!(read(&remover, &settings).await, SETTINGS);
        assert_eq!(read(&keeper, &settings).await, SETTINGS);

        // The remover deletes the setting.
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        assert_eq!(disk(&settings), WITHOUT);

        // The keeper's change, from the version it read: refused, and
        // recorded — nothing is written over the removal.
        let refusal = edit(
            &keeper,
            &settings,
            "call-2",
            &[("debug = true", "debug = false")],
        )
        .await
        .unwrap_err();
        assert!(
            refusal.contains("changed (by task remover) since this conversation read it"),
            "{refusal}"
        );
        assert!(
            refusal.contains("two requirements on the same lines"),
            "{refusal}"
        );
        assert_eq!(disk(&settings), WITHOUT, "the newest bytes are kept");
        let conflict = the_conflict(&space);
        assert!(refusal.contains(&conflict.id), "{refusal}");
        assert_eq!(conflict.path, settings);
        assert_eq!(conflict.mine.writer, task("keeper"));
        assert_eq!(
            conflict.mine.change,
            "replace \"debug = true\" with \"debug = false\""
        );
        let theirs = conflict.theirs.as_ref().expect("the removal is attributed");
        assert_eq!(theirs.writer, task("remover"));
        assert_eq!(theirs.change, "- debug = true");
        // The disputed lines: where the setting stood.
        assert_eq!(conflict.region, Lines::gap(1));
        // Both sides' versions are evidence objects.
        assert_eq!(kept(&space, &conflict.base), SETTINGS);
        assert_eq!(kept(&space, &conflict.disk), WITHOUT);
        assert_eq!(
            kept(&space, &conflict.intent_content),
            "port = 8080\ndebug = false\nlog = \"info\"\n"
        );
        // On disk: a ledger reopened over the same records holds it.
        let reopened = RootConflicts::open(&space.data, ROOT).unwrap();
        assert_eq!(reopened.undecided(), vec![conflict.clone()]);

        // A third task's independent work is not held: its own file, and
        // another line of the same file, land while the conflict stands.
        rewrite(&third, &space.file("notes.md"), "call-3", "notes\n")
            .await
            .unwrap();
        assert_eq!(read(&third, &settings).await, WITHOUT);
        edit(
            &third,
            &settings,
            "call-4",
            &[("log = \"info\"", "log = \"debug\"")],
        )
        .await
        .unwrap();

        // A re-read does not clear it: the keeper reads the new content
        // and makes its change again on it — the same conflict, still
        // undecided, and nothing written.
        assert_eq!(
            read(&keeper, &settings).await,
            "port = 8080\nlog = \"debug\"\n"
        );
        let again = edit(
            &keeper,
            &settings,
            "call-5",
            &[("port = 8080\n", "port = 8080\ndebug = false\n")],
        )
        .await
        .unwrap_err();
        assert!(again.contains(&conflict.id), "{again}");
        assert!(
            again.contains("is recorded and undecided, so nothing was written"),
            "{again}"
        );
        assert_eq!(disk(&settings), "port = 8080\nlog = \"debug\"\n");
        assert_eq!(
            space.conflicts.undecided().len(),
            1,
            "the same dispute, not a second record"
        );

        // The ruling, checked against the file: the keeper's change lands
        // on the current content, and the third task's line stays.
        let (ruled, applied) = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-1",
            )
            .await
            .unwrap();
        assert!(applied);
        assert!(matches!(
            &ruled.state,
            State::Ruled {
                ruling: Ruling::TakeMine,
                applied: true,
                request_id,
                note: None,
                ..
            } if request_id == "request-1"
        ));
        assert_eq!(
            disk(&settings),
            "port = 8080\ndebug = false\nlog = \"debug\"\n"
        );
        // Under the refused side's name, with evidence.
        let records = space.coordinator.records_of(&settings);
        let landing = records.last().expect("the ruling is recorded");
        assert_eq!(landing.writer, task("keeper"));
        assert_eq!(landing.kind, "ruling");
        assert_eq!(landing.before, version("port = 8080\nlog = \"debug\"\n"));
        assert_eq!(landing.after, version(&disk(&settings)));
        let evidence = space
            .evidence
            .ops("task-keeper")
            .into_iter()
            .find(|op| op.call_id == format!("ruling-{}", conflict.id))
            .expect("the ruling's evidence");
        assert_eq!(evidence.tool, "conflict-ruling");
        assert_eq!(evidence.files[0].before, landing.before);
        assert_eq!(evidence.files[0].after, landing.after);
        assert!(space.conflicts.undecided().is_empty());

        // A ruling applies once: the same request replays its outcome,
        // and any other answer for the decided conflict is refused.
        let (_, replayed) = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-1",
            )
            .await
            .unwrap();
        assert!(replayed);
        let refused = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-2",
            )
            .await
            .unwrap_err();
        assert!(
            refused.contains("was already ruled to apply the refused change"),
            "{refused}"
        );
        assert_eq!(
            disk(&settings),
            "port = 8080\ndebug = false\nlog = \"debug\"\n"
        );
    }

    #[tokio::test]
    async fn orchestration_conflicts_keeping_a_deleted_setting_waits_for_a_ruling_in_a_plain_folder()
     {
        keep_versus_delete(Space::plain()).await;
    }

    #[tokio::test]
    async fn orchestration_conflicts_keeping_a_deleted_setting_waits_for_a_ruling_in_a_checkout() {
        keep_versus_delete(Space::git()).await;
    }

    /// AC-05 (REQ-05: 不同位置可先后改，后来者根据新内容调整；要求互斥时暂停有争议的修改):
    /// different segments of one file are refused as stale, recorded as nothing, and land
    /// after the re-read. A ruling made on outdated content applies nothing: the record
    /// is refreshed to the current content and the next ruling lands on what is there.
    async fn different_segments(space: Space) {
        let file = space.file("lines.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma\n").unwrap();
        let (first, second) = (space.guard("first"), space.guard("second"));
        assert_eq!(read(&first, &file).await, "alpha\nbeta\ngamma\n");
        assert_eq!(read(&second, &file).await, "alpha\nbeta\ngamma\n");

        // The first task changes its segment.
        edit(&first, &file, "call-1", &[("beta", "BETA")])
            .await
            .unwrap();
        // The second's own segment, from the version it read: stale, and
        // only stale.
        let refusal = edit(&second, &file, "call-2", &[("alpha", "ALPHA")])
            .await
            .unwrap_err();
        assert!(
            refusal.contains("changed (by task first) since this conversation read it"),
            "{refusal}"
        );
        assert!(
            refusal.contains("+2 BETA"),
            "their change is shown: {refusal}"
        );
        assert!(
            !refusal.contains("two requirements"),
            "no conflict: {refusal}"
        );
        assert!(space.conflicts.undecided().is_empty());
        assert_eq!(disk(&file), "alpha\nBETA\ngamma\n");
        // Re-read, redo: both segments stand.
        assert_eq!(read(&second, &file).await, "alpha\nBETA\ngamma\n");
        edit(&second, &file, "call-3", &[("alpha", "ALPHA")])
            .await
            .unwrap();
        assert_eq!(disk(&file), "ALPHA\nBETA\ngamma\n");

        // A real conflict — then the file moves again before the user
        // rules.
        let config = space.file("config.toml");
        std::fs::write(&config, "debug = true\nverbose = false\n").unwrap();
        let (mover, keeper) = (space.guard("mover"), space.guard("keeper"));
        for guard in [&mover, &keeper] {
            assert_eq!(
                read(guard, &config).await,
                "debug = true\nverbose = false\n"
            );
        }
        edit(&mover, &config, "call-4", &[("debug = true\n", "")])
            .await
            .unwrap();
        edit(
            &keeper,
            &config,
            "call-5",
            &[("debug = true", "debug = false")],
        )
        .await
        .unwrap_err();
        let conflict = the_conflict(&space);
        edit(
            &mover,
            &config,
            "call-6",
            &[("verbose = false", "verbose = true")],
        )
        .await
        .unwrap();
        assert_eq!(disk(&config), "verbose = true\n");

        // Decided on the content before that change: nothing is written.
        let void = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-1",
            )
            .await
            .unwrap_err();
        assert!(void.contains("changed again (by task mover)"), "{void}");
        assert!(void.contains("made on outdated content"), "{void}");
        assert_eq!(disk(&config), "verbose = true\n");
        // The record shows what is on disk now.
        let refreshed = the_conflict(&space);
        assert_eq!(refreshed.id, conflict.id);
        assert_eq!(refreshed.disk, version("verbose = true\n"));
        assert_eq!(refreshed.region, Lines::gap(0));
        assert_eq!(
            refreshed.theirs.as_ref().map(|side| side.writer.clone()),
            Some(task("mover"))
        );

        // Ruled again on what is there: the keeper's line comes back as it
        // wanted it, and the mover's later change stays.
        let (_, applied) = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-2",
            )
            .await
            .unwrap();
        assert!(applied);
        assert_eq!(disk(&config), "debug = false\nverbose = true\n");
    }

    #[tokio::test]
    async fn orchestration_conflicts_different_segments_land_after_a_re_read_in_a_plain_folder() {
        different_segments(Space::plain()).await;
    }

    #[tokio::test]
    async fn orchestration_conflicts_different_segments_land_after_a_re_read_in_a_checkout() {
        different_segments(Space::git()).await;
    }

    /// "Keep theirs" writes nothing, and holds for the rest of the run that was
    /// refused: that run cannot write the disputed lines again — with or without a
    /// change of wording — while it writes elsewhere freely; a later run starts from a
    /// fresh read.
    #[tokio::test]
    async fn orchestration_conflicts_a_kept_change_holds_for_the_rest_of_the_run() {
        let space = Space::plain();
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper) = (space.guard("remover"), space.guard("keeper"));
        for guard in [&remover, &keeper] {
            assert_eq!(read(guard, &settings).await, SETTINGS);
        }
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        edit(
            &keeper,
            &settings,
            "call-2",
            &[("debug = true", "debug = false")],
        )
        .await
        .unwrap_err();
        let conflict = the_conflict(&space);
        assert_eq!(read(&keeper, &settings).await, WITHOUT);

        let (ruled, applied) = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::KeepTheirs,
                Some("the setting goes".into()),
                "request-1",
            )
            .await
            .unwrap();
        assert!(!applied, "keeping the other side's change writes nothing");
        assert_eq!(disk(&settings), WITHOUT);
        assert!(matches!(
            ruled.state,
            State::Ruled {
                ruling: Ruling::KeepTheirs,
                applied: false,
                ..
            }
        ));

        // The same run, the same lines, another wording: refused, with
        // the ruling and the user's note.
        let again = edit(
            &keeper,
            &settings,
            "call-3",
            &[("port = 8080\n", "port = 8080\ndebug = false\n")],
        )
        .await
        .unwrap_err();
        assert!(
            again.contains("The user ruled to keep task remover"),
            "{again}"
        );
        assert!(
            again.contains("The user's note: the setting goes"),
            "{again}"
        );
        assert_eq!(disk(&settings), WITHOUT);
        // Elsewhere in the file, the same run writes freely.
        edit(
            &keeper,
            &settings,
            "call-4",
            &[("log = \"info\"", "log = \"debug\"")],
        )
        .await
        .unwrap();
        // A later run is judged on its own read.
        let next = space.guard_on("keeper", "run-keeper-2");
        assert_eq!(
            read(&next, &settings).await,
            "port = 8080\nlog = \"debug\"\n"
        );
        edit(
            &next,
            &settings,
            "call-5",
            &[("port = 8080\n", "port = 8080\ndebug = true\n")],
        )
        .await
        .unwrap();
        assert_eq!(
            disk(&settings),
            "port = 8080\ndebug = true\nlog = \"debug\"\n"
        );
    }

    /// A stop retires the stopped side's conflicts: a ruling arriving afterwards
    /// applies to nothing, and the task's next run is judged on a fresh read.
    #[tokio::test]
    async fn orchestration_conflicts_a_stopped_tasks_conflict_takes_no_ruling() {
        let space = Space::plain();
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper) = (space.guard("remover"), space.guard("keeper"));
        for guard in [&remover, &keeper] {
            assert_eq!(read(guard, &settings).await, SETTINGS);
        }
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        edit(
            &keeper,
            &settings,
            "call-2",
            &[("debug = true", "debug = false")],
        )
        .await
        .unwrap_err();
        let conflict = the_conflict(&space);

        space.conflicts.retire_task("keeper");
        assert!(space.conflicts.undecided().is_empty());
        let late = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-1",
            )
            .await
            .unwrap_err();
        assert!(late.contains("was retired when its task stopped"), "{late}");
        assert_eq!(disk(&settings), WITHOUT);
        // The next run reads afresh and is not held.
        let next = space.guard_on("keeper", "run-keeper-2");
        assert_eq!(read(&next, &settings).await, WITHOUT);
        edit(
            &next,
            &settings,
            "call-3",
            &[("port = 8080\n", "port = 8080\ndebug = false\n")],
        )
        .await
        .unwrap();
        assert_eq!(
            disk(&settings),
            "port = 8080\ndebug = false\nlog = \"info\"\n"
        );
    }

    /// A ruling is a task's own: another task's conflict refuses it, and so does a
    /// conflict the root never recorded.
    #[tokio::test]
    async fn orchestration_conflicts_a_ruling_reaches_only_its_own_task() {
        let space = Space::plain();
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper) = (space.guard("remover"), space.guard("keeper"));
        for guard in [&remover, &keeper] {
            assert_eq!(read(guard, &settings).await, SETTINGS);
        }
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        edit(
            &keeper,
            &settings,
            "call-2",
            &[("debug = true", "debug = false")],
        )
        .await
        .unwrap_err();
        let conflict = the_conflict(&space);
        let other = space
            .conflicts
            .rule(
                &space.coordinator,
                "remover",
                &conflict.id,
                Ruling::KeepTheirs,
                None,
                "request-1",
            )
            .await
            .unwrap_err();
        assert!(other.contains("belongs to another task"), "{other}");
        let unknown = space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                "conflict-none",
                Ruling::KeepTheirs,
                None,
                "request-2",
            )
            .await
            .unwrap_err();
        assert!(
            unknown.contains("is not recorded under this chat"),
            "{unknown}"
        );
        assert_eq!(space.conflicts.undecided(), vec![conflict]);
    }

    /// A line diff puts consecutive changed lines in one block; the block is
    /// split where the lines pair up, so two unrelated changes in a row read as
    /// two, and a plain insertion or deletion stays the gap it is.
    #[test]
    fn orchestration_conflicts_a_changed_block_splits_where_its_lines_pair_up() {
        // Two settings changed in a row, one of them deleted: the surviving
        // line pairs with its new text; the deleted one is a gap.
        assert_eq!(
            changes("debug = true\nverbose = false\n", "verbose = true\n").unwrap(),
            vec![
                Change {
                    base: span(0, 1),
                    other: Lines::gap(0),
                },
                Change {
                    base: span(1, 2),
                    other: span(0, 1),
                },
            ]
        );
        // One line changed, elsewhere in the file.
        assert_eq!(
            changes("alpha\nbeta\ngamma\n", "alpha\nBETA\ngamma\n").unwrap(),
            vec![Change {
                base: span(1, 2),
                other: span(1, 2),
            }]
        );
        // An insertion and a deletion are gaps on one side.
        assert_eq!(
            changes("a\nb\n", "a\nnew\nb\n").unwrap(),
            vec![Change {
                base: Lines::gap(1),
                other: span(1, 2),
            }]
        );
        assert_eq!(
            changes("a\nb\nc\n", "a\nc\n").unwrap(),
            vec![Change {
                base: span(1, 2),
                other: Lines::gap(1),
            }]
        );
        // Nothing in common is one block; too large a file is none.
        assert_eq!(
            changes("", "a\n").unwrap(),
            vec![Change {
                base: Lines::gap(0),
                other: span(0, 1),
            }]
        );
        assert!(changes(&"x\n".repeat(LINE_LIMIT + 1), "").is_none());
    }

    /// Ranges meet on a shared line, a gap strictly inside a range, or two gaps
    /// at one point — never at a shared edge.
    #[test]
    fn orchestration_conflicts_ranges_meet_only_where_they_share_lines() {
        assert!(meets(span(3, 6), span(5, 9)));
        assert!(!meets(span(3, 6), span(6, 9)), "edge to edge is apart");
        assert!(!meets(span(3, 6), span(0, 3)));
        assert!(meets(Lines::gap(4), span(3, 6)), "a gap inside a range");
        assert!(
            !meets(Lines::gap(3), span(3, 6)),
            "a gap at the edge is apart"
        );
        assert!(!meets(Lines::gap(6), span(3, 6)));
        assert!(meets(Lines::gap(4), Lines::gap(4)));
        assert!(!meets(Lines::gap(4), Lines::gap(5)));
        assert_eq!(span(4, 4).display(), "after line 4");
        assert_eq!(Lines::gap(0).display(), "the top of the file");
        assert_eq!(span(4, 5).display(), "line 5");
        assert_eq!(span(4, 7).display(), "lines 5–7");
    }

    /// The three cases: a whole-file write built on an old version is apart when
    /// it leaves the other side's change alone and overlapping when it would undo
    /// it; an edit whose text is gone is overlapping; one whose text is intact is
    /// apart; nothing is located for a text in neither version.
    #[test]
    fn orchestration_conflicts_a_stale_write_is_read_against_what_it_means_to_change() {
        let read = "port = 8080\ndebug = true\nlog = \"info\"\n";
        let disk = "port = 8080\nlog = \"info\"\n";
        // Stale content that would bring the setting back.
        assert_eq!(
            classify(
                read,
                disk,
                &Intent::Whole {
                    content: "port = 9090\ndebug = true\nlog = \"info\"\n".into(),
                },
            ),
            Some(Classification::Overlapping {
                region: Lines::gap(1),
            })
        );
        // Stale content that keeps the removal.
        assert_eq!(
            classify(
                read,
                disk,
                &Intent::Whole {
                    content: "port = 9090\nlog = \"info\"\n".into(),
                },
            ),
            Some(Classification::Apart)
        );
        // An edit whose text the removal took.
        let edit = |from: &str, to: &str| Intent::Replace {
            edits: vec![Edit {
                from: from.into(),
                to: to.into(),
            }],
        };
        assert_eq!(
            classify(read, disk, &edit("debug = true", "debug = false")),
            Some(Classification::Overlapping {
                region: Lines::gap(1),
            })
        );
        // An edit elsewhere.
        assert_eq!(
            classify(read, disk, &edit("port = 8080", "port = 9090")),
            Some(Classification::Apart)
        );
        // A text in neither version.
        assert_eq!(classify(read, disk, &edit("nothing here", "x")), None);
        // Too large to read.
        let long = "x\n".repeat(LINE_LIMIT + 1);
        assert_eq!(classify(&long, &long, &edit("x", "y")), None);
    }

    /// "Take mine" keeps the other side's changes outside the dispute — an
    /// adjacent line included — and wins where the two meet; two insertions at
    /// one point are both kept. A range carried over a later move follows its
    /// lines.
    #[test]
    fn orchestration_conflicts_taking_mine_keeps_the_changes_outside_the_dispute() {
        // The setting modified here, deleted there; the line next to it
        // changed there afterwards.
        assert_eq!(
            merge_mine(
                "debug = true\nverbose = false\n",
                "debug = false\nverbose = false\n",
                "verbose = true\n",
            ),
            Some("debug = false\nverbose = true\n".into())
        );
        // Two insertions at one point.
        assert_eq!(
            merge_mine("a\nc\n", "a\nmine\nc\n", "a\ntheirs\nc\n"),
            Some("a\ntheirs\nmine\nc\n".into())
        );
        // An unchanged intent changes nothing.
        assert_eq!(
            merge_mine("a\nb\n", "a\nb\n", "a\ntheirs\nb\n"),
            Some("a\ntheirs\nb\n".into())
        );
        // Carrying a range over a move: the lines shift, a deleted block is
        // the gap it left.
        assert_eq!(
            carry(span(2, 4), "a\nb\nc\nd\ne\n", "new\na\nb\nc\nd\ne\n"),
            Some(span(3, 5))
        );
        assert_eq!(
            carry(Lines::gap(2), "a\nb\nc\nd\n", "a\nb\nd\n"),
            Some(Lines::gap(2))
        );
        assert_eq!(
            carry(span(1, 2), "a\nb\nc\n", "a\nB\nc\n"),
            Some(span(1, 2))
        );
    }

    /// An intent is read off the call's arguments, in either edit form; another
    /// kind of call carries none.
    #[test]
    fn orchestration_conflicts_an_intent_is_read_off_the_call() {
        assert_eq!(
            Intent::of_call(
                "write",
                &serde_json::json!({ "path": "a.txt", "content": "text" }),
            ),
            Some(Intent::Whole {
                content: "text".into()
            })
        );
        assert_eq!(
            Intent::of_call(
                "edit",
                &serde_json::json!({ "path": "a.txt", "edits": [{ "oldText": "a", "newText": "b" }] }),
            ),
            Some(Intent::Replace {
                edits: vec![Edit {
                    from: "a".into(),
                    to: "b".into()
                }]
            })
        );
        assert_eq!(
            Intent::of_call(
                "edit",
                &serde_json::json!({ "path": "a.txt", "oldText": "a", "newText": "b" }),
            ),
            Some(Intent::Replace {
                edits: vec![Edit {
                    from: "a".into(),
                    to: "b".into()
                }]
            })
        );
        assert_eq!(
            Intent::of_call("edit", &serde_json::json!({ "path": "a.txt" })),
            None
        );
        assert_eq!(
            Intent::of_call("bash", &serde_json::json!({ "content": "x" })),
            None
        );
    }

    #[test]
    fn orchestration_conflicts_concurrent_mutations_do_not_lose_updates() {
        let space = Space::plain();
        let count = 16usize;
        std::thread::scope(|scope| {
            for index in 0..count {
                let conflicts = Arc::clone(&space.conflicts);
                let path = space.file(&format!("file-{index}.toml"));
                let root = space.root.clone();
                scope.spawn(move || {
                    let attempt = Attempt {
                        writer: task(&format!("task-{index}")),
                        run_id: format!("run-{index}"),
                        path,
                        root,
                        intent: Intent::Whole {
                            content: format!("line = {index}\n"),
                        },
                        disk: "line = 999\n".into(),
                    };
                    conflicts.record_overlap(&attempt, span(0, 1), "line = 0\n", None);
                });
            }
        });
        assert_eq!(space.conflicts.undecided().len(), count);
        let reopened = RootConflicts::open(&space.data, ROOT).unwrap();
        assert_eq!(reopened.undecided().len(), count);
    }

    #[tokio::test]
    async fn orchestration_conflicts_keep_theirs_does_not_block_a_new_run_with_the_same_intent() {
        let space = Space::plain();
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper) = (space.guard("remover"), space.guard("keeper"));
        for guard in [&remover, &keeper] {
            assert_eq!(read(guard, &settings).await, SETTINGS);
        }
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        let desired = "port = 8080\ndebug = false\nlog = \"info\"\n";
        rewrite(&keeper, &settings, "call-2", desired)
            .await
            .unwrap_err();
        let conflict = the_conflict(&space);
        assert_eq!(read(&keeper, &settings).await, WITHOUT);

        space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::KeepTheirs,
                None,
                "request-1",
            )
            .await
            .unwrap();

        // The refused run is still blocked for the exact same intent.
        let same_run = rewrite(&keeper, &settings, "call-3", desired)
            .await
            .unwrap_err();
        assert!(same_run.contains("The user ruled to keep"), "{same_run}");

        // A later run is not blocked even when it submits the exact same intent.
        let next = space.guard_on("keeper", "run-keeper-2");
        assert_eq!(read(&next, &settings).await, WITHOUT);
        rewrite(&next, &settings, "call-4", desired).await.unwrap();
        assert_eq!(disk(&settings), desired);
    }

    #[tokio::test]
    async fn orchestration_conflicts_failed_take_mine_apply_leaves_conflict_open() {
        let space = Space::plain();
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper) = (space.guard("remover"), space.guard("keeper"));
        for guard in [&remover, &keeper] {
            assert_eq!(read(guard, &settings).await, SETTINGS);
        }
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        edit(
            &keeper,
            &settings,
            "call-2",
            &[("debug = true", "debug = false")],
        )
        .await
        .unwrap_err();
        let conflict = the_conflict(&space);
        let ContentVersion::Present {
            hash: base_hash, ..
        } = &conflict.base
        else {
            panic!("expected present base version");
        };
        std::fs::remove_file(
            space
                .data
                .join("orchestration")
                .join(ROOT)
                .join("evidence")
                .join("objects")
                .join(base_hash),
        )
        .unwrap();
        let reopened = Arc::new(RootConflicts::open(&space.data, ROOT).unwrap());
        let error = reopened
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-1",
            )
            .await
            .unwrap_err();
        assert!(error.contains("kept no readable copy"), "{error}");
        let still_open = reopened.get(&conflict.id).unwrap();
        assert!(matches!(still_open.state, State::Open));
        assert_eq!(disk(&settings), WITHOUT);

        let (ruled, applied) = reopened
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::KeepTheirs,
                None,
                "request-2",
            )
            .await
            .unwrap();
        assert!(!applied);
        assert!(matches!(
            ruled.state,
            State::Ruled {
                ruling: Ruling::KeepTheirs,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn orchestration_conflicts_block_does_not_freeze_an_already_ruled_conflict() {
        let space = Space::plain();
        let settings = space.file("settings.toml");
        std::fs::write(&settings, SETTINGS).unwrap();
        let (remover, keeper) = (space.guard("remover"), space.guard("keeper"));
        for guard in [&remover, &keeper] {
            assert_eq!(read(guard, &settings).await, SETTINGS);
        }
        edit(&remover, &settings, "call-1", &[("debug = true\n", "")])
            .await
            .unwrap();
        let desired = "port = 8080\ndebug = false\nlog = \"info\"\n";
        rewrite(&keeper, &settings, "call-2", desired)
            .await
            .unwrap_err();
        let conflict = the_conflict(&space);
        space
            .conflicts
            .rule(
                &space.coordinator,
                "keeper",
                &conflict.id,
                Ruling::TakeMine,
                None,
                "request-1",
            )
            .await
            .unwrap();

        let attempt = Attempt {
            writer: task("keeper"),
            run_id: "run-keeper".into(),
            path: settings,
            root: space.root.clone(),
            intent: Intent::Whole {
                content: desired.into(),
            },
            disk: WITHOUT.into(),
        };
        assert!(space.conflicts.block(&attempt, &version(WITHOUT)).is_none());
        assert!(!space.conflicts.is_waiting(&conflict.id));
    }
}
