//! Three-way merge of note texts. Works on lines first and on words where both sides changed
//! the same line. Text added on either side is never dropped.

use std::collections::HashSet;

const MAX_LCS_CELLS: usize = 4_000_000;

/// Merges two edits of `base`. For edits that contradict each other, `b` wins where only one value
/// makes sense (frontmatter, checkboxes); otherwise both versions are kept, `a` first.
pub fn merge_texts(base: &str, a: &str, b: &str) -> String {
    if a == b || b == base {
        return a.to_string();
    }
    if a == base {
        return b.to_string();
    }
    let crlf = a.contains("\r\n") && b.contains("\r\n");
    let ends_with_newline = a.ends_with('\n') || b.ends_with('\n');
    let [base, a, b] = [base, a, b].map(|text| {
        let mut text = text.replace("\r\n", "\n");
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text
    });
    let lines =
        |text: &'_ str| -> Vec<String> { text.split_inclusive('\n').map(str::to_string).collect() };
    let (base, a, b) = (lines(&base), lines(&a), lines(&b));
    let header_end = frontmatter_len(&base);

    let (mut out, hunks) = if base.is_empty() {
        (merge_independent(&a, &b), Vec::new())
    } else {
        (String::new(), diff3(&base, &a, &b))
    };
    for hunk in hunks {
        match hunk {
            Hunk::Agreed(lines) => out.push_str(&lines.concat()),
            Hunk::Conflict { at, base, a, b } => {
                let in_header = at < header_end && header_end > 0;
                merge_conflicting_lines(base, a, b, in_header, &mut out);
            }
        }
    }
    if !ends_with_newline {
        out.truncate(out.trim_end_matches('\n').len());
    }
    if crlf {
        out = out.replace('\n', "\r\n");
    }
    out
}

/// Number of lines of the YAML header, including the lines around it. A note can also just start
/// with a horizontal rule, so every line has to look like YAML.
pub(crate) fn frontmatter_len(lines: &[String]) -> usize {
    if lines.first().map(|l| l.trim_end()) != Some("---") {
        return 0;
    }
    let Some(len) = lines.iter().skip(1).position(|l| l.trim_end() == "---") else {
        return 0;
    };
    let is_yaml = |line: &String| {
        line.starts_with([' ', '\t', '#']) && !line.trim().is_empty()
            || line.starts_with("- ")
            || frontmatter_key(line).is_some()
    };
    if lines[1..=len].iter().all(is_yaml) {
        len + 2
    } else {
        0
    }
}

/// The key of a top-level `key: value` line.
pub(crate) fn frontmatter_key(line: &str) -> Option<&str> {
    let (key, value) = line.split_once(':')?;
    let is_key = key.starts_with(|c: char| c.is_alphanumeric() || c == '_')
        && key
            .chars()
            .all(|c| c.is_alphanumeric() || "_-. ".contains(c));
    let is_separated = value.is_empty() || value.starts_with(char::is_whitespace);
    (is_key && is_separated).then_some(key)
}

enum Hunk<'a, T> {
    Agreed(&'a [T]),
    Conflict {
        at: usize,
        base: &'a [T],
        a: &'a [T],
        b: &'a [T],
    },
}

fn diff3<'a, T: PartialEq>(base: &'a [T], a: &'a [T], b: &'a [T]) -> Vec<Hunk<'a, T>> {
    let in_a = matches(base, a);
    let in_b = matches(base, b);
    let mut hunks = Vec::new();
    let (mut pos, mut pos_a, mut pos_b) = (0, 0, 0);
    let anchors = (0..base.len())
        .filter_map(|i| Some((i, in_a[i]?, in_b[i]?)))
        .chain(std::iter::once((base.len(), a.len(), b.len())));
    for (i, i_a, i_b) in anchors {
        let (gap, gap_a, gap_b) = (&base[pos..i], &a[pos_a..i_a], &b[pos_b..i_b]);
        if gap_a == gap_b || gap_b == gap {
            hunks.push(Hunk::Agreed(gap_a));
        } else if gap_a == gap {
            hunks.push(Hunk::Agreed(gap_b));
        } else {
            hunks.push(Hunk::Conflict {
                at: pos,
                base: gap,
                a: gap_a,
                b: gap_b,
            });
        }
        if i < base.len() {
            hunks.push(Hunk::Agreed(&base[i..=i]));
        }
        (pos, pos_a, pos_b) = (i + 1, i_a + 1, i_b + 1);
    }
    hunks
}

