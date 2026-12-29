import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  adoptSavedBlocks,
  assignExplicitId,
  buildBlockRefCandidates,
  createNewBlock,
} from "../src/components/editor/editorHelpers.ts";
import { splitSnippet } from "../src/utils/snippet.ts";

const block = (id, rawContent, extra = {}) => ({
  ...createNewBlock("doc", 0),
  id,
  rawContent,
  plainText: rawContent,
  ...extra,
});

describe("editor state after a save", () => {
  it("keeps IDs, empty blocks and newer edits", () => {
    const sent = [block("local-1", "eins #tag"), block("local-2", ""), block("local-3", "drei")];
    const edited = { ...sent[2], rawContent: "drei neu" };
    const saved = [block("srv-1", "eins #tag", { tags: ["tag"] }), block("srv-2", "drei")];
    const result = adoptSavedBlocks([sent[0], sent[1], edited], sent, saved, null);
    assert.deepEqual(result.map((b) => b.id), ["local-1", "local-2", "local-3"]);
    assert.deepEqual(result[0].tags, ["tag"]);
    assert.equal(result[1], sent[1]);
    assert.equal(result[2], edited);
  });

  it("applies Markdown shortcuts, but not in the focused block", () => {
    const sent = [block("a", "# Titel")];
    const saved = [block("srv", "Titel", { blockType: "heading", headingLevel: 1 })];
    assert.equal(adoptSavedBlocks(sent, sent, saved, "a")[0], sent[0]);
    const [heading] = adoptSavedBlocks(sent, sent, saved, null);
    assert.equal(heading.blockType, "heading");
    assert.equal(heading.id, "a");
  });

  it("leaves everything alone if the block structure differs", () => {
    const sent = [block("a", "x\n\ny")];
    assert.equal(adoptSavedBlocks(sent, sent, [block("1", "x"), block("2", "y")], null), sent);
  });
});

describe("block references", () => {
  it("assigns a permanent ID and updates children", () => {
    const list = [block("p", "Eltern"), block("k", "Kind", { parentBlockId: "p" })];
    const { blocks, id } = assignExplicitId(list, "p");
    assert.match(id, /^b-[a-z0-9]{8}$/);
    assert.equal(blocks[0].id, id);
    assert.equal(blocks[0].hasExplicitId, true);
    assert.equal(blocks[1].parentBlockId, id);
    assert.equal(assignExplicitId(blocks, id).id, id);
  });

  it("does not offer outdated search hits from the open note", () => {
    const menu = { kind: "blockRef", blockId: "x", query: "abc", triggerStart: 0, triggerEnd: 5 };
    const hit = { blockId: "old", docTitle: "A", docPath: "a.md", plainText: "abc", snippet: "abc" };
    const found = buildBlockRefCandidates(menu, [], "A", "a.md", [hit, { ...hit, blockId: "r", docPath: "b.md" }]);
    assert.deepEqual(found.map((c) => c.blockId), ["r"]);
  });
});

describe("search snippets", () => {
  it("keeps note content as plain text", () => {
    assert.deepEqual(splitSnippet("a <b>x</b> <mark>treffer</mark>"), [
      { text: "a <b>x</b> ", marked: false },
      { text: "treffer", marked: true },
    ]);
  });
});
