//! Syncs note contents through the shared vault folder.
//!
//! The text of every edited note is a [Loro](https://loro.dev) CRDT. Each device publishes its copy
//! in a file only it writes: `.sync/notes/<device>/<note>.json`. A cloud client can therefore never
//! cause conflicts there, and all devices reach the same text no matter in which order the files
//! arrive.
//!
//! The Markdown files travel through the same cloud folder, usually at a different time. A changed
//! file may thus be an edit from another program, or another device's text whose CRDT is still on its
//! way. Such a change stays [`Pending`] until this is clear, because applying the same text twice
//! would duplicate it.

use crate::assets::{decode_base64, encode_base64};
use crate::merge::{frontmatter_key, frontmatter_len, merge_texts, text_edits};
use anyhow::{anyhow, Result};
use loro::{
    ChangeMeta, CommitOptions, ExportMode, Frontiers, LoroDoc, LoroValue, VersionVector, ID,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

const MAX_RECENT: usize = 200;
const MAX_PENDING: usize = 50;

pub fn text_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..20].to_string()
}

fn number_from(parts: &[&[u8]]) -> u64 {
    let mut hasher = blake3::Hasher::new();
    for part in parts {
        hasher.update(&(part.len() as u64).to_le_bytes());
        hasher.update(part);
    }
    let bytes = hasher.finalize();
    // Loro reserves the highest number.
    u64::from_le_bytes(bytes.as_bytes()[..8].try_into().expect("8 bytes")) >> 1
}

/// A text the file had, and the CRDT version that belongs to it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnownText {
    #[serde(rename = "h")]
    hash: String,
    #[serde(rename = "v")]
    version: String,
}

/// The stored and published form of a note.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NoteRecord {
    pub doc_path: String,
    /// Hash of the text the history starts with. Only notes with the same start can be combined
    /// directly.
    pub root: String,
    /// The latest texts this device had in the file.
    pub recent: Vec<KnownText>,
    pub crdt: String,
}

/// A text the file had while the origin of a change was unclear.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Step {
    text: String,
    /// Not written by this app.
    external: bool,
}

/// Changes of the file that are not part of the CRDT yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    /// Version of the CRDT when the first change was found.
    before: String,
    /// Text of the file at that time.
    base: String,
    /// Oldest first.
    steps: Vec<Step>,
    since: i64,
}

/// What this device remembers about a note. Never leaves the device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalRecord {
    note: NoteRecord,
    pending: Option<Pending>,
    missing: bool,
    unrelated_since: Option<i64>,
}

#[derive(Debug, Default)]
pub struct Settled {
    /// Other devices do not know yet which version belongs to one of the texts.
    pub has_news: bool,
}

/// Edits of this device that directly follow each other.
pub struct EditChain {
    head: Frontiers,
    writer: u64,
    label: &'static str,
}

pub struct Note {
    pub doc_path: String,
    root: String,
    recent: Vec<KnownText>,
    doc: LoroDoc,
    pub pending: Option<Pending>,
    /// The file vanished without the app deleting it. That is not passed on to other devices, because
    /// the folder may just be incomplete.
    pub missing: bool,
    /// When a version was found that has nothing in common with ours, as far as known.
    pub unrelated_since: Option<i64>,
}

impl Note {
    /// Every device that starts with the same text gets the same CRDT.
    pub fn new(doc_path: &str, text: &str) -> Result<Self> {
        let doc = LoroDoc::new();
        doc.set_peer_id(Self::root_peer(&text_hash(text)))?;
        doc.get_text("text").insert(0, text)?;
        doc.commit();
        let mut note = Self {
            doc_path: doc_path.to_string(),
            root: text_hash(text),
            recent: Vec::new(),
            doc,
            pending: None,
            missing: false,
            unrelated_since: None,
        };
        note.remember();
        Ok(note)
    }

    fn root_peer(root: &str) -> u64 {
        number_from(&[b"root", root.as_bytes()])
    }

    fn from_record(record: NoteRecord) -> Result<Self> {
        let doc = LoroDoc::new();
        doc.import(&decode_base64(&record.crdt)?)?;
        Ok(Self {
            doc_path: record.doc_path,
            root: record.root,
            recent: record.recent,
            doc,
            pending: None,
            missing: false,
            unrelated_since: None,
        })
    }

