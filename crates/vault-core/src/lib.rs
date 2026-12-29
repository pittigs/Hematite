pub mod assets;
pub mod canvas;
pub mod db;
pub mod demo;
pub mod engine_sync;
pub mod frontmatter;
pub mod fs_utils;
pub mod graph;
pub mod merge;
pub mod model;
pub mod note_sync;
pub mod parser;
pub mod recurrence;
pub mod rewrite;
pub mod sync;
pub mod trash;
pub mod watcher;

pub use crate::frontmatter::rewrite_wiki_links_in_markdown;
pub use crate::recurrence::compute_next_recurrence_date;

use crate::canvas::{
    create_canvas as create_canvas_file, delete_canvas as delete_canvas_file, list_canvas_files,
    load_canvas, save_canvas,
};
use crate::db::{find_unlinked_word_boundary_match, now_unix, Database};
use crate::demo::seed_demo_vault;
use crate::frontmatter::upsert_frontmatter_property;
use crate::fs_utils::{
    atomic_write, normalize_safe_md_path, path_stem_str, resolve_safe_vault_path,
};
use crate::graph::{build_graph_snapshot, find_shortest_path};
use crate::model::{
    BacklinkItem, BenchmarkReport, Block, BlockLookup, CanvasData, DatabaseQuery,
    DatabaseQueryResult, Document, DocumentSnapshot, DocumentSummary, DocumentWithBlocks,
    GraphPathResult, GraphSnapshot, IndexStats, OptimizeReport, SearchResponse, SyncApplyReport,
    SyncCompactReport, SyncMergeReport, SyncOperationKind, SyncStatus, TaskStatus, TaskViewItem,
    TrashItem, UnlinkedMention, VaultAnalytics, VaultOverview,
};
use crate::parser::serialize_document_to_markdown;
use crate::recurrence::build_next_recurring_task_block;
use crate::rewrite::merge_blocks_into_markdown;
use crate::sync::{load_or_create_device_id, CrdtSyncEngine};
use anyhow::{anyhow, Context, Result};
use chrono::Local;
use rayon::prelude::*;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use std::time::Instant;
use tempfile::tempdir;

/// High-level facade coordinating the Cloud-safe Vault files, the local SQLite turbo-index,
/// the multi-threaded graph engine, and the append-only CRDT sync log.
pub struct VaultEngine {
    vault_path: PathBuf,
    db_path: PathBuf,
    db: Database,
    sync: CrdtSyncEngine,
    revision: u64,
    unreadable_files: Vec<String>,
    /// Published notes of other devices that were already processed.
    seen_remote_files: HashMap<PathBuf, (SystemTime, u64)>,
    external_edit_grace: i64,
    /// Only kept in memory, see [`note_sync::Note::edit_in_chain`].
    edit_chains: HashMap<String, note_sync::EditChain>,
}

/// The files in the vault are what counts. Problems with `.sync/`, such as a folder locked by the
/// cloud client, must not make a finished local change look failed.
fn log_sync_error<T>(result: Result<T>) {
    if let Err(err) = result {
        eprintln!("Sync fehlgeschlagen: {err:#}");
    }
}

/// Every error about a note that changed on disk in the meantime starts with this word.
pub const CONFLICT_PREFIX: &str = "KONFLIKT";

fn content_hash(markdown: &str) -> String {
    blake3::hash(markdown.as_bytes()).to_hex().to_string()
}

/// Reads an existing note. `None` means the file does not exist; an unreadable file is an error,
/// so it can never be mistaken for a missing one and overwritten.
fn read_note(abs: &Path) -> Result<Option<String>> {
    match fs::read_to_string(abs) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(anyhow!(
            "{} kann nicht gelesen werden: {}",
            abs.display(),
            err
        )),
    }
}

fn ensure_unchanged(rel_path: &str, on_disk: &str, expected_hash: &str) -> Result<()> {
    if expected_hash.is_empty() || content_hash(on_disk) == expected_hash {
        return Ok(());
    }
    Err(anyhow!(
        "{}: {} wurde außerhalb des Editors geändert.",
        CONFLICT_PREFIX,
        rel_path
    ))
}

impl VaultEngine {
    /// Opens a vault using an explicit local SQLite cache path (kept outside cloud-synced folders).
    pub fn open(vault_path: impl AsRef<Path>, cache_db_path: Option<PathBuf>) -> Result<Self> {
        let vault_path = vault_path.as_ref().to_path_buf();
        fs::create_dir_all(&vault_path)?;

        let db_path = cache_db_path.unwrap_or_else(|| default_cache_db_path(&vault_path));
        let mut db = Database::open(&db_path)?;
        let stats = db.sync_vault(&vault_path)?;

        let device_id = load_or_create_device_id(db_path.parent().unwrap_or(Path::new(".")))?;
        let sync = CrdtSyncEngine::open_for_vault(device_id, &vault_path)?;

        // Index any existing canvas files into SQLite
        for canvas_rel in list_canvas_files(&vault_path)? {
            if let Ok(c) = load_canvas(&vault_path, &canvas_rel) {
                let _ = db.sync_canvas_index(&c);
            }
        }

        let mut engine = Self {
            vault_path,
            db_path,
            db,
            sync,
            revision: 1,
            unreadable_files: stats.unreadable_files,
            seen_remote_files: HashMap::new(),
            external_edit_grace: engine_sync::EXTERNAL_EDIT_GRACE_SECS,
            edit_chains: HashMap::new(),
        };
        if engine.sync_notes_if_possible() {
            engine.db.sync_vault(&engine.vault_path)?;
        }
        Ok(engine)
    }