/// For every element of `base` the index of its counterpart in `edit`.
fn matches<T: PartialEq>(base: &[T], edit: &[T]) -> Vec<Option<usize>> {
    let mut result = vec![None; base.len()];
    let max = base.len().min(edit.len());
    let prefix = (0..max).take_while(|&i| base[i] == edit[i]).count();
    let suffix = (0..max - prefix)
        .take_while(|&i| base[base.len() - 1 - i] == edit[edit.len() - 1 - i])
        .count();
    for (i, slot) in result.iter_mut().enumerate().take(prefix) {
        *slot = Some(i);
    }
    for i in 1..=suffix {
        result[base.len() - i] = Some(edit.len() - i);
    }
    let old = &base[prefix..base.len() - suffix];
    let new = &edit[prefix..edit.len() - suffix];
    let (n, m) = (old.len(), new.len());
    if n == 0 || m == 0 || n.saturating_mul(m) > MAX_LCS_CELLS {
        return result;
    }
    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if old[i] == new[j] {
                1 + table[(i + 1) * width + j + 1]
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if old[i] == new[j] {
            result[prefix + i] = Some(prefix + j);
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    result
}

fn merge_conflicting_lines(
    base: &[String],
    a: &[String],
    b: &[String],
    in_header: bool,
    out: &mut String,
) {
    if a.is_empty() || b.is_empty() {
        // One side deleted what the other one changed.
        out.push_str(&a.concat());
        out.push_str(&b.concat());
        return;
    }
    if in_header {
        // A YAML key may only appear once.
        let key = |line: &String| line.split(':').next().unwrap_or("").trim().to_string();
        let keys_b: Vec<String> = b.iter().map(key).collect();
        for line in a.iter().filter(|l| !b.contains(l)) {
            let is_new = !base.iter().any(|old| key(old) == key(line));
            if is_new && !keys_b.contains(&key(line)) && !line.starts_with([' ', '\t', '-']) {
                out.push_str(line);
            }
        }
        out.push_str(&b.concat());
        return;
    }
    if base.len() == a.len() && base.len() == b.len() {
        for ((base, a), b) in base.iter().zip(a).zip(b) {
            merge_line(base, a, b, out);
        }
        return;
    }
    push_union(a, b, out);
}

/// Appends `a` and whatever `b` has in addition.
fn push_union(a: &[String], b: &[String], out: &mut String) {
    out.push_str(&a.concat());
    let units_of_a: HashSet<&[String]> = units(a).into_iter().collect();
    for unit in units(b) {
        // Lines without words, such as empty ones and rules, may well be repeated.
        let has_words = unit.iter().any(|l| l.contains(char::is_alphanumeric));
        if has_words && units_of_a.contains(unit) {
            continue;
        }
        let follows_table = || {
            let last_line = out.lines().next_back();
            last_line.is_some_and(|l| l.trim_start().starts_with('|'))
        };
        if is_table(unit) && follows_table() {
            out.push('\n');
        }
        out.push_str(&unit.concat());
    }
}

/// Splits lines into code blocks, formulas and tables, which only make sense as a whole, and single
/// other lines.
fn units(lines: &[String]) -> Vec<&[String]> {
    let mut units = Vec::new();
    let mut rest = lines;
    while let Some(first) = rest.first() {
        let len = if let Some(fence) = fence_of(first) {
            let closes = |line: &String| {
                let line = line.trim();
                line.starts_with(fence) && line.chars().all(|c| fence.starts_with(c))
            };
            rest[1..]
                .iter()
                .position(closes)
                .map_or(rest.len(), |p| p + 2)
        } else {
            let rows = rest
                .iter()
                .take_while(|l| l.trim_start().starts_with('|'))
                .count();
            if is_table(&rest[..rows]) {
                rows
            } else {
                1
            }
        };
        let (unit, others) = rest.split_at(len);
        units.push(unit);
        rest = others;
    }
    units
}

/// The characters that open and close a code block or formula.
fn fence_of(line: &str) -> Option<&str> {
    let line = line.trim();
    if line == "$$" {
        return Some(line);
    }
    let mark = line.chars().next().filter(|c| "`~".contains(*c))?;
    let len = line.len() - line.trim_start_matches(mark).len();
    // A backtick after the opening ones means inline code.
    let is_fence = len >= 3 && !(mark == '`' && line[len..].contains('`'));
    is_fence.then(|| &line[..len])
}

fn is_table(rows: &[String]) -> bool {
    rows.get(1).is_some_and(|row| {
        let row = row.trim();
        row.starts_with('|') && row.contains('-') && row.chars().all(|c| "|-: ".contains(c))
    })
}

/// Combines the texts of two notes that have no common origin.
fn merge_independent(a: &[String], b: &[String]) -> String {
    let (header_a, body_a) = a.split_at(frontmatter_len(a));
    let (header_b, body_b) = b.split_at(frontmatter_len(b));
    let mut out = String::new();
    if header_a.is_empty() || header_b.is_empty() {
        out.push_str(&header_a.concat());
        out.push_str(&header_b.concat());
    } else {
        let (closing, entries) = header_a.split_last().expect("not empty");
        out.push_str(&entries.concat());
        let keys: Vec<_> = entries.iter().filter_map(|l| frontmatter_key(l)).collect();
        let mut is_new = false;
        for line in &header_b[1..header_b.len() - 1] {
            // Other lines belong to the key above them.
            if let Some(key) = frontmatter_key(line) {
                is_new = !keys.contains(&key);
            }
            if is_new {
                out.push_str(line);
            }
        }
        out.push_str(closing);
    }
    push_union(body_a, body_b, &mut out);
    out
}

fn merge_line(base: &str, a: &str, b: &str, out: &mut String) {
    if a == b || b == base {
        out.push_str(a);
        return;
    }
    if a == base {
        out.push_str(b);
        return;
    }
    let (a_status, a_text) = split_checkbox(a);
    let (b_status, b_text) = split_checkbox(b);
    if a_status.is_some() && b_status.is_some() && a_text == b_text {
        out.push_str(b);
        return;
    }
    let (base_words, a_words, b_words) = (words(base), words(a), words(b));
    let mut merged = String::new();
    for hunk in diff3(&base_words, &a_words, &b_words) {
        match hunk {
            Hunk::Agreed(tokens) => merged.push_str(&tokens.concat()),
            Hunk::Conflict { base: [], a, b, .. } => {
                // Both sides inserted at the same place.
                merged.push_str(&a.concat());
                if !merged.ends_with(char::is_whitespace) && !b[0].starts_with(char::is_whitespace)
                {
                    merged.push(' ');
                }
                merged.push_str(&b.concat());
            }
            Hunk::Conflict { .. } => {
                out.push_str(a);
                out.push_str(b);
                return;
            }
        }
    }
    out.push_str(&merged);
}

/// Replaces `delete` characters at `at` with `insert`.
#[derive(Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub at: usize,
    pub delete: usize,
    pub insert: String,
}

/// The edits that turn `old` into `new`, in ascending order. Positions count characters of `old`.
/// Edits are as small as possible, so they get along with parallel edits of the same line.
pub fn text_edits(old: &str, new: &str) -> Vec<TextEdit> {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let owned: Vec<String> = old_lines.iter().map(|l| l.to_string()).collect();
    let header_end = frontmatter_len(&owned);

    let mut edits = Vec::new();
    let mut at = 0;
    for_each_gap(&old_lines, &new_lines, |pos, gap_old, gap_new, kept| {
        if gap_old.len() == gap_new.len() && pos >= header_end {
            for (line_old, line_new) in gap_old.iter().zip(gap_new) {
                let (words_old, words_new) = (words(line_old), words(line_new));
                for_each_gap(&words_old, &words_new, |_, a, b, kept| {
                    push_edit(&mut edits, &mut at, &a.concat(), b.concat());
                    at += kept.map_or(0, |w| w.chars().count());
                });
            }
        } else if pos >= header_end {
            // Keep what both ends have in common, e.g. a last line without a line break.
            let (a, b) = (gap_old.concat(), gap_new.concat());
            let (a, b) = (words(&a), words(&b));
            let max = a.len().min(b.len());
            let start = (0..max).take_while(|&i| a[i] == b[i]).count();
            let end = (0..max - start)
                .take_while(|&i| a[a.len() - 1 - i] == b[b.len() - 1 - i])
                .count();
            at += a[..start].concat().chars().count();
            push_edit(
                &mut edits,
                &mut at,
                &a[start..a.len() - end].concat(),
                b[start..b.len() - end].concat(),
            );
            at += a[a.len() - end..].concat().chars().count();
        } else {
            push_edit(&mut edits, &mut at, &gap_old.concat(), gap_new.concat());
        }
        at += kept.map_or(0, |line| line.chars().count());
    });
    edits
}

fn push_edit(edits: &mut Vec<TextEdit>, at: &mut usize, old: &str, new: String) {
    let delete = old.chars().count();
    if delete > 0 || !new.is_empty() {
        edits.push(TextEdit {
            at: *at,
            delete,
            insert: new,
        });
        *at += delete;
    }
}

/// Calls `f(position, old, new, kept)` for the differing parts before each kept element.
fn for_each_gap<'a>(
    old: &[&'a str],
    new: &[&'a str],
    mut f: impl FnMut(usize, &[&'a str], &[&'a str], Option<&'a str>),
) {
    let found = matches(old, new);
    let (mut pos, mut pos_new) = (0, 0);
    for (i, target) in found.iter().enumerate() {
        if let Some(j) = *target {
            f(pos, &old[pos..i], &new[pos_new..j], Some(old[i]));
            (pos, pos_new) = (i + 1, j + 1);
        }
    }
    f(pos, &old[pos..], &new[pos_new..], None);
}

fn split_checkbox(line: &str) -> (Option<char>, String) {
    let Some(open) = line.find('[') else {
        return (None, line.to_string());
    };
    let mut rest = line[open + 1..].chars();
    match (rest.next(), rest.next()) {
        (Some(status @ (' ' | 'x' | 'X' | '/' | '-')), Some(']'))
            if matches!(line[..open].trim(), "-" | "*" | "+") =>
        {
            (Some(status), format!("{}{}", &line[..open], rest.as_str()))
        }
        _ => (None, line.to_string()),
    }
}

/// Splits into words and the whitespace between them, so nothing gets reformatted.
fn words(line: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut start = 0;
    let mut in_space = None;
    for (pos, c) in line.char_indices() {
        let is_space = c.is_whitespace();
        if in_space.is_some_and(|prev| prev != is_space) {
            tokens.push(&line[start..pos]);
            start = pos;
        }
        in_space = Some(is_space);
    }
    if start < line.len() {
        tokens.push(&line[start..]);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::{merge_texts, text_edits};

    #[test]
    fn edits_turn_one_text_into_the_other() {
        let texts = [
            "",
            "a",
            "a\nb",
            "ä ö\n\nü  x\n",
            "ä ß ö\n\nü  y\nz\n",
            "---\nk: 1\n---\nx\n",
            "---\nk: 2\nl: 3\n---\nx y\n",
            "- [ ] t\r\n- u\r\n",
            "- [x] t\r\n",
        ];
        for old in texts {
            for new in texts {
                let mut chars: Vec<char> = old.chars().collect();
                for edit in text_edits(old, new).iter().rev() {
                    chars.splice(edit.at..edit.at + edit.delete, edit.insert.chars());
                }
                assert_eq!(chars.iter().collect::<String>(), new, "{old:?} -> {new:?}");
            }
        }
        let append = text_edits("eins\nzwei\n", "eins neu\nzwei\n");
        assert_eq!((append.len(), append[0].delete), (1, 0));
    }

    #[test]
    fn keeps_edits_from_both_sides() {
        let base = "# T\n\neins  zwei drei\n\nende\n";
        let a = "# T\n\nEINS  zwei drei\n\nende\nneu a\n";
        let b = "# T\n\neins  zwei DREI\n\nende\nneu b\n";
        assert_eq!(
            merge_texts(base, a, b),
            "# T\n\nEINS  zwei DREI\n\nende\nneu a\nneu b\n"
        );
    }

    #[test]
    fn keeps_both_versions_of_a_contradicting_line() {
        assert_eq!(merge_texts("x 1\n", "x 2\n", "x 3\n"), "x 2\nx 3\n");
        assert_eq!(merge_texts("alt\n", "", "alt neu\n"), "alt neu\n");
    }

    #[test]
    fn has_one_value_for_checkboxes_and_properties() {
        assert_eq!(
            merge_texts("- [ ] t\n", "- [/] t\n", "- [x] t\n"),
            "- [x] t\n"
        );
        let head = |v: &str| format!("---\nk: {v}\n---\ntext\n");
        assert_eq!(merge_texts(&head("1"), &head("2"), &head("3")), head("3"));
    }

    #[test]
    fn keeps_blocks_whole_if_both_sides_add_one() {
        let code = |text: &str| format!("```rust\n{text}\n```\n");
        let table = |cell: &str| format!("| k |\n|---|\n| {cell} |\n");
        let base = "vorher\n\n";
        let add = |text: &str| format!("{base}{text}");
        for block in [&code as &dyn Fn(&str) -> String, &|t| {
            format!("$$\n{t}\n$$\n")
        }] {
            let (a, b) = (block("a"), block("b"));
            let merged = merge_texts(base, &add(&a), &add(&b));
            assert_eq!(merged, add(&format!("{a}{b}")));
            let once = merge_texts(base, &add(&a), &add(&format!("{a}{b}")));
            assert_eq!(once, add(&format!("{a}{b}")));
        }
        assert_eq!(
            merge_texts(base, &add(&table("a")), &add(&table("b"))),
            add(&format!("{}\n{}", table("a"), table("b")))
        );
        // Rows added to the same table stay in it.
        let old = table("x");
        assert_eq!(
            merge_texts(&old, &format!("{old}| a |\n"), &format!("{old}| b |\n")),
            format!("{old}| a |\n| b |\n")
        );
    }

    #[test]
    fn large_independent_notes_are_combined_quickly() {
        let note =
            |name: &str| -> String { (0..50_000).map(|i| format!("{name} {i}\n")).collect() };
        let (a, b) = (note("a"), note("b"));
        let start = std::time::Instant::now();
        assert_eq!(merge_texts("", &a, &b), format!("{a}{b}"));
        // Took over 20 seconds when every line was compared with every other line.
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
    }

    #[test]
    fn combines_headers_of_independent_notes() {
        let merged = merge_texts(
            "",
            "---\ntags:\n  - x\n---\n# T\n\nvon A\n",
            "---\ntags:\n  - y\nstatus: neu\n---\n# T\n\nvon B\n",
        );
        let expected = "---\ntags:\n  - x\nstatus: neu\n---\n# T\n\nvon A\n\nvon B\n";
        assert_eq!(merged, expected);
        let merged = merge_texts("", "von A\n", "---\nk: 1\n---\nvon B\n");
        assert_eq!(merged, "---\nk: 1\n---\nvon A\nvon B\n");
    }

    #[test]
    fn respects_line_endings() {
        assert_eq!(merge_texts("a", "a\nb", "a\nc"), "a\nb\nc");
        assert_eq!(
            merge_texts("a\r\n", "a\r\nb\r\n", "x\r\na\r\n"),
            "x\r\na\r\nb\r\n"
        );
    }
}
