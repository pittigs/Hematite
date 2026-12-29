export interface SnippetPart {
  text: string;
  marked: boolean;
}

/**
 * Splits a search snippet at its `<mark>` tags. Everything else is note content and must be
 * shown as plain text, never as HTML.
 */
export function splitSnippet(snippet: string): SnippetPart[] {
  let marked = false;
  const parts: SnippetPart[] = [];
  for (const piece of snippet.split(/(<\/?mark>)/)) {
    if (piece === "<mark>") marked = true;
    else if (piece === "</mark>") marked = false;
    else if (piece) parts.push({ text: piece, marked });
  }
  return parts;
}
