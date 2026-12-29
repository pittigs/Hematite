//! Several devices share a vault through a simulated cloud folder.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;
use vault_core::VaultEngine;

struct Device {
    dir: TempDir,
    engine: VaultEngine,
}

impl Device {
    fn new(files: &[(&str, &str)]) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("vault")).unwrap();
        for (path, content) in files {
            fs::write(dir.path().join("vault").join(path), content).unwrap();
        }
        let engine = VaultEngine::open(
            dir.path().join("vault"),
            Some(dir.path().join("cache/index.sqlite")),
        )
        .unwrap();
        Self { dir, engine }
    }

    fn vault(&self) -> PathBuf {
        self.dir.path().join("vault")
    }

    fn read(&self, rel: &str) -> Option<String> {
        fs::read_to_string(self.vault().join(rel)).ok()
    }

    fn save(&mut self, rel: &str, text: &str) {
        self.engine.save_markdown_document(rel, text).unwrap();
    }

    fn write_externally(&self, rel: &str, text: &str) {
        fs::write(self.vault().join(rel), text).unwrap();
    }

    fn sync(&mut self) {
        self.engine.reindex_vault().unwrap();
    }

    fn notes(&self) -> BTreeMap<String, String> {
        fs::read_dir(self.vault())
            .unwrap()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "md"))
            .map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                (name, fs::read_to_string(e.path()).unwrap())
            })
            .collect()
    }

    fn own_dir(&self) -> PathBuf {
        let id = self.engine.get_sync_status().unwrap().device_id;
        PathBuf::from(".sync/notes").join(id)
    }
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    let mut wanted = BTreeSet::new();
    for entry in fs::read_dir(from).into_iter().flatten().flatten() {
        wanted.insert(entry.file_name());
        fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
    for entry in fs::read_dir(to).unwrap().flatten() {
        if !wanted.contains(&entry.file_name()) {
            fs::remove_file(entry.path()).unwrap();
        }
    }
}

/// Transfers the published versions of `from`, but not the Markdown files.
fn deliver_versions(from: &Device, to: &Device) {
    let own = from.own_dir();
    copy_dir(&from.vault().join(&own), &to.vault().join(&own));
}

fn deliver_file(from: &Device, to: &Device, rel: &str) {
    match from.read(rel) {
        Some(text) => fs::write(to.vault().join(rel), text).unwrap(),
        None => drop(fs::remove_file(to.vault().join(rel))),
    }
}

fn exchange(a: &mut Device, b: &mut Device) {
    for _ in 0..3 {
        deliver_versions(a, b);
        deliver_versions(b, a);
        a.sync();
        b.sync();
    }
}

const BASE: &str = "# A\n\neins\n\nzwei\n";

fn pair() -> (Device, Device) {
    let files = [("a.md", BASE)];
    (Device::new(&files), Device::new(&files))
}

#[test]
fn edits_and_new_notes_reach_the_other_device() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\nEINS\n\nzwei\n");
    a.save("neu.md", "# Neu\n");
    exchange(&mut a, &mut b);
    assert_eq!(b.read("a.md").unwrap(), "# A\n\nEINS\n\nzwei\n");
    assert_eq!(b.read("neu.md").unwrap(), "# Neu\n");
    assert_eq!(b.engine.search_fts("EINS", 5).unwrap().total_hits, 1);
}

#[test]
fn parallel_edits_are_merged_on_both_devices() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\neins von A\n\nzwei\n");
    b.save("a.md", "# A\n\neins\n\nzwei von B\n");
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md").unwrap(), "# A\n\neins von A\n\nzwei von B\n");
    assert_eq!(a.notes(), b.notes());
}

#[test]
fn an_edit_survives_when_the_cloud_overwrites_the_file() {
    for versions_first in [true, false] {
        let (mut a, mut b) = pair();
        a.save("a.md", "# A\n\neins von A\n\nzwei\n");
        b.save("a.md", "# A\n\neins\n\nzwei von B, Teil 1\n");
        let intermediate = b.read("a.md").unwrap();
        b.save("a.md", "# A\n\neins\n\nzwei von B, Teil 1 und 2\n");
        if versions_first {
            deliver_versions(&b, &a);
            deliver_file(&b, &a, "a.md");
        } else {
            // The text arrives long before the history, first in an intermediate version.
            a.write_externally("a.md", &intermediate);
            a.sync();
            deliver_versions(&a, &b);
            b.sync();
            deliver_file(&b, &a, "a.md");
            a.sync();
        }
        exchange(&mut a, &mut b);
        let expected = "# A\n\neins von A\n\nzwei von B, Teil 1 und 2\n";
        assert_eq!(a.read("a.md").unwrap(), expected);
        assert_eq!(a.notes(), b.notes());
    }
}

