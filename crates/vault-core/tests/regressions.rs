//! Regression tests for data loss and correctness bugs (GitHub issues #1 to #16).

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use tempfile::TempDir;
use vault_core::model::{Block, BlockType, TaskStatus};
use vault_core::parser::parse_markdown_document;
use vault_core::rewrite::merge_blocks_into_markdown;
use vault_core::VaultEngine;

struct Vault {
    dir: TempDir,
    engine: VaultEngine,
}

impl Vault {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        for (path, content) in files {
            let abs = dir.path().join("vault").join(path);
            fs::create_dir_all(abs.parent().unwrap()).unwrap();
            fs::write(abs, content).unwrap();
        }
        fs::create_dir_all(dir.path().join("vault")).unwrap();
        let engine = open(&dir);
        Self { dir, engine }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.dir.path().join("vault").join(rel)
    }

    fn read(&self, rel: &str) -> String {
        fs::read_to_string(self.path(rel)).unwrap()
    }

    fn set_task(&mut self, rel: &str, status: TaskStatus) {
        let tasks = self.engine.get_tasks(None).unwrap();
        let id = tasks
            .into_iter()
            .find(|t| t.doc_path == rel)
            .unwrap()
            .block_id;
        self.engine.toggle_task_status(&id, status).unwrap();
    }

    fn blocks(&self, rel: &str) -> Vec<Block> {
        self.engine.get_document(rel).unwrap().unwrap().blocks
    }
}

fn open(dir: &TempDir) -> VaultEngine {
    VaultEngine::open(
        dir.path().join("vault"),
        Some(dir.path().join("cache/index.sqlite")),
    )
    .unwrap()
}

const TRICKY: &str = "---\nid: 007\nquote: \"a \\\"b\\\": c\"\nnested:\n  child: 1\n# comment\ntags: [a, b]\n---\n\n\n# Titel #\n\n- [ ] task\n\n1. one\n2. two\n   more\n   * sub\n10) ten\n\n> outer\n>> inner\n\n```c\nx = a ^b\n```\n\n````md\n```js\nfoo\n```\n````\n~~~\ntilde\n~~~\n^code-id\n\n```inline``` text\n\n| a | b |\n|---|---|\n\nline one  \nline two\n***\n\n-\n- [x]\n\n    indented\nSetext\n===\n\n<div>\n  html\n</div>\n\n\n";

fn merge_same(md: &str) -> String {
    let base = parse_markdown_document("n.md", md, 0, 0);
    let blocks: Vec<Block> = base.blocks.iter().map(|b| b.block.clone()).collect();
    merge_blocks_into_markdown(md, &base, &base.document.frontmatter, &blocks)
}

#[test]
fn unchanged_notes_are_written_byte_for_byte() {
    let crlf = TRICKY.replace('\n', "\r\n");
    for md in [
        TRICKY,
        &crlf,
        "",
        "\n\n",
        "kein Umbruch am Ende",
        "---\na: 1\n---\n",
        "---\na: 1\n---",
        "```\nunclosed",
        "> q ^id\n\n\ttab\n",
        "- a\n\n\n- b ^x\n- c ^x\n",
        "Ä ^ü\n\n#\n\n>\n",
    ] {
        assert_eq!(merge_same(md), md);
    }
}

#[test]
fn random_notes_survive_save_and_edits() {
    let parts = [
        "# H",
        "- a",
        "  - b",
        "* c",
        "1. d",
        "3. e",
        "- [ ] t",
        "- [x] u ^id1",
        "text",
        "text  ",
        "> q",
        ">> r",
        "```",
        "````",
        "~~~",
        "```js",
        "",
        "",
        "",
        "---",
        "^id2",
        "a ^id1",
        "    x",
        "\ty",
        "-",
        "- [ ]",
        "#",
        "[!x]",
        "> [!note] n",
        "|a|",
        "k:: v",
        "`[[x]]`",
        "Ü ^",
    ];
    let mut seed = 42u64;
    let mut next = |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n as u64) as usize
    };
    for _ in 0..4000 {
        let lines: Vec<&str> = (0..next(14)).map(|_| parts[next(parts.len())]).collect();
        let md = lines.join("\n");
        assert_eq!(merge_same(&md), md, "changed without an edit");

        let base = parse_markdown_document("n.md", &md, 0, 0);
        let ids: HashSet<&str> = base.blocks.iter().map(|b| b.block.id.as_str()).collect();
        assert_eq!(ids.len(), base.blocks.len(), "duplicate ids in {md:?}");
        if base.blocks.is_empty() {
            continue;
        }
        // Edit one block: all other text must survive in order.
        let mut blocks: Vec<Block> = base.blocks.iter().map(|b| b.block.clone()).collect();
        let at = next(blocks.len());
        if blocks[at].block_type == BlockType::Divider {
            continue;
        }
        blocks[at].raw_content = "EDITED".into();
        let out = merge_blocks_into_markdown(&md, &base, &base.document.frontmatter, &blocks);
        let (start, end) = base.spans[at];
        assert!(out.starts_with(&md[..start]), "{md:?}\n=> {out:?}");
        assert!(out.ends_with(&md[end..]), "{md:?}\n=> {out:?}");
        assert!(out.contains("EDITED"));
    }
}

