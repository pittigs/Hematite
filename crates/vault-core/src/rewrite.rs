//! Writes edited blocks back into an existing Markdown file. Everything the user did not touch
//! is copied byte for byte from the file; only changed blocks are rendered again.

use crate::frontmatter::{remove_frontmatter_property, upsert_frontmatter_property};
use crate::model::{Block, BlockType};
use crate::parser::{frontmatter_scalar_text, render_block, ParsedDocument};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};

/// Above this size the exact diff table would get too large and a greedy match is used instead.
const MAX_LCS_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Origin {
    /// Identical to this block of the file.
    Same(usize),
    /// Edited version of this block of the file.
    Edited(usize),
    New,
}

impl Origin {
    fn index(self) -> Option<usize> {
        match self {
            Origin::Same(i) | Origin::Edited(i) => Some(i),
            Origin::New => None,
        }
    }
}

/// Applies `frontmatter` and `blocks` to `base_md`, whose parsed form is `base`.
pub fn merge_blocks_into_markdown(
    base_md: &str,
    base: &ParsedDocument,
    frontmatter: &BTreeMap<String, Value>,
    blocks: &[Block],
) -> String {
    let nl = if base_md.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    // Empty paragraphs have no Markdown representation.
    let blocks: Vec<&Block> = blocks
        .iter()
        .filter(|b| b.block_type != BlockType::Paragraph || !b.raw_content.trim().is_empty())
        .collect();
    let origins = match_blocks(base, &blocks);

    let mut out = merge_frontmatter(base_md, base, frontmatter);
    match base.spans.first() {
        Some(&(first_start, _)) => out.push_str(&base_md[base.body_start..first_start]),
        None if blocks.is_empty() => out.push_str(&base_md[base.body_start..]),
        None if !out.is_empty() => out.push_str(nl),
        None => {}
    }

    let mut prev_marker: Option<(u32, String)> = None;
    for (pos, block) in blocks.iter().enumerate() {
        let source = origins[pos].index().map(|i| {
            let (start, end) = base.spans[i];
            (&base.blocks[i].block, &base_md[start..end])
        });
        let text = match (origins[pos], source) {
            (Origin::Same(_), Some((_, src))) => src.to_string(),
            (_, source) => render_edited(block, source, prev_marker.as_ref()).replace('\n', nl),
        };
        prev_marker = is_list_like(block)
            .then(|| list_marker(&text).map(|(_, m)| (block.depth, m.to_string())))
            .flatten();
        out.push_str(&text);

        if let Some(next) = blocks.get(pos + 1) {
            match original_gap(base_md, base, &origins, pos, block, next) {
                Some(gap) => out.push_str(gap),
                None if is_list_like(block) && is_list_like(next) => out.push_str(nl),
                None => {
                    out.push_str(nl);
                    out.push_str(nl);
                }
            }
        }
    }

    match (origins.last().and_then(|o| o.index()), base.spans.last()) {
        (Some(last), Some(&(_, end))) if last + 1 == base.spans.len() => {
            out.push_str(&base_md[end..]);
        }
        _ if !blocks.is_empty() => out.push_str(nl),
        _ => {}
    }
    out
}

fn is_list_like(block: &Block) -> bool {
    matches!(block.block_type, BlockType::ListItem | BlockType::TaskItem)
}

/// The original text between two blocks, if they were neighbours in the file and it still separates them.
fn original_gap<'a>(
    base_md: &'a str,
    base: &ParsedDocument,
    origins: &[Origin],
    pos: usize,
    block: &Block,
    next: &Block,
) -> Option<&'a str> {
    let (a, b) = (origins[pos].index()?, origins[pos + 1].index()?);
    if b != a + 1 {
        return None;
    }
    let gap = &base_md[base.spans[a].1..base.spans[b].0];
    let same_types = base.blocks[a].block.block_type == block.block_type
        && base.blocks[b].block.block_type == next.block_type;
    (same_types || gap.matches('\n').count() > 1).then_some(gap)
}

fn status_of(block: &Block) -> Option<&'static str> {
    block.task.as_ref().map(|t| t.status.as_str())
}

/// Equal apart from the task status.
fn same_text(a: &Block, b: &Block) -> bool {
    a.block_type == b.block_type
        && a.depth == b.depth
        && a.heading_level == b.heading_level
        && a.code_lang.as_deref().unwrap_or("") == b.code_lang.as_deref().unwrap_or("")
        && a.raw_content == b.raw_content
        && a.has_explicit_id == b.has_explicit_id
        && (!a.has_explicit_id || a.id == b.id)
}

fn same_block(a: &Block, b: &Block) -> bool {
    same_text(a, b) && status_of(a) == status_of(b)
}

fn match_blocks(base: &ParsedDocument, blocks: &[&Block]) -> Vec<Origin> {
    let old: Vec<&Block> = base.blocks.iter().map(|pb| &pb.block).collect();
    let mut origins = vec![Origin::New; blocks.len()];

    let mut prefix = 0;
    while prefix < old.len() && prefix < blocks.len() && same_block(old[prefix], blocks[prefix]) {
        origins[prefix] = Origin::Same(prefix);
        prefix += 1;
    }
    let (mut old_end, mut new_end) = (old.len(), blocks.len());
    while old_end > prefix && new_end > prefix && same_block(old[old_end - 1], blocks[new_end - 1])
    {
        old_end -= 1;
        new_end -= 1;
        origins[new_end] = Origin::Same(old_end);
    }
    for (o, n) in common_blocks(&old[prefix..old_end], &blocks[prefix..new_end]) {
        origins[prefix + n] = Origin::Same(prefix + o);
    }

    // Pair the remaining blocks between two unchanged ones with their previous version.
    let mut start = prefix;
    let mut old_start = prefix;
    while start < new_end {
        if let Origin::Same(o) = origins[start] {
            old_start = o + 1;
            start += 1;
            continue;
        }
        let end = (start..new_end)
            .find(|&k| origins[k] != Origin::New)
            .unwrap_or(new_end);
        let gap_end = match origins.get(end) {
            Some(Origin::Same(o)) if end < new_end => *o,
            _ => old_end,
        };
        let mut candidates: Vec<usize> = (old_start..gap_end).collect();
        if candidates.len() == end - start {
            for (k, o) in (start..end).zip(candidates) {
                origins[k] = Origin::Edited(o);
            }
        } else {
            for k in start..end {
                if let Some(p) = candidates.iter().position(|&o| old[o].id == blocks[k].id) {
                    origins[k] = Origin::Edited(candidates.remove(p));
                }
            }
        }
        start = end;
    }
    origins
}