#[test]
fn edits_from_other_programs_are_passed_on() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\neins\n\nzwei\n\ndrei\n");
    exchange(&mut a, &mut b);
    a.engine.set_external_edit_grace(0);
    a.write_externally("a.md", "# A\n\neins\n\nzwei\n\ndrei aus Obsidian\n");
    b.save("a.md", "# A\n\neins B\n\nzwei\n\ndrei\n");
    a.sync();
    exchange(&mut a, &mut b);
    let expected = "# A\n\neins B\n\nzwei\n\ndrei aus Obsidian\n";
    assert_eq!(b.read("a.md").unwrap(), expected);
    assert_eq!(a.notes(), b.notes());
}

#[test]
fn deleting_and_renaming_are_synced_but_edits_win() {
    let (mut a, mut b) = pair();
    a.save("weg.md", "# Weg\n");
    a.save("alt.md", "# Alt\n");
    exchange(&mut a, &mut b);
    a.engine.delete_document("weg.md").unwrap();
    a.engine.rename_document("alt.md", "neu.md").unwrap();
    a.engine.delete_document("a.md").unwrap();
    b.save("a.md", "# A\n\nwird noch gebraucht\n");
    exchange(&mut a, &mut b);
    assert_eq!(b.read("weg.md"), None);
    assert_eq!(b.read("alt.md"), None);
    assert_eq!(b.read("neu.md").unwrap(), "# Alt\n");
    assert_eq!(a.read("a.md").unwrap(), "# A\n\nwird noch gebraucht\n");
    assert_eq!(a.notes(), b.notes());
    let trash: Vec<String> = b
        .engine
        .list_trash()
        .unwrap()
        .into_iter()
        .map(|t| t.title)
        .collect();
    assert_eq!(trash, vec!["weg"]);
}

#[test]
fn a_vanished_file_is_not_deleted_elsewhere() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\nneu\n");
    exchange(&mut a, &mut b);
    fs::remove_file(a.vault().join("a.md")).unwrap();
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md"), None, "must not be created again by itself");
    assert_eq!(b.read("a.md").unwrap(), "# A\n\nneu\n");
    b.save("a.md", "# A\n\nneuer\n");
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md").unwrap(), "# A\n\nneuer\n");
}

#[test]
fn an_older_file_of_another_device_does_not_undo_edits() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\neins\n\nzwei\n\nalt\n");
    exchange(&mut a, &mut b);
    let new = "# A\n\neins\n\nzwei\n\nalt\n\nneu\n";
    a.save("a.md", new);
    deliver_file(&b, &a, "a.md");
    a.sync();
    a.engine.set_external_edit_grace(0);
    a.sync();
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md").unwrap(), new);
    assert_eq!(b.read("a.md").unwrap(), new);
}

#[test]
fn an_old_text_can_be_restored_by_another_program_on_a_single_device() {
    let mut a = Device::new(&[("a.md", BASE)]);
    a.save("a.md", "# A\n\nneu\n");
    a.engine.set_external_edit_grace(0);
    a.write_externally("a.md", BASE);
    a.sync();
    assert_eq!(a.read("a.md").unwrap(), BASE);
}

#[test]
fn a_blocked_sync_folder_does_not_disturb_local_work_and_is_caught_up() {
    let files = [("a.md", BASE), ("weg.md", "# Weg\n"), ("alt.md", "# Alt\n")];
    let (mut a, mut b) = (Device::new(&files), Device::new(&files));
    for (path, text) in [("a.md", "# A\n\neins\n"), ("weg.md", "# Weg\n\nx\n")] {
        a.save(path, text);
    }
    exchange(&mut a, &mut b);

    // A file in place of the folder makes every access fail.
    let (folder, aside) = (a.vault().join(".sync"), a.dir.path().join("aside"));
    fs::rename(&folder, &aside).unwrap();
    fs::write(&folder, "").unwrap();
    let saved = a
        .engine
        .save_markdown_checked("a.md", "# A\n\nzwei\n", None)
        .unwrap();
    let hash = saved.document.blake3_hash;
    a.engine
        .save_markdown_checked("a.md", "# A\n\ndrei\n", Some(&hash))
        .unwrap();
    a.engine.delete_document("weg.md").unwrap();
    a.engine.rename_document("alt.md", "neu.md").unwrap();
    a.sync();
    VaultEngine::open(a.vault(), Some(a.dir.path().join("cache2/index.sqlite"))).unwrap();

    fs::remove_file(&folder).unwrap();
    fs::rename(&aside, &folder).unwrap();
    a.sync();
    exchange(&mut a, &mut b);
    let names: Vec<String> = b.notes().into_keys().collect();
    assert_eq!(names, ["a.md", "neu.md"]);
    assert_eq!(b.read("a.md").unwrap(), "# A\n\ndrei\n");
    assert_eq!(a.notes(), b.notes());
}

