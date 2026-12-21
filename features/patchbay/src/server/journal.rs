//! The change journal: every change the engine made for a client, newest
//! last, with the inverse ops that revert it.
//!
//! A bounded ring ([`CAPACITY`] entries) persisted as `journal.json`
//! beside the config, so `patchbay history` / `undo` survive a restart.
//! Ids only ever grow (the next id is persisted too), so an id a person
//! read off `history` keeps meaning the same entry until it falls off
//! the ring.
//!
//! The selection logic (which entries an undo reverts) is pure and
//! tested here; the skin that plans and executes inverses is
//! `server::changes`.

use std::collections::VecDeque;
use std::path::PathBuf;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::proto::{ChangeOp, JournalEntry, UndoTarget};

/// Entries kept; older ones fall off.
pub(crate) const CAPACITY: usize = 500;

/// What the file holds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Ring {
    /// The id the next entry gets (ids start at 1).
    pub next_id: u64,
    /// Oldest first.
    pub entries: VecDeque<JournalEntry>,
}

/// An entry about to be recorded (the journal assigns the id).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct NewEntry {
    pub at: u64,
    pub origin: String,
    pub summary: String,
    pub changes: Vec<String>,
    pub inverse: Vec<ChangeOp>,
    pub undoes: Vec<u64>,
}

impl Ring {
    /// Append `entry`, dropping the oldest past `capacity`; marks the
    /// entries it undoes. Returns its id.
    pub(crate) fn push(&mut self, entry: NewEntry, capacity: usize) -> u64 {
        let id = self.next_id.max(1);
        self.next_id = id.saturating_add(1);
        for e in &mut self.entries {
            if entry.undoes.contains(&e.id) {
                e.undone_by = id;
            }
        }
        self.entries.push_back(JournalEntry {
            id,
            at: entry.at,
            origin: entry.origin,
            summary: entry.summary,
            changes: entry.changes,
            inverse: entry.inverse,
            undoes: entry.undoes,
            undone_by: 0,
        });
        while self.entries.len() > capacity {
            self.entries.pop_front();
        }
        id
    }

    /// The newest `limit` entries, newest first (0 = all).
    #[must_use]
    pub(crate) fn newest(&self, limit: usize) -> Vec<JournalEntry> {
        let take = if limit == 0 { usize::MAX } else { limit };
        self.entries.iter().rev().take(take).cloned().collect()
    }

    /// The entries `target` reverts, newest first: only entries still in
    /// effect, never an undo entry itself (so two undos step back twice
    /// instead of redoing).
    ///
    /// # Errors
    ///
    /// Why nothing can be undone: the journal has no such entries, the
    /// id fell off the ring, or it was already undone.
    pub(crate) fn select(&self, target: UndoTarget) -> Result<Vec<JournalEntry>, String> {
        let live = || {
            self.entries
                .iter()
                .rev()
                .filter(|e| e.undone_by == 0 && e.undoes.is_empty())
        };
        let picked: Vec<JournalEntry> = match target {
            UndoTarget::Last(n) => live()
                .take(usize::try_from(n.max(1)).unwrap_or(usize::MAX))
                .cloned()
                .collect(),
            UndoTarget::To(id) => {
                let Some(entry) = self.entries.iter().find(|e| e.id == id) else {
                    return Err(format!(
                        "no journal entry #{id} (the journal keeps the last {CAPACITY})"
                    ));
                };
                if entry.undone_by != 0 {
                    return Err(format!(
                        "entry #{id} was already undone by #{}",
                        entry.undone_by
                    ));
                }
                if !entry.undoes.is_empty() {
                    return Err(format!("entry #{id} is itself an undo"));
                }
                live().take_while(|e| e.id >= id).cloned().collect()
            }
        };
        if picked.is_empty() {
            return Err("nothing to undo".to_owned());
        }
        Ok(picked)
    }
}

/// The journal file beside the config at `config`.
#[must_use]
pub(crate) fn path_beside(config: &std::path::Path) -> PathBuf {
    config.with_file_name("journal.json")
}

/// The persisted journal.
pub(crate) struct Journal {
    path: PathBuf,
    ring: Mutex<Ring>,
}

impl Journal {
    /// Open the journal at `path`; a missing or unreadable file starts an
    /// empty one (the journal is a convenience, never a reason not to
    /// run), and an unreadable one is kept aside rather than overwritten.
    pub(crate) fn open_at(path: PathBuf) -> Self {
        let ring = std::fs::read_to_string(&path).map_or_else(
            |_| Ring::default(),
            |text| {
                serde_json::from_str(&text).unwrap_or_else(|e| {
                    let aside = path.with_extension("json.bad");
                    tracing::warn!(
                        path = %path.display(),
                        "journal unreadable ({e}); moved to {} and starting empty",
                        aside.display()
                    );
                    drop(std::fs::rename(&path, &aside));
                    Ring::default()
                })
            },
        );
        Self {
            path,
            ring: Mutex::new(ring),
        }
    }