/// Longest common subsequence as `(old, new)` index pairs.
fn common_blocks(old: &[&Block], new: &[&Block]) -> Vec<(usize, usize)> {
    let (n, m) = (old.len(), new.len());
    let mut pairs = Vec::new();
    if n == 0 || m == 0 {
        return pairs;
    }
    if n.saturating_mul(m) > MAX_LCS_CELLS {
        let mut by_text: HashMap<&str, VecDeque<usize>> = HashMap::new();
        for (i, b) in old.iter().enumerate() {
            by_text
                .entry(b.raw_content.as_str())
                .or_default()
                .push_back(i);
        }
        let mut cursor = 0;
        for (j, b) in new.iter().enumerate() {
            let Some(queue) = by_text.get_mut(b.raw_content.as_str()) else {
                continue;
            };
            while queue.front().is_some_and(|&i| i < cursor) {
                queue.pop_front();
            }
            if let Some(&i) = queue.front() {
                if same_block(old[i], b) {
                    queue.pop_front();
                    pairs.push((i, j));
                    cursor = i + 1;
                }
            }
        }
        return pairs;
    }

    let width = m + 1;
    let mut table = vec![0u32; (n + 1) * width];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i * width + j] = if same_block(old[i], new[j]) {
                1 + table[(i + 1) * width + j + 1]
            } else {
                table[(i + 1) * width + j].max(table[i * width + j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if same_block(old[i], new[j]) {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[(i + 1) * width + j] >= table[i * width + j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// Splits a list line into its indentation and marker (`-`, `*`, `+`, `12.`).
fn list_marker(source: &str) -> Option<(&str, &str)> {
    let trimmed = source.trim_start_matches([' ', '\t']);
    let indent = &source[..source.len() - trimmed.len()];
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    let len = match trimmed.as_bytes().get(digits) {
        Some(b'.') if digits > 0 => digits + 1,
        Some(b'-' | b'*' | b'+') if digits == 0 => 1,
        _ => return None,
    };
    Some((indent, &trimmed[..len]))
}

fn next_marker(marker: &str) -> String {
    match marker.strip_suffix('.').and_then(|n| n.parse::<u64>().ok()) {
        Some(n) => format!("{}.", n.saturating_add(1)),
        None => marker.to_string(),
    }
}

fn render_edited(
    block: &Block,
    source: Option<(&Block, &str)>,
    prev_marker: Option<&(u32, String)>,
) -> String {
    let default_indent = "  ".repeat(block.depth as usize);
    if !is_list_like(block) {
        return render_block(block, &default_indent, "-");
    }
    if let Some((old, src)) =
        source.filter(|(old, _)| is_list_like(old) && old.depth == block.depth)
    {
        if let Some((indent, marker)) = list_marker(src) {
            if same_text(old, block) {
                if let Some(text) = replace_checkbox(block, src, indent.len() + marker.len()) {
                    return text;
                }
            }
            return render_block(block, indent, marker);
        }
    }
    match prev_marker {
        Some((depth, marker)) if *depth == block.depth => {
            render_block(block, &default_indent, &next_marker(marker))
        }
        _ => render_block(block, &default_indent, "-"),
    }
}

/// Changes only the character inside `[ ]`.
fn replace_checkbox(block: &Block, source: &str, marker_end: usize) -> Option<String> {
    let task = block.task.as_ref()?;
    let rest = &source[marker_end..];
    let open = marker_end + (rest.len() - rest.trim_start().len());
    let bytes = source.as_bytes();
    if bytes.get(open) != Some(&b'[')
        || bytes.get(open + 2) != Some(&b']')
        || !bytes[open + 1].is_ascii()
    {
        return None;
    }
    Some(format!(
        "{}{}{}",
        &source[..open],
        task.status.to_checkbox_marker(),
        &source[open + 3..]
    ))
}

/// JavaScript does not distinguish `1` from `1.0`.
fn same_value(a: &Value, b: &Value) -> bool {
    a == b || matches!((a.as_f64(), b.as_f64()), (Some(x), Some(y)) if x == y)
}

fn merge_frontmatter(
    base_md: &str,
    base: &ParsedDocument,
    wanted: &BTreeMap<String, Value>,
) -> String {
    let mut head = base_md[..base.body_start].to_string();
    let current = &base.document.frontmatter;
    for key in current.keys().filter(|k| !wanted.contains_key(*k)) {
        head = remove_frontmatter_property(&head, key);
    }
    for (key, value) in wanted {
        if !current.get(key).is_some_and(|old| same_value(old, value)) {
            head = upsert_frontmatter_property(&head, key, &frontmatter_scalar_text(value));
        }
    }
    // A newly created header needs a blank line only if the body does not bring one.
    if base.body_start == 0 && !head.is_empty() && base.spans.is_empty() {
        head = head.trim_end().to_string() + "\n";
    }
    head
}