#[test]
fn waiting_for_an_explanation_does_not_rewrite_the_published_file() {
    let (mut a, _) = pair();
    a.save("a.md", "# A\n\neins\n");
    let published = |device: &Device| {
        let dir = device.vault().join(device.own_dir());
        let file = fs::read_dir(dir).unwrap().next().unwrap().unwrap();
        file.metadata().unwrap().modified().unwrap()
    };
    let before = published(&a);
    a.write_externally("a.md", "# A\n\neins extern\n");
    std::thread::sleep(Duration::from_millis(20));
    for _ in 0..3 {
        a.engine.reindex_vault().unwrap();
    }
    assert_eq!(published(&a), before);
}

#[test]
fn the_same_edit_from_a_third_program_is_not_doubled() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\neins\n\nzwei\n\ndrei\n");
    exchange(&mut a, &mut b);
    let text = "# A\n\neins\n\nzwei\n\ndrei vom Handy\n";
    for device in [&mut a, &mut b] {
        device.write_externally("a.md", text);
        device.sync();
        device.engine.set_external_edit_grace(0);
        device.sync();
    }
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md").unwrap(), text);
    assert_eq!(b.read("a.md").unwrap(), text);
}

#[test]
fn independent_notes_with_the_same_name_are_combined() {
    let mut a = Device::new(&[]);
    let mut b = Device::new(&[("a.md", "# Tag\n")]);
    a.engine.set_external_edit_grace(0);
    b.engine.set_external_edit_grace(0);
    a.save("a.md", "# Tag\n\nText A\n");
    b.save("a.md", "# Tag\n\nText B\n");
    exchange(&mut a, &mut b);
    assert_eq!(a.notes(), b.notes());
    let text = a.read("a.md").unwrap();
    assert!(text.contains("Text A") && text.contains("Text B"));
    assert_eq!(text.matches("# Tag").count(), 1);
}

#[test]
fn edits_made_before_the_first_sync_are_kept() {
    let mut a = Device::new(&[("a.md", BASE)]);
    // Changed by another program, so this device did not track the note yet.
    let mut b = Device::new(&[("a.md", "# A\n\neins\n\nzwei extern\n")]);
    b.engine.set_external_edit_grace(0);
    a.save("a.md", "# A\n\neins A\n\nzwei\n");
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md").unwrap(), "# A\n\neins A\n\nzwei extern\n");
    assert_eq!(a.notes(), b.notes());
}

#[test]
fn sync_state_survives_a_restart() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\neins A\n\nzwei\n");
    deliver_versions(&a, &b);
    let Device { dir, engine } = b;
    drop(engine);
    let engine = VaultEngine::open(
        dir.path().join("vault"),
        Some(dir.path().join("cache/index.sqlite")),
    )
    .unwrap();
    b = Device { dir, engine };
    assert_eq!(b.read("a.md").unwrap(), "# A\n\neins A\n\nzwei\n");
    b.save("a.md", "# A\n\neins A\n\nzwei B\n");
    exchange(&mut a, &mut b);
    assert_eq!(a.read("a.md").unwrap(), "# A\n\neins A\n\nzwei B\n");
}

#[test]
fn damaged_or_malicious_versions_are_ignored() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\nneu\n");
    let own = a.vault().join(a.own_dir());
    let file = fs::read_dir(&own).unwrap().next().unwrap().unwrap().path();
    let json = fs::read_to_string(&file).unwrap();
    let target = b.vault().join(".sync/notes/fremd");
    fs::create_dir_all(&target).unwrap();
    let name = file.file_name().unwrap();
    for bad in [
        json[..json.len() / 2].to_string(),
        json.replace("\"crdt\":\"", "\"crdt\":\"AAAA"),
        json.replace("a.md", "../../raus.md"),
        r#"{"docPath":"a.md","root":"","recent":[],"crdt":""}"#.to_string(),
    ] {
        fs::write(target.join(name), bad).unwrap();
        b.sync();
        assert_eq!(b.read("a.md").unwrap(), BASE);
    }
    fs::write(target.join(name), json).unwrap();
    b.sync();
    assert_eq!(b.read("a.md").unwrap(), "# A\n\nneu\n");
}

struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

/// Random edits on three devices, delivered late, partly and in any order, while the cloud also
/// replaces the Markdown files with those of other devices. Returns the log, the words that were
/// typed and the final text.
fn random_session(seed: u64, already_synced: bool) -> (String, Vec<String>, String) {
    let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let mut devices: Vec<Device> = (0..3).map(|_| Device::new(&[("a.md", BASE)])).collect();
    let deliver_all = |devices: &mut Vec<Device>| {
        for from in 0..3 {
            for to in (0..3).filter(|&to| to != from) {
                deliver_versions(&devices[from], &devices[to]);
            }
        }
        devices.iter_mut().for_each(Device::sync);
    };
    let mut words: Vec<String> = Vec::new();
    let mut log = String::new();
    if already_synced {
        devices[0].save("a.md", &format!("{BASE}\nstart\n"));
        deliver_all(&mut devices);
    }
    let mut known: Vec<BTreeSet<String>> = vec![BTreeSet::from([BASE.to_string()]); 3];
    for step in 0..25 {
        let d = random.below(3);
        let from = (d + 1 + random.below(2)) % 3;
        match random.below(6) {
            0..=2 => {
                let text = devices[d].read("a.md").unwrap();
                let word = format!("w{step}x");
                let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
                let at = random.below(lines.len());
                if random.below(2) == 0 {
                    lines[at].push_str(&format!(" {word}"));
                } else {
                    lines.insert(at, word.clone());
                }
                log += &format!("{step}: {d} edits {word}\n");
                devices[d].save("a.md", &(lines.join("\n") + "\n"));
                words.push(word);
            }
            3 => {
                log += &format!("{step}: versions {from} -> {d}\n");
                deliver_versions(&devices[from], &devices[d]);
                devices[d].sync();
            }
            4 => {
                // Clouds do not bring back a text the device already had.
                if known[d].contains(&devices[from].read("a.md").unwrap()) {
                    continue;
                }
                log += &format!("{step}: file {from} -> {d}\n");
                deliver_file(&devices[from], &devices[d], "a.md");
                devices[d].sync();
            }
            _ => devices[d].sync(),
        }
        known[d].insert(devices[d].read("a.md").unwrap());
    }
    for round in 0..10 {
        if round == 5 {
            devices
                .iter_mut()
                .for_each(|d| d.engine.set_external_edit_grace(0));
        }
        deliver_all(&mut devices);
    }
    let notes = devices[0].notes();
    assert_eq!(notes, devices[1].notes(), "seed {seed}\n{log}");
    assert_eq!(notes, devices[2].notes(), "seed {seed}\n{log}");
    assert_eq!(notes.len(), 1);
    (log, words, notes["a.md"].clone())
}

/// `SYNC_SEEDS=100..200` runs other sessions than the default ones, which include sessions that
/// failed before.
fn seeds() -> Vec<u64> {
    let Ok(seeds) = std::env::var("SYNC_SEEDS") else {
        return (1..9).chain([281, 9961, 20371, 51373]).collect();
    };
    let (first, end) = seeds.split_once("..").expect("SYNC_SEEDS=from..to");
    (first.parse().unwrap()..end.parse().unwrap()).collect()
}

#[test]
fn random_sessions_converge_with_every_word_exactly_once() {
    for seed in seeds() {
        let (log, words, text) = random_session(seed, true);
        for word in words {
            let count = text.matches(&word).count();
            assert_eq!(count, 1, "seed {seed}: {word}\n{log}\n---\n{text}");
        }
    }
}

/// If devices start on their own, texts can be doubled in rare cases, but they are never lost.
#[test]
fn random_sessions_without_common_history_lose_nothing() {
    for seed in seeds() {
        let (log, words, text) = random_session(seed, false);
        for word in words {
            assert!(
                text.contains(&word),
                "seed {seed}: {word}\n{log}\n---\n{text}"
            );
        }
    }
}

#[test]
fn unchanged_files_are_not_published_again() {
    let (mut a, mut b) = pair();
    a.save("a.md", "# A\n\nneu\n");
    exchange(&mut a, &mut b);
    let own = a.vault().join(a.own_dir());
    let file = fs::read_dir(own).unwrap().next().unwrap().unwrap().path();
    let old = SystemTime::now() - Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_modified(old)
        .unwrap();
    a.sync();
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), old);
}