    pub fn from_local(record: LocalRecord) -> Result<Self> {
        let mut note = Self::from_record(record.note)?;
        note.pending = record.pending;
        note.missing = record.missing;
        note.unrelated_since = record.unrelated_since;
        Ok(note)
    }

    fn to_record(&self) -> Result<NoteRecord> {
        Ok(NoteRecord {
            doc_path: self.doc_path.clone(),
            root: self.root.clone(),
            recent: self.recent.clone(),
            crdt: encode_base64(&self.doc.export(ExportMode::Snapshot)?),
        })
    }

    pub fn to_local(&self) -> Result<LocalRecord> {
        Ok(LocalRecord {
            note: self.to_record()?,
            pending: self.pending.clone(),
            missing: self.missing,
            unrelated_since: self.unrelated_since,
        })
    }

    /// Starts tracking a file with the given text that other devices already track.
    pub fn join(text: &str, remotes: &[Note], now: i64) -> Result<Option<Self>> {
        let Some(first) = remotes.first() else {
            return Ok(None);
        };
        let mut note = Self {
            doc_path: first.doc_path.clone(),
            root: first.root.clone(),
            recent: Vec::new(),
            doc: first.doc.fork(),
            pending: None,
            missing: false,
            unrelated_since: None,
        };
        if text != note.text() {
            let before = encode_version(&note.root_version());
            note.pending = Some(Pending {
                before,
                base: note.branch(&note.root_version())?.text(),
                steps: vec![Step {
                    text: text.to_string(),
                    external: true,
                }],
                since: now,
            });
        }
        Ok(Some(note))
    }

    fn root_version(&self) -> Frontiers {
        let peer = Self::root_peer(&self.root);
        match self.doc.oplog_vv().get(&peer) {
            Some(&len) if len > 0 => Frontiers::from(ID::new(peer, len - 1)),
            _ => Frontiers::default(),
        }
    }

    pub fn text(&self) -> String {
        self.doc.get_text("text").to_string()
    }

    fn meta(&self, key: &str) -> Option<String> {
        match self.doc.get_map("meta").get(key)?.get_deep_value() {
            LoroValue::String(value) if !value.is_empty() => Some(value.to_string()),
            _ => None,
        }
    }

    /// A deletion only counts for the text that was deleted, so parallel edits win.
    pub fn is_deleted(&self) -> bool {
        self.meta("deleted")
            .is_some_and(|hash| hash == text_hash(&self.text()))
    }

    pub fn moved_to(&self) -> Option<String> {
        self.meta("movedTo")
    }

    /// Records that the file now has the current text of the CRDT.
    pub fn remember(&mut self) {
        let text = KnownText {
            hash: text_hash(&self.text()),
            version: encode_version(&self.doc.oplog_frontiers()),
        };
        self.remember_all(vec![text]);
    }

    fn remember_all(&mut self, texts: Vec<KnownText>) {
        for text in texts {
            self.recent.retain(|known| known.hash != text.hash);
            self.recent.push(text);
        }
        self.recent
            .drain(..self.recent.len().saturating_sub(MAX_RECENT));
    }

    fn version_bytes(&self) -> Vec<u8> {
        let mut entries: Vec<(u64, i32)> =
            self.doc.oplog_vv().iter().map(|(p, c)| (*p, *c)).collect();
        entries.sort_unstable();
        entries
            .iter()
            .flat_map(|(peer, counter)| {
                let mut bytes = peer.to_le_bytes().to_vec();
                bytes.extend(counter.to_le_bytes());
                bytes
            })
            .collect()
    }

    pub fn version(&self) -> VersionVector {
        self.doc.oplog_vv()
    }

    /// Makes `text` the current text. The author is derived from the change itself, so devices
    /// which apply the same change to the same version produce the same operation.
    pub fn edit(&mut self, text: &str) -> Result<()> {
        let author = number_from(&[&self.version_bytes(), text.as_bytes()]);
        self.edit_as(author, "", text)
    }

    /// Like [`Self::edit`], but for many edits in a row: only the first one has an author of its
    /// own, because every author makes the history larger for good. `chain` must not be stored,
    /// as an author that continues from an older copy of the note would damage the history.
    pub fn edit_in_chain(&mut self, text: &str, chain: Option<EditChain>) -> Result<EditChain> {
        let chain = chain.filter(|chain| chain.head == self.doc.oplog_frontiers());
        let (writer, label) = match chain {
            Some(chain) => {
                self.edit_as(chain.writer, chain.label, text)?;
                (chain.writer, if chain.label == "a" { "b" } else { "a" })
            }
            None => {
                self.edit(text)?;
                (number_from(&[uuid::Uuid::new_v4().as_bytes()]), "a")
            }
        };
        Ok(EditChain {
            head: self.doc.oplog_frontiers(),
            writer,
            label,
        })
    }