    pub fn vault_path(&self) -> &Path {
        &self.vault_path
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn bump_revision(&mut self) -> u64 {
        self.revision = self.revision.saturating_add(1);
        self.revision
    }

    pub fn seed_demo(&mut self) -> Result<IndexStats> {
        seed_demo_vault(&self.vault_path)?;
        self.reindex_vault()
    }

    pub fn reindex_vault(&mut self) -> Result<IndexStats> {
        let mut stats = self.db.sync_vault(&self.vault_path)?;
        if self.sync_notes_if_possible() {
            let first = stats;
            stats = self.db.sync_vault(&self.vault_path)?;
            stats.files_reindexed += first.files_reindexed;
            stats.files_deleted += first.files_deleted;
        }
        for canvas_rel in list_canvas_files(&self.vault_path)? {
            if let Ok(c) = load_canvas(&self.vault_path, &canvas_rel) {
                let _ = self.db.sync_canvas_index(&c);
            }
        }
        if stats.files_reindexed > 0 || stats.files_deleted > 0 {
            self.bump_revision();
        }
        self.unreadable_files = stats.unreadable_files.clone();
        Ok(stats)
    }

    pub fn get_overview(&self) -> Result<VaultOverview> {
        let (total_documents, total_blocks, total_links, total_tasks, open_tasks) =
            self.db.get_vault_counts()?;
        let db_size_bytes = fs::metadata(&self.db_path).map(|m| m.len()).unwrap_or(0);
        let canvas_files = list_canvas_files(&self.vault_path)?;
        let sync_status = self.sync.inspect_status(&self.vault_path)?;
        let trash_count = trash::trash_count(&self.vault_path)?;

        Ok(VaultOverview {
            vault_path: self.vault_path.to_string_lossy().to_string(),
            db_path: self.db_path.to_string_lossy().to_string(),
            total_documents,
            total_blocks,
            total_links,
            total_tasks,
            open_tasks,
            db_size_bytes,
            canvas_files,
            sync_status,
            revision: self.revision,
            trash_count,
            unreadable_files: self.unreadable_files.clone(),
        })
    }

    pub fn list_documents(&self) -> Result<Vec<DocumentSummary>> {
        self.db.list_document_summaries()
    }

    pub fn get_document(&self, path_or_title: &str) -> Result<Option<DocumentWithBlocks>> {
        let found = if path_or_title.ends_with(".md") {
            self.db
                .get_document_by_path(path_or_title)?
                .or(self.db.get_document_by_id_or_title(path_or_title)?)
        } else {
            self.db.get_document_by_id_or_title(path_or_title)?
        };

        let Some((document, blocks)) = found else {
            // The file may exist without being indexed yet.
            return match normalize_safe_md_path(&self.vault_path, path_or_title) {
                Ok((rel, abs)) if path_or_title.ends_with(".md") => match read_note(&abs)? {
                    Some(raw) => self.bundle_from_markdown(&rel, raw).map(Some),
                    None => Ok(None),
                },
                _ => Ok(None),
            };
        };

        match read_note(&self.vault_path.join(&document.path))? {
            Some(raw) if content_hash(&raw) != document.blake3_hash => {
                self.bundle_from_markdown(&document.path, raw).map(Some)
            }
            Some(raw_markdown) => Ok(Some(DocumentWithBlocks {
                document,
                blocks,
                raw_markdown,
            })),
            None => {
                let raw_markdown = serialize_document_to_markdown(&document, &blocks);
                Ok(Some(DocumentWithBlocks {
                    document,
                    blocks,
                    raw_markdown,
                }))
            }
        }
    }

    fn bundle_from_markdown(&self, rel_path: &str, raw: String) -> Result<DocumentWithBlocks> {
        let parsed = self.db.parse_for_index(rel_path, &raw, now_unix())?;
        Ok(DocumentWithBlocks {
            document: parsed.document,
            blocks: parsed.blocks.into_iter().map(|pb| pb.block).collect(),
            raw_markdown: raw,
        })
    }

    pub fn save_markdown_document(
        &mut self,
        rel_path: &str,
        markdown: &str,
    ) -> Result<DocumentWithBlocks> {
        self.save_markdown_checked(rel_path, markdown, None)
    }

    /// Saves a note. With `expected_hash` the save is refused if the file changed since it was loaded.
    pub fn save_markdown_checked(
        &mut self,
        rel_path: &str,
        markdown: &str,
        expected_hash: Option<&str>,
    ) -> Result<DocumentWithBlocks> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        let now = now_unix();
        let previous = read_note(&abs)?;
        if let Some(previous) = &previous {
            ensure_unchanged(&clean_rel, previous, expected_hash.unwrap_or(""))?;
            // Keeps versions written by other programs restorable.
            self.db
                .record_snapshot(&clean_rel, &content_hash(previous), previous, now)?;
        }
        atomic_write(&abs, markdown)?;
        log_sync_error(self.publish_edit(&clean_rel, previous.as_deref(), markdown));

        let parsed = self.db.parse_for_index(&clean_rel, markdown, now)?;
        self.db.upsert_single_document(&parsed)?;
        self.db
            .record_snapshot(&clean_rel, &parsed.document.blake3_hash, markdown, now)?;

        let logged = self.sync.append_op(
            &self.vault_path,
            &clean_rel,
            parsed
                .blocks
                .first()
                .map(|b| b.block.id.as_str())
                .unwrap_or("doc"),
            SyncOperationKind::UpsertBlock,
            serde_json::json!({
                "blake3": parsed.document.blake3_hash,
                "blockCount": parsed.blocks.len(),
            }),
        );
        log_sync_error(logged);

        self.bump_revision();

        self.get_document(&clean_rel)?
            .ok_or_else(|| anyhow!("Saved document could not be reloaded"))
    }