#[test]
fn toggling_a_task_changes_only_the_checkbox() {
    let mut v = Vault::new(&[("a.md", TRICKY)]);
    v.set_task("a.md", TaskStatus::Doing);
    assert_eq!(
        v.read("a.md"),
        TRICKY.replacen("- [ ] task", "- [/] task", 1)
    );
}

#[test]
fn editing_keeps_numbering_and_neighbours() {
    let mut v = Vault::new(&[("a.md", "# A\n\n1. eins\n2. zwei\n\n| a |\n|---|\n")]);
    let bundle = v.engine.get_document("a.md").unwrap().unwrap();
    let mut blocks = bundle.blocks.clone();
    blocks[2].raw_content = "ZWEI".into();
    let mut added = blocks[2].clone();
    added.id = "b-new".into();
    added.raw_content = "drei".into();
    blocks.insert(3, added);
    let mut empty = blocks[4].clone();
    empty.id = "b-empty".into();
    empty.raw_content = String::new();
    blocks.push(empty);
    v.engine
        .save_document_blocks("a.md", bundle.document, blocks)
        .unwrap();
    assert_eq!(
        v.read("a.md"),
        "# A\n\n1. eins\n2. ZWEI\n3. drei\n\n| a |\n|---|\n"
    );
}

#[test]
fn frontmatter_edits_touch_only_the_changed_key() {
    let mut v = Vault::new(&[("a.md", TRICKY)]);
    let mut bundle = v.engine.get_document("a.md").unwrap().unwrap();
    bundle
        .document
        .frontmatter
        .insert("neu".into(), "x \"y\" \\ z".into());
    v.engine
        .save_document_blocks("a.md", bundle.document, bundle.blocks)
        .unwrap();
    let out = v.read("a.md");
    assert!(out.contains(
        "id: 007\nquote: \"a \\\"b\\\": c\"\nnested:\n  child: 1\n# comment\ntags: [a, b]\n"
    ));
    let doc = v.engine.get_document("a.md").unwrap().unwrap().document;
    assert_eq!(doc.frontmatter["neu"], "x \"y\" \\ z");
    assert_eq!(doc.frontmatter["quote"], "a \"b\": c");
}

#[test]
fn external_changes_are_not_overwritten() {
    let mut v = Vault::new(&[("a.md", "# A\n\nalt\n")]);
    let bundle = v.engine.get_document("a.md").unwrap().unwrap();
    fs::write(v.path("a.md"), "# A\n\nextern\n").unwrap();

    let err = v
        .engine
        .save_document_blocks("a.md", bundle.document.clone(), bundle.blocks.clone())
        .unwrap_err();
    assert!(err.to_string().starts_with("KONFLIKT"));
    let hash = Some(bundle.document.blake3_hash.as_str());
    assert!(v.engine.save_markdown_checked("a.md", "neu", hash).is_err());
    assert_eq!(v.read("a.md"), "# A\n\nextern\n");

    // Loading shows the text on disk even before the next index run.
    let fresh = v.engine.get_document("a.md").unwrap().unwrap();
    assert_eq!(fresh.blocks[1].raw_content, "extern");

    // An intentional overwrite keeps the external version in the history.
    v.engine.save_markdown_document("a.md", "neu").unwrap();
    let history = v.engine.list_snapshots("a.md").unwrap();
    assert_eq!(history.len(), 2);
}

#[test]
fn a_task_that_moved_on_disk_is_not_toggled_blindly() {
    let mut v = Vault::new(&[("a.md", "- [ ] eins\n- [ ] zwei\n")]);
    let id = v.blocks("a.md")[0].id.clone();
    fs::write(v.path("a.md"), "- [ ] neu\n- [ ] eins\n- [ ] zwei\n").unwrap();
    assert!(v.engine.toggle_task_status(&id, TaskStatus::Done).is_err());
    assert_eq!(v.read("a.md"), "- [ ] neu\n- [ ] eins\n- [ ] zwei\n");
}

#[test]
fn same_block_id_in_two_notes_keeps_both_paragraphs() {
    let a = "# A\n\nAbsatz A ^note\n\n- [ ] ta\n";
    let b = "# B\n\nAbsatz B ^note\n\n- [ ] tb\n";
    let mut v = Vault::new(&[("a.md", a), ("b.md", b)]);
    v.set_task("a.md", TaskStatus::Doing);
    v.set_task("b.md", TaskStatus::Doing);
    assert_eq!(v.read("a.md"), a.replace("[ ]", "[/]"));
    assert_eq!(v.read("b.md"), b.replace("[ ]", "[/]"));
}