    /// Loro joins consecutive edits of one author unless their labels differ, but
    /// [`Self::rebase_onto`] has to repeat them one by one.
    fn edit_as(&mut self, author: u64, label: &str, text: &str) -> Result<()> {
        let was_deleted = self.is_deleted();
        let current = self.text();
        if current == text && !was_deleted {
            return Ok(());
        }
        self.doc.set_peer_id(author)?;
        let target = self.doc.get_text("text");
        for edit in text_edits(&current, text).iter().rev() {
            if edit.delete > 0 {
                target.delete(edit.at, edit.delete)?;
            }
            if !edit.insert.is_empty() {
                target.insert(edit.at, &edit.insert)?;
            }
        }
        if was_deleted {
            self.doc.get_map("meta").insert("deleted", "")?;
        }
        self.doc.commit_with(CommitOptions::new().commit_msg(label));
        Ok(())
    }

    pub fn delete(&mut self, moved_to: Option<&str>) -> Result<()> {
        let hash = text_hash(&self.text());
        let target = moved_to.unwrap_or("");
        let author = number_from(&[&self.version_bytes(), b"delete", target.as_bytes()]);
        self.doc.set_peer_id(author)?;
        let meta = self.doc.get_map("meta");
        meta.insert("deleted", hash)?;
        meta.insert("movedTo", target)?;
        self.doc.commit();
        self.pending = None;
        Ok(())
    }

    /// Integrates the versions of all other devices. Returns how many had something new.
    pub fn integrate_all(&mut self, remotes: &[Note], now: i64, grace: i64) -> Result<usize> {
        let mut count = 0;
        let mut open: Vec<&Note> = remotes.iter().collect();
        // Every integrated version can reveal how the others are related.
        while let Some(next) = open
            .iter()
            .position(|r| r.root == self.root)
            .or_else(|| open.iter().position(|r| r.knows(&self.root)))
        {
            count += usize::from(self.integrate(open.remove(next))?);
        }
        open.retain(|r| !self.knows(&r.root));
        if open.is_empty() {
            self.unrelated_since = None;
        } else if now.saturating_sub(*self.unrelated_since.get_or_insert(now)) >= grace {
            for theirs in open {
                count += usize::from(self.integrate(theirs)?);
            }
            self.unrelated_since = None;
        }
        Ok(count)
    }

    /// Integrates everything another device knows. Returns whether something was new.
    pub fn integrate(&mut self, theirs: &Note) -> Result<bool> {
        let before = self.version();
        let ours = self.text();
        if theirs.root == self.root {
            self.doc
                .import(&theirs.doc.export(ExportMode::updates(&before))?)?;
            if self.version() == before {
                return Ok(false);
            }
        } else if theirs.knows(&self.root) && (!self.knows(&theirs.root) || theirs.root < self.root)
        {
            // Our history starts in the middle of theirs, because the file arrived before it.
            let start = theirs
                .recent
                .iter()
                .find(|known| known.hash == self.root)
                .map(|known| decode_version(&known.version))
                .ok_or_else(|| anyhow!("Gemeinsame Version fehlt"))??;
            self.rebase_onto(theirs.doc.fork(), &theirs.root, start)?;
        } else if !self.knows(&theirs.root) && theirs.root < self.root {
            // Both devices created the note on their own. Everyone continues with the same one of
            // the two and adds the lines that are missing there.
            let was_deleted = self.is_deleted();
            self.doc = theirs.doc.fork();
            self.root = theirs.root.clone();
            if was_deleted {
                self.recent.clear();
                self.pending = None;
            } else {
                self.edit(&merge_texts("", &theirs.text(), &ours))?;
                // Our previous texts are all contained in this version.
                let version = encode_version(&self.doc.oplog_frontiers());
                for known in &mut self.recent {
                    known.version = version.clone();
                }
                if let Some(pending) = &mut self.pending {
                    pending.before = version;
                }
            }
        } else {
            // They will switch to our version as soon as they see it.
            return Ok(false);
        }
        let mut known = theirs.recent.clone();
        known.append(&mut self.recent);
        self.remember_all(known);
        let merged = self.text();
        let cleaned = remove_contradictions(&merged, [&ours, &theirs.text()]);
        if cleaned != merged && !self.is_deleted() {
            self.edit(&cleaned)?;
        }
        Ok(true)
    }