    /// Saves edited blocks on top of the current file. `document.blake3_hash` names the version the
    /// blocks are based on; if the file has changed since then, nothing is written.
    pub fn save_document_blocks(
        &mut self,
        rel_path: &str,
        document: Document,
        blocks: Vec<Block>,
    ) -> Result<DocumentWithBlocks> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        let markdown = match read_note(&abs)? {
            Some(current) => {
                ensure_unchanged(&clean_rel, &current, &document.blake3_hash)?;
                let base = self.db.parse_for_index(&clean_rel, &current, now_unix())?;
                merge_blocks_into_markdown(&current, &base, &document.frontmatter, &blocks)
            }
            None => serialize_document_to_markdown(&document, &blocks),
        };
        self.save_markdown_document(&clean_rel, &markdown)
    }

    /// Creates a new note next to existing ones: `Titel.md`, `Titel 2.md`, `Titel 3.md`, ...
    pub fn create_unique_document(
        &mut self,
        rel_path: &str,
        markdown: &str,
    ) -> Result<DocumentWithBlocks> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        if !abs.exists() {
            return self.save_markdown_document(&clean_rel, markdown);
        }
        let stem = clean_rel.strip_suffix(".md").unwrap_or(&clean_rel);
        let free = (2usize..)
            .map(|n| format!("{} {}.md", stem, n))
            .find(|rel| !self.vault_path.join(rel).exists())
            .ok_or_else(|| anyhow!("Kein freier Dateiname für {}", clean_rel))?;
        self.save_markdown_document(&free, markdown)
    }

    pub fn create_document(
        &mut self,
        rel_path: &str,
        title: Option<&str>,
    ) -> Result<DocumentWithBlocks> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        if abs.exists() {
            return self.get_document(&clean_rel)?.ok_or_else(|| {
                anyhow!("Dokument existiert, ist aber nicht lesbar: {}", clean_rel)
            });
        }
        let doc_title = title.map(|s| s.to_string()).unwrap_or_else(|| {
            Path::new(&clean_rel)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Neue Notiz")
                .to_string()
        });
        let template = format!("# {}\n\nSchreibe hier deine Gedanken oder tippe `/` für Blöcke, `[[` für Wiki-Links oder `((` für Block-Referenzen.\n", doc_title);
        self.save_markdown_document(&clean_rel, &template)
    }

    /// Soft-deletes a Markdown document by moving it into `.trash/<trash_id>.md`
    /// and recording metadata in `.trash/index.json` so it can be restored later.
    pub fn delete_document(&mut self, rel_path: &str) -> Result<()> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        let title = self
            .db
            .get_document_by_path(&clean_rel)?
            .map(|(doc, _)| doc.title)
            .unwrap_or_else(|| path_stem_str(&clean_rel));

        let previous = read_note(&abs).ok().flatten();
        trash::move_to_trash(&self.vault_path, &clean_rel, &abs, &title)?;
        if let Some(previous) = previous {
            log_sync_error(self.publish_deletion(&clean_rel, &previous, None));
        }

        self.db.delete_document_by_path(&clean_rel)?;
        let logged = self.sync.append_op(
            &self.vault_path,
            &clean_rel,
            "doc",
            SyncOperationKind::DeleteBlock,
            serde_json::json!({ "deleted": true }),
        );
        log_sync_error(logged);
        self.bump_revision();
        Ok(())
    }

    pub fn list_trash(&self) -> Result<Vec<TrashItem>> {
        trash::list_trash(&self.vault_path)
    }

    pub fn restore_trash_item(&mut self, trash_id: &str) -> Result<DocumentWithBlocks> {
        let (dest_rel, content) = trash::restore_from_trash(&self.vault_path, trash_id)?;
        self.save_markdown_document(&dest_rel, &content)
    }

    pub fn empty_trash(&mut self) -> Result<usize> {
        let removed = trash::empty_trash(&self.vault_path)?;
        if removed > 0 {
            self.bump_revision();
        }
        Ok(removed)
    }

    /// Switches the engine to a different vault directory (expanding leading `~/`),
    /// creating the folder if missing, and preserving a strictly monotonic revision.
    pub fn switch_vault(&mut self, new_vault_path: impl AsRef<Path>) -> Result<VaultOverview> {
        let raw = new_vault_path.as_ref().to_string_lossy();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("Vault-Pfad darf nicht leer sein"));
        }

        let target_path = expand_tilde_path(trimmed)?;
        fs::create_dir_all(&target_path)?;

        let mut new_engine = VaultEngine::open(&target_path, None)?;
        new_engine.revision = self.revision.saturating_add(1);
        *self = new_engine;
        self.get_overview()
    }

    pub fn save_asset(&mut self, filename: &str, base64_data: &str) -> Result<String> {
        let rel_path = assets::save_asset(&self.vault_path, filename, base64_data)?;
        self.bump_revision();
        Ok(rel_path)
    }

    pub fn read_asset_data_url(&self, rel_path: &str) -> Result<String> {
        assets::read_asset_data_url(&self.vault_path, rel_path)
    }

    pub fn list_snapshots(&self, rel_path: &str) -> Result<Vec<DocumentSnapshot>> {
        let (clean_rel, _) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        self.db.list_snapshots(&clean_rel)
    }

    pub fn restore_snapshot(&mut self, snapshot_id: i64) -> Result<DocumentWithBlocks> {
        let snap = self
            .db
            .get_snapshot_by_id(snapshot_id)?
            .ok_or_else(|| anyhow!("Snapshot nicht gefunden: {}", snapshot_id))?;
        self.save_markdown_document(&snap.doc_path, &snap.content)
    }

    /// Safely renames/moves a Markdown document inside the vault and automatically updates
    /// matching `[[Wiki-Links]]` across all other notes.
    pub fn rename_document(
        &mut self,
        old_rel_path: &str,
        new_rel_path: &str,
    ) -> Result<DocumentWithBlocks> {
        let (old_clean, old_abs) = normalize_safe_md_path(&self.vault_path, old_rel_path)?;
        let (new_clean, new_abs) = normalize_safe_md_path(&self.vault_path, new_rel_path)?;

        if old_clean == new_clean {
            return self
                .get_document(&old_clean)?
                .ok_or_else(|| anyhow!("Dokument nicht gefunden: {}", old_clean));
        }
        if !old_abs.exists() {
            return Err(anyhow!("Quelldokument existiert nicht: {}", old_clean));
        }
        if new_abs.exists() {
            return Err(anyhow!("Zieldokument existiert bereits: {}", new_clean));
        }

        // Only links that currently point to this note may be rewritten.
        self.db.sync_vault(&self.vault_path)?;
        let old_id = self
            .db
            .get_document_by_path(&old_clean)?
            .map(|(doc, _)| doc.id)
            .ok_or_else(|| anyhow!("Dokument ist nicht lesbar: {}", old_clean))?;
        let incoming_links = self.db.links_to_document(&old_id)?;
        let old_stem = path_stem_str(&old_clean);
        let old_no_ext = old_clean.strip_suffix(".md").unwrap_or(&old_clean);
        let new_stem = path_stem_str(&new_clean);
        let new_no_ext = new_clean.strip_suffix(".md").unwrap_or(&new_clean);

        if let Some(parent) = new_abs.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&old_abs, &new_abs).with_context(|| {
            format!(
                "Konnte {} nicht nach {} umbenennen",
                old_abs.display(),
                new_abs.display()
            )
        })?;

        if let Some(content) = read_note(&new_abs)? {
            log_sync_error(self.publish_edit(&new_clean, None, &content));
            log_sync_error(self.publish_deletion(&old_clean, &content, Some(&new_clean)));
        }
        self.db.sync_vault(&self.vault_path)?;
        let new_id = self
            .db
            .get_document_by_path(&new_clean)?
            .map(|(doc, _)| doc.id);
        let stem_is_unique = self.db.resolve_link_target(&new_stem)? == new_id;

        for (source, target_raw) in incoming_links {
            let source = if source == old_clean {
                &new_clean
            } else {
                &source
            };
            let source_abs = self.vault_path.join(source);
            let Some(content) = read_note(&source_abs)? else {
                continue;
            };
            let new_target = if stem_is_unique && !target_raw.contains('/') {
                new_stem.as_str()
            } else {
                new_no_ext
            };
            let old_target = target_raw.trim_end_matches(".md").to_string();
            let names_old_file = old_target.eq_ignore_ascii_case(&old_stem)
                || old_target.eq_ignore_ascii_case(old_no_ext);
            // Links by title or alias stay valid and are left as the user wrote them.
            if !names_old_file && self.db.resolve_link_target(&target_raw)? == new_id {
                continue;
            }
            let updated = rewrite_wiki_links_in_markdown(&content, &[old_target], new_target);
            if updated != content {
                atomic_write(&source_abs, &updated)?;
                log_sync_error(self.publish_edit(source, Some(&content), &updated));
            }
        }
        self.db.sync_vault(&self.vault_path)?;

        let logged = self.sync.append_op(
            &self.vault_path,
            &new_clean,
            "doc",
            SyncOperationKind::UpsertBlock,
            serde_json::json!({
                "renamedFrom": old_clean,
                "renamedTo": new_clean,
            }),
        );
        log_sync_error(logged);

        self.bump_revision();

        self.get_document(&new_clean)?
            .ok_or_else(|| anyhow!("Umbenanntes Dokument konnte nicht geladen werden"))
    }

    /// Materializes a lazy block ID (`^id`) into the Markdown file on disk when a user references it.
    pub fn materialize_block_id(&mut self, rel_path: &str, block_id: &str) -> Result<String> {
        let Some(mut doc_with_blocks) = self.get_document(rel_path)? else {
            return Err(anyhow!("Document not found: {}", rel_path));
        };

        let mut target_id = block_id.to_string();
        let mut found = false;
        for blk in &mut doc_with_blocks.blocks {
            if blk.id == block_id {
                if blk.has_explicit_id {
                    return Ok(blk.id.clone());
                }
                blk.has_explicit_id = true;
                target_id = blk.id.clone();
                found = true;
                break;
            }
        }
        if !found {
            return Err(anyhow!("Block not found: {}", block_id));
        }

        self.save_document_blocks(rel_path, doc_with_blocks.document, doc_with_blocks.blocks)?;
        Ok(target_id)
    }

    pub fn get_block_by_id(&self, block_id: &str) -> Result<Option<BlockLookup>> {
        self.db.get_block_by_id(block_id)
    }

    pub fn search_fts(&self, query: &str, limit: usize) -> Result<SearchResponse> {
        self.db.search_fts(query, limit)
    }

    pub fn get_backlinks(&self, doc_id: &str) -> Result<Vec<BacklinkItem>> {
        self.db.get_backlinks(doc_id)
    }

    pub fn get_tasks(&self, status_filter: Option<TaskStatus>) -> Result<Vec<TaskViewItem>> {
        self.db.get_tasks(status_filter)
    }

    pub fn toggle_task_status(
        &mut self,
        block_id: &str,
        next_status: TaskStatus,
    ) -> Result<TaskViewItem> {
        let lookup = self
            .db
            .get_block_by_id(block_id)?
            .ok_or_else(|| anyhow!("Task block not found: {}", block_id))?;

        let mut doc_bundle = self
            .get_document(&lookup.doc_path)?
            .ok_or_else(|| anyhow!("Document not found: {}", lookup.doc_path))?;

        // Implicit block IDs depend on the position, so check that this is still the same task.
        let is_same_task = doc_bundle.blocks.iter().any(|b| {
            b.id == block_id && b.task.is_some() && b.raw_content == lookup.block.raw_content
        });
        if !is_same_task {
            self.reindex_vault()?;
            return Err(anyhow!(
                "{}: {} wurde inzwischen geändert. Bitte die Aufgabe erneut auswählen.",
                CONFLICT_PREFIX,
                lookup.doc_path
            ));
        }

        let mut spawned_recurrence: Option<(usize, Block)> = None;
        for (idx, blk) in doc_bundle.blocks.iter_mut().enumerate() {
            if blk.id == block_id {
                let rec_to_spawn = if let Some(ref mut task) = blk.task {
                    let was_done = task.status == TaskStatus::Done;
                    task.status = next_status;
                    if next_status == TaskStatus::Done && !was_done {
                        task.recurrence.clone()
                    } else {
                        None
                    }
                } else {
                    None
                };

                if let Some(rec) = rec_to_spawn {
                    if let Some(next_blk) = build_next_recurring_task_block(blk, &rec) {
                        spawned_recurrence = Some((idx + 1, next_blk));
                    }
                }
                break;
            }
        }

        if let Some((insert_at, next_blk)) = spawned_recurrence {
            doc_bundle.blocks.insert(insert_at, next_blk);
        }

        self.save_document_blocks(&lookup.doc_path, doc_bundle.document, doc_bundle.blocks)?;

        self.db
            .get_tasks(None)?
            .into_iter()
            .find(|t| t.block_id == block_id)
            .ok_or_else(|| anyhow!("Updated task not found after save"))
    }

    pub fn open_or_create_daily_note(&mut self, date_opt: Option<&str>) -> Result<DocumentWithBlocks> {
        let date = date_opt
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
        if !date
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(anyhow!("Ungültiges Daily-Note-Datum: {}", date));
        }
        let rel_path = format!("daily/{}.md", date);
        if let Some(existing) = self.get_document(&rel_path)? {
            return Ok(existing);
        }

        let template = format!(
            r#"---
tags: [daily]
date: {date}
---

# Daily Note – {date}

## Tagesfokus

- [ ] Wichtigste Aufgabe für heute festlegen
  priority:: 1
  scheduled:: {date}

## Notizen & Ideen

- 
"#,
            date = date
        );
        self.save_markdown_document(&rel_path, &template)
    }

    pub fn query_database(&self, query: &DatabaseQuery) -> Result<DatabaseQueryResult> {
        self.db.query_database(query)
    }

    pub fn get_graph_snapshot(&self, include_tags: bool) -> Result<GraphSnapshot> {
        build_graph_snapshot(&self.db, include_tags)
    }

    pub fn find_graph_path(&self, from_doc_id: &str, to_doc_id: &str) -> Result<GraphPathResult> {
        find_shortest_path(&self.db, from_doc_id, to_doc_id)
    }

    pub fn get_canvas(&self, rel_path: &str) -> Result<CanvasData> {
        load_canvas(&self.vault_path, rel_path)
    }

    pub fn save_canvas_data(&mut self, canvas: &CanvasData) -> Result<()> {
        save_canvas(&self.vault_path, canvas)?;
        self.db.sync_canvas_index(canvas)?;
        self.bump_revision();
        Ok(())
    }

    pub fn create_canvas(&mut self, rel_path: &str) -> Result<CanvasData> {
        let canvas = create_canvas_file(&self.vault_path, rel_path)?;
        self.db.sync_canvas_index(&canvas)?;
        self.bump_revision();
        Ok(canvas)
    }

    pub fn delete_canvas(&mut self, rel_path: &str) -> Result<()> {
        let clean_rel = delete_canvas_file(&self.vault_path, rel_path)?;
        self.db.delete_canvas_index(&clean_rel)?;
        self.bump_revision();
        Ok(())
    }

    pub fn get_sync_status(&self) -> Result<SyncStatus> {
        self.sync.inspect_status(&self.vault_path)
    }

    pub fn simulate_crdt_sync(&mut self) -> Result<SyncMergeReport> {
        // The demo writes made-up operations, so it must never touch the real vault.
        let sandbox = tempdir().context("Failed to create temp dir for sync simulation")?;
        self.sync.simulate_two_device_merge(sandbox.path())
    }

    pub fn apply_remote_sync(&mut self) -> Result<SyncApplyReport> {
        let mut report = self.sync.apply_remote_ops(&self.vault_path)?;
        self.db.sync_vault(&self.vault_path)?;
        self.seen_remote_files.clear();
        let notes = self.sync_notes()?;
        report.ops_scanned += notes.versions_scanned;
        report.ops_applied += notes.versions_applied;
        report.docs_updated.extend(notes.changed);
        report.docs_updated.sort();
        report.docs_updated.dedup();
        if !report.docs_updated.is_empty() {
            self.reindex_vault()?;
            self.bump_revision();
        }
        Ok(report)
    }

    pub fn compact_sync_oplogs(&self) -> Result<SyncCompactReport> {
        self.sync.compact_oplogs(&self.vault_path)
    }

    pub fn get_unlinked_mentions(&self, doc_id: &str) -> Result<Vec<UnlinkedMention>> {
        self.db.get_unlinked_mentions(doc_id)
    }

    pub fn link_unlinked_mention(
        &mut self,
        source_doc_path: &str,
        block_id: &str,
        mention_text: &str,
        target_title: &str,
    ) -> Result<()> {
        let mut doc_bundle = self
            .get_document(source_doc_path)?
            .ok_or_else(|| anyhow!("Document not found: {}", source_doc_path))?;

        let blk = doc_bundle
            .blocks
            .iter_mut()
            .find(|b| b.id == block_id)
            .ok_or_else(|| anyhow!("Block not found: {}", block_id))?;

        let (start, end) = find_unlinked_word_boundary_match(&blk.raw_content, mention_text)
            .ok_or_else(|| {
                anyhow!(
                    "Unverlinkte Erwähnung '{}' im Block '{}' nicht gefunden",
                    mention_text,
                    block_id
                )
            })?;

        let matched = &blk.raw_content[start..end];
        let replacement = if matched == target_title {
            format!("[[{}]]", target_title)
        } else {
            format!("[[{}|{}]]", target_title, matched)
        };
        let mut updated_raw = String::with_capacity(blk.raw_content.len() + replacement.len());
        updated_raw.push_str(&blk.raw_content[..start]);
        updated_raw.push_str(&replacement);
        updated_raw.push_str(&blk.raw_content[end..]);
        blk.raw_content = updated_raw;

        let doc_path = doc_bundle.document.path.clone();
        self.save_document_blocks(&doc_path, doc_bundle.document, doc_bundle.blocks)?;
        Ok(())
    }

    pub fn get_vault_analytics(&self) -> Result<VaultAnalytics> {
        let mut analytics = self.db.get_vault_analytics(&self.db_path)?;
        // Embedded images and other attachments are files, not notes.
        analytics.broken_links.retain(|link| {
            !resolve_safe_vault_path(&self.vault_path, &link.target_raw)
                .is_ok_and(|(_, abs)| abs.is_file())
        });
        Ok(analytics)
    }

    pub fn optimize_index(&self) -> Result<OptimizeReport> {
        self.db.optimize_index(&self.db_path)
    }

    /// Updates (or inserts) a YAML frontmatter key in the raw Markdown file while preserving
    /// the document body verbatim, then reindexes cleanly.
    pub fn update_document_property(
        &mut self,
        rel_path: &str,
        key: &str,
        value: &str,
    ) -> Result<DocumentWithBlocks> {
        let (clean_rel, abs) = normalize_safe_md_path(&self.vault_path, rel_path)?;
        if !abs.exists() {
            return Err(anyhow!("Dokument nicht gefunden: {}", clean_rel));
        }
        let clean_key = key.trim();
        if clean_key.is_empty()
            || clean_key.contains('\n')
            || clean_key.contains('\r')
            || clean_key.contains(':')
        {
            return Err(anyhow!("Ungültiger Property-Schlüssel: {}", key));
        }

        let raw_md = fs::read_to_string(&abs)
            .with_context(|| format!("Konnte {} nicht lesen", abs.display()))?;
        let updated_md = upsert_frontmatter_property(&raw_md, clean_key, value.trim());
        self.save_markdown_document(&clean_rel, &updated_md)
    }

    /// Runs an isolated 100,000-block benchmark (5,000 Markdown files x 20 blocks)
    /// to verify cold indexing speed, BLAKE3 delta-skip performance, FTS5 search latency,
    /// and multi-threaded graph construction.
    pub fn run_100k_benchmark() -> Result<BenchmarkReport> {
        let dir = tempdir().context("Failed to create temp dir for benchmark")?;
        let vault_dir = dir.path().join("bench-vault");
        let db_path = dir.path().join("bench-index.sqlite");
        fs::create_dir_all(&vault_dir)?;

        let file_count = 5_000usize;

        let gen_start = Instant::now();
        (0..file_count).into_par_iter().try_for_each(|i| -> Result<()> {
            let next_i = (i + 1) % file_count;
            let alt_i = (i + 17) % file_count;
            let mut content = format!(
                "---\ntags: [bench, cluster-{}]\nstatus: active\n---\n\n# Note {:04}\n\n",
                i % 12,
                i
            );
            for b in 0..15 {
                content.push_str(&format!(
                    "Block {} in Note {:04}: Verknüpfung zu [[Note {:04}]] und Thema Wissenstransfer.\n\n",
                    b, i, next_i
                ));
            }
            for t in 0..4 {
                content.push_str(&format!(
                    "- [ ] Aufgabe {} für [[Note {:04}]] priority:: {} #bench/task\n",
                    t,
                    alt_i,
                    (t % 3) + 1
                ));
            }
            let file_path = vault_dir.join(format!("note_{:04}.md", i));
            fs::write(file_path, content)?;
            Ok(())
        })?;
        let generation_ms = gen_start.elapsed().as_secs_f64() * 1000.0;

        let mut db = Database::open(&db_path)?;
        let cold_stats = db.sync_vault(&vault_dir)?;
        let cold_index_ms = cold_stats.elapsed_ms;
        let blocks_per_sec = if cold_index_ms > 0.0 {
            (cold_stats.total_blocks as f64) / (cold_index_ms / 1000.0)
        } else {
            0.0
        };

        // Modify a single file out of 5,000 and verify BLAKE3 skips the remaining 4,999
        fs::write(
            vault_dir.join("note_0042.md"),
            "# Note 0042\n\nAktualisierter Absatz für Delta Benchmark mit Suchwort Quantenbeschleuniger.\n\n- [ ] Delta Task priority:: 1\n",
        )?;
        let delta_stats = db.sync_vault(&vault_dir)?;

        let search_res = db.search_fts("Quantenbeschleuniger", 20)?;
        let graph_snap = build_graph_snapshot(&db, false)?;
        let db_size_mb =
            (fs::metadata(&db_path).map(|m| m.len()).unwrap_or(0) as f64) / (1024.0 * 1024.0);

        Ok(BenchmarkReport {
            file_count,
            block_count: cold_stats.total_blocks,
            link_count: cold_stats.total_links,
            task_count: cold_stats.total_tasks,
            generation_ms,
            cold_index_ms,
            blocks_per_sec,
            delta_sync_1_file_ms: delta_stats.elapsed_ms,
            delta_files_skipped: delta_stats.files_skipped_unchanged,
            fts_search_us: search_res.elapsed_us,
            fts_hits: search_res.total_hits,
            graph_build_layout_ms: (graph_snap.computed_in_us as f64) / 1000.0,
            db_size_mb,
        })
    }
}

