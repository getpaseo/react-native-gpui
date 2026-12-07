import type { GpuiDriverClient } from './client.js';
import type { ParsedTarget, ResolvedTarget, SnapshotNodeRef } from './types.js';

export function parseTarget(raw: string): ParsedTarget {
  if (/^@e\d+$/u.test(raw)) {
    return { kind: 'ref', ref: raw };
  }
  if (raw.startsWith('tag:')) {
    const rest = raw.slice(4);
    if (!/^-?\d+$/u.test(rest)) {
      throw new Error(
        `Invalid target "${raw}". Expected @eN, #testID, testID:<id>, or tag:<n>.`,
      );
    }
    return { kind: 'tag', tag: Number(rest) };
  }
  if (raw.startsWith('#')) {
    const id = raw.slice(1);
    if (!id) {
      throw new Error(
        `Invalid target "${raw}". Expected @eN, #testID, testID:<id>, or tag:<n>.`,
      );
    }
    return { kind: 'testID', testID: id };
  }
  if (raw.startsWith('testID:')) {
    const id = raw.slice(7);
    if (!id) {
      throw new Error(
        `Invalid target "${raw}". Expected @eN, #testID, testID:<id>, or tag:<n>.`,
      );
    }
    return { kind: 'testID', testID: id };
  }
  throw new Error(
    `Invalid target "${raw}". Expected @eN, #testID, testID:<id>, or tag:<n>.`,
  );
}

export async function resolveTarget(
  raw: string,
  client: GpuiDriverClient,
  refs?: Record<string, SnapshotNodeRef>,
): Promise<ResolvedTarget> {
  const parsed = parseTarget(raw);
  if (parsed.kind === 'ref') {
    const entry = refs?.[parsed.ref];
    if (!entry) {
      throw new Error(
        `Unknown ref ${parsed.ref}. Run "agent-gpui snapshot" first.`,
      );
    }
    return { tag: entry.tag, source: raw };
  }
  if (parsed.kind === 'tag') {
    return { tag: parsed.tag, source: raw };
  }

  const matches = await client.query('testID', parsed.testID, { exact: true });
  if (matches.length === 0) {
    throw new Error(`No element found with testID "${parsed.testID}"`);
  }
  const visible = matches.filter(match => match.visible);
  const candidates = visible.length > 0 ? visible : matches;
  if (candidates.length > 1) {
    throw new Error(
      `Multiple visible elements (${candidates.length}) matched testID "${parsed.testID}"`,
    );
  }
  return { tag: candidates[0].tag, source: raw, match: candidates[0] };
}