    pub fn knows(&self, hash: &str) -> bool {
        self.recent.iter().any(|known| known.hash == hash)
    }

    /// Repeats our whole history in `doc`, which starts with `root`. `start` is the version there
    /// that contains the text our history starts with. Every device that does this gets the same
    /// operations.
    fn rebase_onto(&mut self, doc: LoroDoc, root: &str, start: Frontiers) -> Result<()> {
        let mut changes: Vec<ChangeMeta> = Vec::new();
        let heads: Vec<ID> = self.doc.oplog_frontiers().iter().collect();
        self.doc.travel_change_ancestors(&heads, &mut |change| {
            changes.push(change);
            ControlFlow::Continue(())
        })?;
        changes.sort_by_key(|change| (change.lamport, change.id.peer));

        let root_peer = Self::root_peer(&self.root);
        // The new version for the last operation of every edit.
        let mut moved: HashMap<ID, Frontiers> = HashMap::new();
        let translate = |moved: &HashMap<ID, Frontiers>, version: &Frontiers| -> Frontiers {
            let mut result = Frontiers::default();
            for id in version.iter() {
                for new in moved.get(&id).unwrap_or(&start).iter() {
                    result.push(new);
                }
            }
            if result.is_empty() {
                start.clone()
            } else {
                result
            }
        };
        let target = Self {
            doc_path: self.doc_path.clone(),
            root: root.to_string(),
            recent: Vec::new(),
            doc,
            pending: None,
            missing: false,
            unrelated_since: None,
        };
        for change in changes.iter().filter(|change| change.id.peer != root_peer) {
            let end = ID::new(change.id.peer, change.id.counter + change.len as i32 - 1);
            let old = self.branch(&Frontiers::from(end))?;
            let parents = translate(&moved, &change.deps);
            let mut branch = target.branch(&target.minimal(&parents)?)?;
            let base = self.branch(&change.deps)?.text();
            branch.edit(&merge_texts(&base, &branch.text(), &old.text()))?;
            if old.is_deleted() {
                branch.delete(old.moved_to().as_deref())?;
            }
            moved.insert(end, branch.doc.oplog_frontiers());
            target
                .doc
                .import(&branch.doc.export(ExportMode::updates(&target.version()))?)?;
        }

        for known in &mut self.recent {
            let version = translate(&moved, &decode_version(&known.version)?);
            known.version = encode_version(&target.minimal(&version)?);
        }
        if let Some(pending) = &mut self.pending {
            let version = translate(&moved, &decode_version(&pending.before)?);
            pending.before = encode_version(&target.minimal(&version)?);
        }
        self.root = target.root;
        self.doc = target.doc;
        Ok(())
    }

    /// Notes a change that was found in the file.
    pub fn found_on_disk(&mut self, text: &str, now: i64) {
        let before = encode_version(&self.doc.oplog_frontiers());
        let base = self.text();
        self.pending.get_or_insert(Pending {
            before,
            base,
            steps: Vec::new(),
            since: now,
        });
        self.push_step(text, true);
    }

    /// Notes an edit in the app that builds on pending changes.
    pub fn edit_pending(&mut self, text: &str) {
        self.push_step(text, false);
    }