    /// Record `entry`; returns its id.
    pub(crate) fn record(&self, entry: NewEntry) -> u64 {
        let mut ring = self.ring.lock();
        let id = ring.push(entry, CAPACITY);
        // Persisted under the lock on purpose: two changes recorded at
        // once must reach the file in id order.
        self.persist(&ring);
        drop(ring);
        id
    }

    pub(crate) fn newest(&self, limit: usize) -> Vec<JournalEntry> {
        self.ring.lock().newest(limit)
    }

    /// See [`Ring::select`].
    ///
    /// # Errors
    ///
    /// Why nothing can be undone.
    pub(crate) fn select(&self, target: UndoTarget) -> Result<Vec<JournalEntry>, String> {
        self.ring.lock().select(target)
    }

    /// Write atomically (temp file, then rename). Best-effort: a journal
    /// that can't be written must never fail the change it records.
    fn persist(&self, ring: &Ring) {
        if let Some(dir) = self.path.parent() {
            drop(std::fs::create_dir_all(dir));
        }
        let text = match serde_json::to_string(ring) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("journal serialize failed: {e}");
                return;
            }
        };
        let tmp = self.path.with_extension("json.tmp");
        if let Err(e) = std::fs::write(&tmp, text).and_then(|()| std::fs::rename(&tmp, &self.path))
        {
            tracing::warn!(path = %self.path.display(), "journal write failed: {e}");
            drop(std::fs::remove_file(&tmp));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(summary: &str) -> NewEntry {
        NewEntry {
            at: 0,
            origin: "test".into(),
            summary: summary.into(),
            changes: Vec::new(),
            inverse: vec![ChangeOp::ForceQuantum { frames: 0 }],
            undoes: Vec::new(),
        }
    }

    fn ring_of(n: usize) -> Ring {
        let mut r = Ring::default();
        for i in 0..n {
            r.push(entry(&format!("c{i}")), CAPACITY);
        }
        r
    }

    #[test]
    fn the_ring_keeps_the_newest_and_ids_keep_growing() {
        let mut r = Ring::default();
        for i in 0..7 {
            r.push(entry(&format!("c{i}")), 5);
        }
        assert_eq!(r.entries.len(), 5);
        assert_eq!(r.entries.front().map(|e| e.id), Some(3));
        assert_eq!(r.newest(2).iter().map(|e| e.id).collect::<Vec<_>>(), [7, 6]);
        assert_eq!(r.push(entry("next"), 5), 8);
    }

    #[test]
    fn undo_last_steps_back_past_undo_entries_instead_of_redoing() {
        let mut r = ring_of(3);
        let first = r.select(UndoTarget::Last(1)).expect("undoable");
        assert_eq!(first[0].id, 3);
        r.push(
            NewEntry {
                undoes: vec![3],
                ..entry("undo #3")
            },
            CAPACITY,
        );
        let second = r.select(UndoTarget::Last(1)).expect("undoable");
        assert_eq!(second[0].id, 2, "the undo entry and #3 are skipped");
        assert_eq!(r.entries[2].undone_by, 4);
    }

    #[test]
    fn undo_to_takes_every_live_entry_from_the_id_newest_first() {
        let mut r = ring_of(4);
        r.push(
            NewEntry {
                undoes: vec![3],
                ..entry("undo #3")
            },
            CAPACITY,
        );
        let picked = r.select(UndoTarget::To(2)).expect("undoable");
        assert_eq!(picked.iter().map(|e| e.id).collect::<Vec<_>>(), [4, 2]);
    }

    #[test]
    fn undo_explains_what_it_cannot_do() {
        let mut r = ring_of(2);
        r.push(
            NewEntry {
                undoes: vec![2],
                ..entry("undo #2")
            },
            CAPACITY,
        );
        assert!(
            r.select(UndoTarget::To(99))
                .unwrap_err()
                .contains("no journal entry #99")
        );
        assert!(
            r.select(UndoTarget::To(2))
                .unwrap_err()
                .contains("already undone by #3")
        );
        assert!(
            r.select(UndoTarget::To(3))
                .unwrap_err()
                .contains("itself an undo")
        );
        assert_eq!(
            Ring::default().select(UndoTarget::Last(1)).unwrap_err(),
            "nothing to undo"
        );
    }

    #[test]
    fn the_journal_survives_a_reopen() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.json");
        let j = Journal::open_at(path.clone());
        assert_eq!(j.record(entry("a")), 1);
        assert_eq!(j.record(entry("b")), 2);
        let reopened = Journal::open_at(path);
        assert_eq!(reopened.newest(0).len(), 2);
        assert_eq!(reopened.record(entry("c")), 3);
    }

    #[test]
    fn an_unreadable_journal_is_set_aside_not_overwritten() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("journal.json");
        std::fs::write(&path, "{not json").expect("write");
        let j = Journal::open_at(path.clone());
        assert!(j.newest(0).is_empty());
        assert!(path.with_extension("json.bad").exists());
    }
}