#[test]
fn copied_notes_and_canvases_are_all_indexed() {
    let note = "---\nid: gleich\n---\n\n# N\n\n- [ ] t\n";
    let canvas = r##"{"nodes":[{"id":"n1","type":"text","text":"x","x":0,"y":0,"width":1,"height":1}],"edges":[]}"##;
    let mut v = Vault::new(&[
        ("a.md", note),
        ("kopie.md", note),
        ("a.canvas", canvas),
        ("b.canvas", canvas),
    ]);
    assert_eq!(v.engine.list_documents().unwrap().len(), 2);
    v.engine
        .save_markdown_document("kopie.md", &format!("{note}\nmehr\n"))
        .unwrap();
    assert_eq!(v.engine.list_documents().unwrap().len(), 2);
    assert_eq!(v.engine.get_tasks(None).unwrap().len(), 2);
}

#[test]
fn unreadable_notes_do_not_block_the_vault() {
    let v = Vault::new(&[("ok.md", "# ok\n")]);
    let latin1 = b"# Gr\xfc\xdfe\n";
    fs::write(v.path("latin.md"), latin1).unwrap();
    let Vault { dir, engine } = v;
    drop(engine);
    let mut engine = open(&dir);
    let overview = engine.get_overview().unwrap();
    assert_eq!(overview.unreadable_files, vec!["latin.md"]);
    assert_eq!(engine.list_documents().unwrap().len(), 1);
    assert!(engine.save_markdown_document("latin.md", "weg").is_err());
    assert_eq!(fs::read(dir.path().join("vault/latin.md")).unwrap(), latin1);
}

#[test]
fn creating_notes_never_overwrites_files() {
    let mut v = Vault::new(&[("Idee.md", "wichtig\n")]);
    let made = v
        .engine
        .create_unique_document("Idee.md", "# neu\n")
        .unwrap();
    assert_eq!(made.document.path, "Idee 2.md");
    fs::write(v.path("spaet.md"), "noch nicht indexiert\n").unwrap();
    v.engine.create_document("spaet.md", None).unwrap();
    assert_eq!(v.read("Idee.md"), "wichtig\n");
    assert_eq!(v.read("spaet.md"), "noch nicht indexiert\n");
}

#[test]
fn quick_capture_properties_are_recognised() {
    let v = Vault::new(&[(
        "a.md",
        "- [ ] Milch kaufen priority:: 1 scheduled:: 2026-12-30\n- [ ] Miete repeat:: every 2 weeks\n",
    )]);
    let blocks = v.blocks("a.md");
    let milk = blocks[0].task.as_ref().unwrap();
    assert_eq!(milk.priority, Some(1));
    assert_eq!(milk.scheduled_at.as_deref(), Some("2026-12-30"));
    let rent = blocks[1].task.as_ref().unwrap();
    assert_eq!(rent.recurrence.as_deref(), Some("every 2 weeks"));
}

#[test]
fn search_accepts_punctuation() {
    let v = Vault::new(&[("a.md", "# A\n\nsiehe src/main.rs und don't, a-b\n")]);
    for query in ["src/main.rs", "don't", "main", "a-b", "main.r"] {
        assert_eq!(
            v.engine.search_fts(query, 5).unwrap().total_hits,
            1,
            "{query}"
        );
    }
    assert_eq!(v.engine.search_fts("main/src", 5).unwrap().total_hits, 0);
}

#[test]
fn renaming_updates_only_links_to_that_note() {
    let mut v = Vault::new(&[
        ("x/Index.md", "# X\n"),
        ("y/Index.md", "# Y\n"),
        ("n.md", "[[y/Index]] [[x/Index#Teil|Alias]] [[Index]] [[X]] `[[Index]]`\n\n```\n[[Index]]\n```\n"),
    ]);
    v.engine.rename_document("x/Index.md", "x/Neu.md").unwrap();
    assert_eq!(
        v.read("n.md"),
        "[[y/Index]] [[x/Neu#Teil|Alias]] [[Neu]] [[X]] `[[Index]]`\n\n```\n[[Index]]\n```\n"
    );
}

#[test]
fn analytics_reports_only_really_broken_links() {
    let v = Vault::new(&[
        (
            "a.md",
            "# A\n\n![[bild.png]] ![[b#Teil]] [[b.md]] [[b#Teil|x]] [[fehlt]]\n",
        ),
        ("b.md", "# B\n"),
        ("bild.png", "x"),
    ]);
    let broken = v.engine.get_vault_analytics().unwrap().broken_links;
    let targets: Vec<&str> = broken.iter().map(|l| l.target_raw.as_str()).collect();
    assert_eq!(targets, vec!["fehlt"]);
}

#[test]
fn sync_simulation_leaves_the_vault_alone() {
    let mut v = Vault::new(&[("a.md", "# A\n")]);
    v.engine.simulate_crdt_sync().unwrap();
    v.engine.apply_remote_sync().unwrap();
    v.engine.reindex_vault().unwrap();
    assert_eq!(v.engine.list_documents().unwrap().len(), 1);
}

#[test]
fn merging_text_keeps_line_breaks() {
    let merged = vault_core::sync::merge_concurrent_text("A\nb:: 1", "A x\nb:: 1", "A\nb:: 2");
    assert_eq!(merged, "A x\nb:: 2");
}