fn expand_tilde_path(raw: &str) -> Result<PathBuf> {
    if raw == "~" {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| anyhow!("HOME-Umgebungsvariable ist nicht gesetzt"))?;
        return Ok(PathBuf::from(home));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| anyhow!("HOME-Umgebungsvariable ist nicht gesetzt"))?;
        return Ok(PathBuf::from(home).join(rest));
    }
    Ok(PathBuf::from(raw))
}

/// Computes a local SSD cache path outside the vault directory so cloud-sync folders never hold SQLite files.
pub fn default_cache_db_path(vault_path: &Path) -> PathBuf {
    let abs = fs::canonicalize(vault_path).unwrap_or_else(|_| vault_path.to_path_buf());
    let hash = blake3::hash(abs.to_string_lossy().as_bytes()).to_hex();
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("oxidevault")
        .join("cache")
        .join(&hash[..16])
        .join("index.sqlite")
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    #[test]
    fn full_engine_lifecycle_demo_tasks_and_lazy_id() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_db = dir.path().join("local-cache").join("index.sqlite");

        let mut engine = VaultEngine::open(&vault_dir, Some(cache_db.clone())).unwrap();
        let stats = engine.seed_demo().unwrap();
        assert!(stats.total_documents >= 7);
        assert!(stats.total_blocks >= 40);
        assert!(cache_db.exists());
        // Ensure SQLite file is NOT inside the cloud vault directory
        assert!(!vault_dir.join("index.sqlite").exists());

        // Search via FTS5
        let res = engine.search_fts("MariaDB", 10).unwrap();
        assert!(!res.results.is_empty());

        // Shortest path in graph
        let docs = engine.list_documents().unwrap();
        let welcome = docs.iter().find(|d| d.path == "Willkommen in OxideVault.md").unwrap();
        let roadmap = docs.iter().find(|d| d.path == "Roadmap & Meilensteine.md").unwrap();
        let path = engine.find_graph_path(&welcome.id, &roadmap.id).unwrap();
        assert!(path.found);
        assert!(path.hops >= 1);

        // Database query for #buch
        let books = engine
            .query_database(&DatabaseQuery {
                tag: Some("buch".to_string()),
                filters: vec![],
                sort_by: Some("author".to_string()),
                sort_desc: false,
            })
            .unwrap();
        assert_eq!(books.rows.len(), 2);

        // Toggle task status and verify persistence
        let tasks = engine.get_tasks(Some(TaskStatus::Todo)).unwrap();
        assert!(!tasks.is_empty());
        let toggled = engine
            .toggle_task_status(&tasks[0].block_id, TaskStatus::Done)
            .unwrap();
        assert_eq!(toggled.status, TaskStatus::Done);
    }

    #[test]
    fn blocks_path_traversal_across_document_operations() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_db = dir.path().join("cache.sqlite");
        let mut engine = VaultEngine::open(&vault_dir, Some(cache_db)).unwrap();

        assert!(engine.save_markdown_document("../outside.md", "nope").is_err());
        assert!(engine.create_document("/etc/evil.md", None).is_err());
        assert!(engine.delete_document("../../important.md").is_err());
        assert!(engine.open_or_create_daily_note(Some("../escape")).is_err());
        assert!(!dir.path().join("outside.md").exists());
    }

    #[test]
    fn rename_document_moves_file_and_rewrites_wiki_links() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_db = dir.path().join("cache.sqlite");
        let mut engine = VaultEngine::open(&vault_dir, Some(cache_db)).unwrap();

        engine
            .save_markdown_document("Alt.md", "# Alt\n\nInhalt der alten Notiz.\n")
            .unwrap();
        engine
            .save_markdown_document(
                "Index.md",
                "# Index\n\nSiehe [[Alt]] und [[Alt|Mein Alias]] sowie [[Alt#Abschnitt]] und [[Andere]].\n",
            )
            .unwrap();

        let renamed = engine.rename_document("Alt.md", "archiv/Neu.md").unwrap();
        assert_eq!(renamed.document.path, "archiv/Neu.md");
        assert!(!vault_dir.join("Alt.md").exists());
        assert!(vault_dir.join("archiv/Neu.md").exists());

        let index_doc = engine.get_document("Index.md").unwrap().unwrap();
        assert!(index_doc.raw_markdown.contains("[[Neu]]"));
        assert!(index_doc.raw_markdown.contains("[[Neu|Mein Alias]]"));
        assert!(index_doc.raw_markdown.contains("[[Neu#Abschnitt]]"));
        assert!(index_doc.raw_markdown.contains("[[Andere]]"));
        assert!(!index_doc.raw_markdown.contains("[[Alt]]"));

        // Backlinks on renamed doc should still resolve cleanly
        let backlinks = engine.get_backlinks(&renamed.document.id).unwrap();
        assert_eq!(backlinks.len(), 1);
        assert_eq!(backlinks[0].source_doc_path, "Index.md");
    }

    #[test]
    fn trash_lifecycle_snapshots_and_revision_tracking() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_db = dir.path().join("cache.sqlite");
        let mut engine = VaultEngine::open(&vault_dir, Some(cache_db)).unwrap();
        assert_eq!(engine.revision(), 1);

        engine
            .save_markdown_document("Memo.md", "# Memo\n\nVersion eins.\n")
            .unwrap();
        let rev_v1 = engine.revision();
        assert!(rev_v1 > 1);

        engine
            .save_markdown_document("Memo.md", "# Memo\n\nVersion zwei.\n")
            .unwrap();
        let snaps = engine.list_snapshots("Memo.md").unwrap();
        assert_eq!(snaps.len(), 2);

        // Restore older snapshot
        let restored_snap = engine.restore_snapshot(snaps[1].id).unwrap();
        assert!(restored_snap.raw_markdown.contains("Version eins."));

        // Soft-delete into .trash
        engine.delete_document("Memo.md").unwrap();
        assert!(!vault_dir.join("Memo.md").exists());
        let trash = engine.list_trash().unwrap();
        assert_eq!(trash.len(), 1);
        assert_eq!(trash[0].original_path, "Memo.md");
        assert_eq!(engine.get_overview().unwrap().trash_count, 1);

        // Create a conflicting Memo.md before restoring -> restores to unique fallback path
        engine
            .save_markdown_document("Memo.md", "# Neu\n\nNeuer Inhalt.\n")
            .unwrap();
        let restored = engine.restore_trash_item(&trash[0].trash_id).unwrap();
        assert_eq!(restored.document.path, "Memo (restored 1).md");
        assert!(restored.raw_markdown.contains("Version eins."));
        assert!(engine.list_trash().unwrap().is_empty());

        // Delete again and empty trash
        engine.delete_document("Memo (restored 1).md").unwrap();
        assert_eq!(engine.list_trash().unwrap().len(), 1);
        let removed = engine.empty_trash().unwrap();
        assert_eq!(removed, 1);
        assert!(engine.list_trash().unwrap().is_empty());
    }

    #[test]
    fn recurring_tasks_spawn_next_todo_occurrence_on_completion() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_db = dir.path().join("cache.sqlite");
        let mut engine = VaultEngine::open(&vault_dir, Some(cache_db)).unwrap();

        engine
            .save_markdown_document(
                "Tasks.md",
                "# Tasks\n\n- [ ] Weekly review\n  scheduled:: 2026-11-23\n  deadline:: 2026-11-25\n  repeat:: weekly\n",
            )
            .unwrap();

        let open_tasks = engine.get_tasks(Some(TaskStatus::Todo)).unwrap();
        assert_eq!(open_tasks.len(), 1);
        assert_eq!(open_tasks[0].recurrence.as_deref(), Some("weekly"));

        let completed = engine
            .toggle_task_status(&open_tasks[0].block_id, TaskStatus::Done)
            .unwrap();
        assert_eq!(completed.status, TaskStatus::Done);

        // A fresh TODO block must have been spawned immediately after with +7 days
        let all_tasks = engine.get_tasks(None).unwrap();
        assert_eq!(all_tasks.len(), 2);
        let next_todo = all_tasks
            .iter()
            .find(|t| t.status == TaskStatus::Todo)
            .expect("spawned recurring task");
        assert_eq!(next_todo.scheduled_at.as_deref(), Some("2026-11-30"));
        assert_eq!(next_todo.deadline_at.as_deref(), Some("2026-12-02"));
        assert_eq!(next_todo.recurrence.as_deref(), Some("weekly"));

        // Verify compute_next_recurrence_date across formats
        let base = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
        assert_eq!(
            compute_next_recurrence_date(base, "daily"),
            NaiveDate::from_ymd_opt(2026, 1, 16)
        );
        assert_eq!(
            compute_next_recurrence_date(base, "every 3d"),
            NaiveDate::from_ymd_opt(2026, 1, 18)
        );
        assert_eq!(
            compute_next_recurrence_date(base, "every 2w"),
            NaiveDate::from_ymd_opt(2026, 1, 29)
        );
        assert_eq!(
            compute_next_recurrence_date(base, "monthly"),
            NaiveDate::from_ymd_opt(2026, 2, 15)
        );
        assert_eq!(
            compute_next_recurrence_date(base, "every 2m"),
            NaiveDate::from_ymd_opt(2026, 3, 15)
        );
    }

    #[test]
    fn unlinked_mentions_linking_and_frontmatter_property_update_preserve_body() {
        let dir = tempdir().unwrap();
        let vault_dir = dir.path().join("vault");
        let cache_db = dir.path().join("cache.sqlite");
        let mut engine = VaultEngine::open(&vault_dir, Some(cache_db)).unwrap();

        let target = engine
            .save_markdown_document(
                "RustCore.md",
                "---\naliases: [Core Engine]\nstatus: draft\n---\n\n# RustCore\n\nBody stays intact.\n",
            )
            .unwrap();
        engine
            .save_markdown_document(
                "Journal.md",
                "# Journal\n\nToday we improved core engine latency.\n",
            )
            .unwrap();

        // Update existing frontmatter property while preserving body verbatim
        let updated = engine
            .update_document_property("RustCore.md", "status", "published")
            .unwrap();
        assert_eq!(
            updated
                .document
                .frontmatter
                .get("status")
                .and_then(|v| v.as_str()),
            Some("published")
        );
        assert!(updated.raw_markdown.contains("# RustCore\n\nBody stays intact.\n"));

        // Add frontmatter property to document without frontmatter
        let updated_journal = engine
            .update_document_property("Journal.md", "mood", "focused")
            .unwrap();
        assert_eq!(
            updated_journal
                .document
                .frontmatter
                .get("mood")
                .and_then(|v| v.as_str()),
            Some("focused")
        );
        assert!(updated_journal
            .raw_markdown
            .contains("Today we improved core engine latency."));

        // Find unlinked mention via alias and convert into [[RustCore|core engine]]
        let mentions = engine.get_unlinked_mentions(&target.document.id).unwrap();
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].matched_term, "core engine");
        engine
            .link_unlinked_mention(
                &mentions[0].source_doc_path,
                &mentions[0].source_block_id,
                &mentions[0].matched_term,
                &target.document.title,
            )
            .unwrap();

        let journal_after = engine.get_document("Journal.md").unwrap().unwrap();
        assert!(journal_after
            .raw_markdown
            .contains("[[RustCore|core engine]]"));
        assert!(engine
            .get_unlinked_mentions(&target.document.id)
            .unwrap()
            .is_empty());
        assert_eq!(engine.get_backlinks(&target.document.id).unwrap().len(), 1);
    }

    #[test]
    fn switch_vault_creates_target_preserves_monotonic_revision_and_isolates_assets() {
        let dir = tempdir().unwrap();
        let vault_a = dir.path().join("vault-a");
        let vault_b = dir.path().join("vault-b-new");
        let cache_a = dir.path().join("cache-a.sqlite");

        let mut engine = VaultEngine::open(&vault_a, Some(cache_a)).unwrap();
        engine
            .save_markdown_document("Alpha.md", "# Alpha\n\nIn Vault A.\n")
            .unwrap();
        let asset_rel = engine
            .save_asset("logo.png", &assets::encode_base64(b"\x89PNGdata"))
            .unwrap();
        assert_eq!(asset_rel, "assets/logo.png");
        let data_url = engine.read_asset_data_url(&asset_rel).unwrap();
        assert!(data_url.starts_with("data:image/png;base64,"));

        let rev_before_switch = engine.revision();
        assert!(rev_before_switch >= 3);

        // Switching to a brand-new folder creates it and strictly increases revision
        let overview_b = engine.switch_vault(&vault_b).unwrap();
        assert!(vault_b.exists());
        assert_eq!(overview_b.vault_path, vault_b.to_string_lossy());
        assert_eq!(overview_b.revision, rev_before_switch + 1);
        assert_eq!(engine.revision(), rev_before_switch + 1);
        assert_eq!(overview_b.total_documents, 0);
        assert!(engine.get_document("Alpha.md").unwrap().is_none());

        // Write a note in Vault B, then switch back to Vault A
        engine
            .save_markdown_document("Beta.md", "# Beta\n\nIn Vault B.\n")
            .unwrap();
        let rev_in_b = engine.revision();

        let overview_a = engine.switch_vault(&vault_a).unwrap();
        assert_eq!(overview_a.revision, rev_in_b + 1);
        assert_eq!(overview_a.total_documents, 1);
        assert!(engine.get_document("Alpha.md").unwrap().is_some());
        assert!(engine.get_document("Beta.md").unwrap().is_none());

        // Empty path is rejected
        assert!(engine.switch_vault("   ").is_err());

        // Tilde expansion uses HOME when present
        if let Some(home) = std::env::var_os("HOME") {
            let expanded = expand_tilde_path("~/my-notes").unwrap();
            assert_eq!(expanded, PathBuf::from(home).join("my-notes"));
        }
    }
}
