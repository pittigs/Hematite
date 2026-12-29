//! Connects the note sync in [`crate::note_sync`] with the files and the local index.

use crate::db::now_unix;
use crate::fs_utils::{atomic_write, normalize_safe_md_path, path_stem_str};
use crate::note_sync::{text_hash, Note, NoteStore};
use crate::{content_hash, read_note, trash, VaultEngine};
use anyhow::Result;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// How long a change made outside the app waits for an explanation by another device.
pub const EXTERNAL_EDIT_GRACE_SECS: i64 = 120;

#[derive(Debug, Default)]
pub struct NoteSyncReport {
    pub versions_scanned: usize,
    pub versions_applied: usize,
    /// Notes whose files were written or removed.
    pub changed: Vec<String>,
}

fn file_hash(text: Option<&str>) -> String {
    text.map(content_hash).unwrap_or_default()
}

/// Whether no other device offers the same yet.
fn is_news(note: &Note, remotes: &[Note]) -> bool {
    let version = note.version();
    remotes.iter().all(|r| r.version() != version)
}

impl VaultEngine {
    fn note_store(&self) -> NoteStore {
        NoteStore::new(&self.vault_path, self.sync.device_id())
    }

    pub fn set_external_edit_grace(&mut self, seconds: i64) {
        self.external_edit_grace = seconds;
    }

    /// Stores the note and publishes it if asked to. If publishing fails, the next sync run tries
    /// again.
    fn save_note(&self, note: &Note, file_hash: &str, publish: bool) -> Result<()> {
        let published = if publish {
            self.note_store().publish(note)
        } else {
            Ok(())
        };
        self.db
            .save_synced_note(note, file_hash, published.is_err())?;
        published
    }

    /// Runs the note sync without letting its problems get in the way of local work. Returns
    /// whether files changed.
    pub(crate) fn sync_notes_if_possible(&mut self) -> bool {
        match self.sync_notes() {
            Ok(report) => !report.changed.is_empty(),
            Err(err) => {
                eprintln!("Notiz-Sync fehlgeschlagen: {err:#}");
                // Files may have been written before the error.
                true
            }
        }
    }

    /// Loads the sync state of a note whose file contained `text` until now.
    fn open_note(&self, rel_path: &str, text: &str) -> Result<Note> {
        if let Some(mut note) = self.db.load_synced_note(rel_path)? {
            let known = self.db.synced_file_hash(rel_path)?.unwrap_or_default();
            if !known.is_empty() && known != content_hash(text) {
                note.found_on_disk(text, now_unix());
            }
            return Ok(note);
        }
        match Note::join(text, &self.note_store().remote_notes(rel_path), now_unix())? {
            Some(note) => Ok(note),
            None => Note::new(rel_path, text),
        }
    }

    /// Publishes an edit made in the app. `previous` is the text it was based on.
    pub(crate) fn publish_edit(
        &mut self,
        rel_path: &str,
        previous: Option<&str>,
        text: &str,
    ) -> Result<()> {
        let mut note = self.open_note(rel_path, previous.unwrap_or(""))?;
        note.missing = false;
        if note.pending.is_none() {
            let chain = note.edit_in_chain(text, self.edit_chains.remove(rel_path))?;
            note.remember();
            self.save_note(&note, &file_hash(Some(text)), true)?;
            self.edit_chains.insert(rel_path.to_string(), chain);
            Ok(())
        } else {
            note.edit_pending(text);
            // The next sync run compares the file with the other devices.
            self.save_note(&note, &file_hash(Some(text)), false)
        }
    }

    pub(crate) fn publish_deletion(
        &mut self,
        rel_path: &str,
        previous: &str,
        moved_to: Option<&str>,
    ) -> Result<()> {
        let mut note = self.open_note(rel_path, previous)?;
        note.missing = false;
        note.delete(moved_to)?;
        self.save_note(&note, "", true)
    }

    /// Integrates new versions from other devices and notices changes made outside the app.
    /// Expects an up-to-date index.
    pub(crate) fn sync_notes(&mut self) -> Result<NoteSyncReport> {
        let mut report = NoteSyncReport::default();
        // Notes to look at. Deletions come last, so a moved note already exists at its new place.
        let mut paths: BTreeMap<String, bool> = self
            .db
            .synced_notes_changed_on_disk()?
            .into_iter()
            .map(|path| (path, false))
            .collect();
        for file in self.note_store().remote_files() {
            report.versions_scanned += 1;
            let signature = fs::metadata(&file)
                .ok()
                .and_then(|m| Some((m.modified().ok()?, m.len())));
            if signature.is_some() && self.seen_remote_files.get(&file) == signature.as_ref() {
                continue;
            }
            // Unreadable files are tried again next time; the download may be incomplete.
            let Ok(theirs) = NoteStore::read(&file) else {
                continue;
            };
            *paths.entry(theirs.doc_path.clone()).or_default() |= theirs.is_deleted();
            if let Some(signature) = signature {
                self.seen_remote_files.insert(file, signature);
            }
        }
        if report.versions_scanned > 0 {
            if let Err(err) = self.note_store().announce() {
                eprintln!("Gerät konnte sich nicht anmelden: {err:#}");
            }
        }
        let mut ordered: Vec<(bool, String)> = paths
            .into_iter()
            .map(|(path, deleted)| (deleted, path))
            .collect();
        ordered.sort();
        for (_, path) in ordered {
            // A problem with one note must not stop the others.
            if let Err(err) = self.sync_note(&path, &mut report) {
                eprintln!("Sync von {path} fehlgeschlagen: {err:#}");
                self.seen_remote_files.clear();
            }
        }
        Ok(report)
    }