    fn push_step(&mut self, text: &str, external: bool) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        pending.steps.push(Step {
            text: text.to_string(),
            external,
        });
        if pending.steps.len() > MAX_PENDING {
            // An edit is contained in the edit that follows it.
            let steps = &pending.steps;
            let dispensable = (0..steps.len() - 1)
                .find(|&i| !steps[i].external && !steps[i + 1].external)
                .unwrap_or(0);
            pending.steps.remove(dispensable);
        }
    }

    /// Applies pending changes whose origin is clear by now: either another device published the
    /// text, or nobody did for `grace` seconds. Everything before the first unclear change is
    /// applied at once, because other devices may be waiting for exactly that.
    /// `is_shared` tells whether other devices use the vault at all.
    pub fn settle(
        &mut self,
        remotes: &[Note],
        is_shared: bool,
        now: i64,
        grace: i64,
    ) -> Result<Settled> {
        let Some(mut pending) = self.pending.clone() else {
            return Ok(Settled::default());
        };
        // An older text of our own is a file another device wrote late, so it must not undo what
        // was written since. Without other devices, somebody really restored it.
        let origin_of = |step: &Step| {
            let hash = text_hash(&step.text);
            let ours = (step.external && is_shared).then_some(&self.recent);
            remotes
                .iter()
                .filter(|r| r.root == self.root)
                .flat_map(|r| &r.recent)
                .chain(ours.into_iter().flatten())
                .find(|known| known.hash == hash)
                .map(|known| known.version.clone())
        };
        let origins: Vec<Option<String>> = pending.steps.iter().map(origin_of).collect();
        let is_overdue = now.saturating_sub(pending.since) >= grace;
        let clear = pending
            .steps
            .iter()
            .zip(&origins)
            .take_while(|(step, origin)| is_overdue || !step.external || origin.is_some())
            .count();
        if clear == 0 && !pending.steps.is_empty() {
            return Ok(Settled::default());
        }

        // Repeat every change on the version it was made on and let the CRDT combine the rest.
        let mut branch = self.branch(&decode_version(&pending.before)?)?;
        let mut previous = pending.base;
        let mut was_put_back = false;
        let mut known = Vec::new();
        for (step, origin) in pending.steps.drain(..clear).zip(origins) {
            was_put_back = origin.is_none();
            if let Some(version) = origin {
                self.integrate(&branch)?;
                branch = self.branch(&decode_version(&version)?)?;
            } else {
                // The version can contain more than the file did, if histories were combined.
                branch.edit(&merge_texts(&previous, &branch.text(), &step.text))?;
            }
            known.push(KnownText {
                hash: text_hash(&step.text),
                version: encode_version(&branch.doc.oplog_frontiers()),
            });
            previous = step.text;
        }
        self.integrate(&branch)?;
        let has_news = known
            .iter()
            .any(|new| !remotes.iter().any(|r| r.knows(&new.hash)));
        self.remember_all(known);
        if was_put_back && self.is_deleted() {
            self.edit(&self.text())?;
        }
        self.pending = (!pending.steps.is_empty()).then(|| Pending {
            before: encode_version(&branch.doc.oplog_frontiers()),
            base: previous,
            steps: pending.steps,
            since: now,
        });
        Ok(Settled { has_news })
    }

    fn minimal(&self, version: &Frontiers) -> Result<Frontiers> {
        self.doc
            .minimize_frontiers(version)
            .map_err(|id| anyhow!("Unbekannte Version {id:?}"))
    }

    fn branch(&self, version: &Frontiers) -> Result<Self> {
        Ok(Self {
            doc_path: self.doc_path.clone(),
            root: self.root.clone(),
            recent: Vec::new(),
            doc: self.doc.fork_at(version)?,
            pending: None,
            missing: false,
            unrelated_since: None,
        })
    }
}

fn decode_version(version: &str) -> Result<Frontiers> {
    Ok(Frontiers::decode(&decode_base64(version)?)?)
}

fn encode_version(version: &Frontiers) -> String {
    encode_base64(&version.encode())
}

/// Parallel edits can leave two checkboxes in a task or two values for a property. Keeps the last
/// one, but leaves everything alone that one of the merged `sides` already contained. This only
/// deletes text, so several devices may do it at the same time.
fn remove_contradictions(text: &str, sides: [&str; 2]) -> String {
    let lines_of =
        |text: &str| -> Vec<String> { text.split_inclusive('\n').map(str::to_string).collect() };
    let sides = sides.map(lines_of);
    let is_checkbox = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 3 && b[0] == b'[' && b" xX/-".contains(&b[1]) && b[2] == b']'
    };
    let mut lines = lines_of(text);
    for line in &mut lines {
        let start = line.len() - line.trim_start().len();
        let Some(rest) = ["- ", "* ", "+ "]
            .iter()
            .find_map(|marker| line[start..].strip_prefix(marker))
        else {
            continue;
        };
        let mut kept = rest;
        while is_checkbox(kept) && is_checkbox(&kept[3..]) {
            kept = &kept[3..];
        }
        if kept.len() < rest.len() && !sides.iter().any(|side| side.contains(line)) {
            *line = format!("{}{}", &line[..start + 2], kept);
        }
    }

    let keys_of = |lines: &[String]| -> Vec<Option<String>> {
        lines[..frontmatter_len(lines)]
            .iter()
            .map(|line| frontmatter_key(line).map(str::to_string))
            .collect()
    };
    let side_keys = sides.map(|side| keys_of(&side));
    let keys = keys_of(&lines);
    let mut dropping = false;
    for (i, key) in keys.iter().enumerate() {
        if key.is_some() {
            let was_repeated = side_keys
                .iter()
                .any(|side| side.iter().filter(|k| *k == key).count() > 1);
            dropping = keys[i + 1..].contains(key) && !was_repeated;
        }
        if dropping {
            lines[i].clear();
        }
    }
    lines.concat()
}