    fn sync_note(&mut self, rel_path: &str, report: &mut NoteSyncReport) -> Result<()> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        if clean_rel != rel_path {
            return Ok(());
        }
        let on_disk = read_note(&abs)?;
        let store = self.note_store();
        let remotes = store.remote_notes(rel_path);
        let is_tracked = self.db.synced_file_hash(rel_path)?.is_some();
        if !is_tracked && remotes.is_empty() {
            return Ok(());
        }

        let mut note = match &on_disk {
            Some(text) => {
                let mut note = self.open_note(rel_path, text)?;
                if is_tracked && note.pending.is_none() && note.is_deleted() {
                    note.found_on_disk(text, now_unix());
                }
                note.missing = false;
                note
            }
            None => match self.db.load_synced_note(rel_path)? {
                Some(mut note) => {
                    note.missing |= !note.is_deleted();
                    note.pending = None;
                    note
                }
                None => Note::join("", &remotes, now_unix())?
                    .map_or_else(|| Note::new(rel_path, ""), Ok)?,
            },
        };
        if on_disk.is_none() && !is_tracked {
            note.pending = None;
            report.versions_applied += 1;
        }

        let integrated = note.integrate_all(&remotes, now_unix(), self.external_edit_grace)?;
        if integrated > 0 {
            note.missing = false;
            report.versions_applied += integrated;
        }
        if note.missing {
            let withdrawn = store.withdraw(rel_path);
            self.db.save_synced_note(&note, "", withdrawn.is_err())?;
            return withdrawn;
        }
        let mut has_news = false;
        if let Some(text) = &on_disk {
            has_news = note
                .settle(
                    &remotes,
                    store.has_other_devices(),
                    now_unix(),
                    self.external_edit_grace,
                )?
                .has_news;
            if note.pending.is_some() {
                // The others may need the part that is clear to explain their own changes.
                let publish = (has_news || is_news(&note, &remotes)) && !store.is_published(&note);
                return self.save_note(&note, &content_hash(text), publish);
            }
        }

        // Never write over something that was saved a moment ago; the next run will see it.
        if read_note(&abs)? != on_disk {
            self.seen_remote_files.clear();
            return Ok(());
        }
        let wanted = (!note.is_deleted()).then(|| note.text());
        if self.write_note(&note, &abs, on_disk.as_deref(), wanted.as_deref())? {
            report.changed.push(rel_path.to_string());
        }
        if wanted.is_some() {
            note.remember();
        }
        // Somebody has to publish which version belongs to the text in the file. A device with the
        // same version may not have written it yet.
        has_news |= wanted
            .as_ref()
            .is_some_and(|text| !remotes.iter().any(|r| r.knows(&text_hash(text))));
        let publish = (has_news || is_news(&note, &remotes)) && !store.is_published(&note);
        self.save_note(&note, &file_hash(wanted.as_deref()), publish)
    }

    /// Replaces or removes the file. Returns whether it changed.
    fn write_note(
        &mut self,
        note: &Note,
        abs: &Path,
        on_disk: Option<&str>,
        wanted: Option<&str>,
    ) -> Result<bool> {
        if wanted == on_disk {
            return Ok(false);
        }
        let now = now_unix();
        if let Some(text) = on_disk {
            self.db
                .record_snapshot(&note.doc_path, &content_hash(text), text, now)?;
        }
        if let Some(text) = wanted {
            atomic_write(abs, text)?;
            self.db
                .record_snapshot(&note.doc_path, &content_hash(text), text, now)?;
            return Ok(true);
        }
        let was_moved = note.moved_to().is_some_and(|target| {
            normalize_safe_md_path(&self.vault_path, &target)
                .is_ok_and(|(rel, abs)| rel != note.doc_path && abs.is_file())
        });
        if was_moved {
            fs::remove_file(abs)?;
        } else {
            let title = path_stem_str(&note.doc_path);
            trash::move_to_trash(&self.vault_path, &note.doc_path, abs, &title)?;
        }
        Ok(true)
    }
}