/// The published notes inside a vault.
pub struct NoteStore {
    root: PathBuf,
    device_id: String,
}

impl NoteStore {
    pub fn new(vault_path: &Path, device_id: &str) -> Self {
        Self {
            root: vault_path.join(".sync").join("notes"),
            device_id: device_id.to_string(),
        }
    }

    fn file_name(doc_path: &str) -> String {
        format!("{}.json", text_hash(doc_path))
    }

    fn own_path(&self, doc_path: &str) -> PathBuf {
        self.root
            .join(&self.device_id)
            .join(Self::file_name(doc_path))
    }

    pub fn publish(&self, note: &Note) -> Result<()> {
        let json = serde_json::to_string(&note.to_record()?)?;
        crate::fs_utils::atomic_write(&self.own_path(&note.doc_path), json)
    }

    /// Whether the own file already contains exactly this. Writing it again would wake up the file
    /// watcher and the cloud client for nothing.
    pub fn is_published(&self, note: &Note) -> bool {
        Self::read(&self.own_path(&note.doc_path)).is_ok_and(|own| {
            own.root == note.root && own.recent == note.recent && own.version() == note.version()
        })
    }

    pub fn withdraw(&self, doc_path: &str) -> Result<()> {
        match fs::remove_file(self.own_path(doc_path)) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }

    fn remote_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = fs::read_dir(&self.root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name() != self.device_id.as_str())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();
        dirs
    }

    pub fn has_other_devices(&self) -> bool {
        !self.remote_dirs().is_empty()
    }

    /// Lets the other devices know that this one exists, even if it has nothing to publish.
    pub fn announce(&self) -> Result<()> {
        let marker = self.root.join(&self.device_id).join("device");
        if marker.exists() {
            return Ok(());
        }
        crate::fs_utils::atomic_write(&marker, &self.device_id)
    }

    /// Files published by other devices.
    pub fn remote_files(&self) -> Vec<PathBuf> {
        let mut files: Vec<PathBuf> = self
            .remote_dirs()
            .iter()
            .filter_map(|dir| fs::read_dir(dir).ok())
            .flat_map(|entries| entries.flatten().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        files.sort();
        files
    }

    /// Fails for incomplete downloads and for conflict copies of the file itself.
    pub fn read(path: &Path) -> Result<Note> {
        let record: NoteRecord = serde_json::from_str(&fs::read_to_string(path)?)?;
        if path.file_name() != Some(Self::file_name(&record.doc_path).as_ref()) {
            return Err(anyhow!("{} gehört nicht zu dieser Notiz", path.display()));
        }
        Note::from_record(record)
    }

    /// Versions of the other devices, in the same order on every device.
    pub fn remote_notes(&self, doc_path: &str) -> Vec<Note> {
        let name = Self::file_name(doc_path);
        let mut notes: Vec<Note> = self
            .remote_dirs()
            .iter()
            .filter_map(|dir| Self::read(&dir.join(&name)).ok())
            .collect();
        notes.sort_by(|a, b| a.root.cmp(&b.root));
        notes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fork(note: &Note, text: &str) -> Note {
        let mut copy = Note::from_record(note.to_record().unwrap()).unwrap();
        copy.edit(text).unwrap();
        copy
    }

    #[test]
    fn parallel_edits_of_one_value_leave_one_value() {
        let base = Note::new("a.md", "---\nk: 1\nz: 1\n---\n- [ ] t\n").unwrap();
        let mut a = fork(&base, "---\nk: 2\nz: 1\n---\n- [x] t\n");
        let mut b = fork(&base, "---\nk: 3\nz: 1\n---\n- [/] t\n");
        let theirs = fork(&b, &b.text());
        b.integrate(&a).unwrap();
        a.integrate(&theirs).unwrap();
        assert_eq!(a.text(), b.text());
        let text = a.text();
        assert_eq!(text.matches("k: ").count(), 1, "{text}");
        assert!(
            text.ends_with("- [x] t\n") || text.ends_with("- [/] t\n"),
            "{text}"
        );
    }

    #[test]
    fn cleaning_up_keeps_text_that_only_looks_repeated() {
        // Prose below a horizontal rule is no YAML header.
        let prose = "---\nFazit: a\n\nEin Satz.\nFazit: b\n---\nEnde\n";
        assert_eq!(remove_contradictions(prose, ["", ""]), prose);
        // Whatever somebody wrote that way stays.
        let written = "---\nk: 1\nk: 2\n---\n- [ ][x] t\n";
        assert_eq!(remove_contradictions(written, [written, ""]), written);
        assert_eq!(remove_contradictions(written, ["", written]), written);
        assert_eq!(
            remove_contradictions(written, ["", ""]),
            "---\nk: 2\n---\n- [x] t\n"
        );

        let base = Note::new("a.md", prose).unwrap();
        let mut a = fork(&base, &prose.replace("Satz", "neuer Satz"));
        let b = fork(&base, &prose.replace("Ende", "Ende B"));
        a.integrate(&b).unwrap();
        assert_eq!(
            a.text(),
            prose
                .replace("Satz", "neuer Satz")
                .replace("Ende", "Ende B")
        );
    }

    #[test]
    fn the_same_change_on_two_devices_counts_once() {
        let base = Note::new("a.md", "eins\n").unwrap();
        let mut a = fork(&base, "eins\nzwei\n");
        let b = fork(&base, "eins\nzwei\n");
        assert!(!a.integrate(&b).unwrap());
        assert_eq!(a.text(), "eins\nzwei\n");
    }

    #[test]
    fn many_edits_in_a_row_stay_small_and_separate() {
        let mut note = Note::new("a.md", "").unwrap();
        let (mut text, mut chain) = (String::new(), None);
        for i in 0..200 {
            text.push_str(&format!("w{i} "));
            // The app loads the note again for every edit.
            note = Note::from_record(note.to_record().unwrap()).unwrap();
            chain = Some(note.edit_in_chain(&text, chain).unwrap());
            note.remember();
        }
        assert_eq!(note.version().len(), 2, "authors: first edit and chain");

        // Another device already had one of the texts under a different history.
        let middle: String = (0..100).map(|i| format!("w{i} ")).collect();
        let mut theirs = Note::new("a.md", "andere\n").unwrap();
        theirs.edit(&middle).unwrap();
        let version = encode_version(&theirs.doc.oplog_frontiers());
        theirs.edit(&format!("{middle}\nzusatz\n")).unwrap();
        let mut late = Note::new("a.md", &middle).unwrap();
        let (mut text, mut chain) = (middle.clone(), None);
        for i in 100..150 {
            text.push_str(&format!("w{i} "));
            chain = Some(late.edit_in_chain(&text, chain).unwrap());
        }
        // A device that saw only a part must arrive at the same operations.
        let mut partial = Note::new("a.md", &middle).unwrap();
        partial
            .doc
            .import(&late.doc.export(ExportMode::all_updates()).unwrap())
            .unwrap();
        partial.edit(&format!("{text}ende ")).unwrap();
        theirs.recent = vec![KnownText {
            hash: text_hash(&middle),
            version,
        }];
        late.integrate(&theirs).unwrap();
        partial.integrate(&theirs).unwrap();
        partial.integrate(&late).unwrap();
        for i in 0..150 {
            assert_eq!(partial.text().matches(&format!("w{i} ")).count(), 1, "w{i}");
        }
        assert!(partial.text().contains("zusatz") && partial.text().contains("ende"));
    }

    #[test]
    fn independently_created_notes_are_combined() {
        let mut a = Note::new("a.md", "# Tag\n\nvon A\n").unwrap();
        let mut b = Note::new("a.md", "# Tag\n\nvon B\n").unwrap();
        for _ in 0..2 {
            let theirs = fork(&b, &b.text());
            b.integrate(&a).unwrap();
            a.integrate(&theirs).unwrap();
        }
        assert_eq!(a.text(), b.text());
        assert_eq!(a.text().matches("# Tag").count(), 1);
        assert!(a.text().contains("von A") && a.text().contains("von B"));
    }
}
