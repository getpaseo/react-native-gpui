import type {
  FocusReadout,
  ProjectedSnapshot,
  SnapshotDiff,
  SnapshotDiffLine,
  SnapshotNodeEntry,
  SnapshotNodeRef,
  SnapshotOptions,
  TreeNode,
  TreeResponse,
} from './types.js';

const INTERACTIVE_ROLES = new Set([
  'button',
  'link',
  'textbox',
  'searchbox',
  'checkbox',
  'radio',
  'switch',
  'combobox',
  'menuitem',
  'tab',
  'slider',
  'spinbutton',
  'option',
  'treeitem',
]);

function isTreeResponse(input: TreeResponse | TreeNode): input is TreeResponse {
  return !('tag' in input);
}

function findNode(
  nodes: TreeNode[],
  predicate: (node: TreeNode) => boolean,
): TreeNode | null {
  for (const node of nodes) {
    if (predicate(node)) return node;
    const nested = findNode(node.children ?? [], predicate);
    if (nested) return nested;
  }
  return null;
}

function resolveDisplayRole(node: TreeNode): string {
  if (node.role) return node.role.toLowerCase();
  if (node.component === 'TextInput') return 'textbox';
  if (node.component === 'ScrollView') return 'scrollview';
  if (node.component === 'Text') return 'text';
  if (node.component === 'Image') return 'image';
  return node.component.toLowerCase();
}

function isInteractiveNode(node: TreeNode, focused: boolean): boolean {
  if (focused) return true;
  if (node.interactive) return true;
  if (node.component === 'TextInput') return true;
  if (node.contentSize != null || node.scrollOffset !== undefined) return true;
  if (node.role && INTERACTIVE_ROLES.has(node.role.toLowerCase())) return true;
  return false;
}

function normalizeInlineText(value: string): string {
  return value.replace(/\s+/gu, ' ').trim();
}

function formatLine(
  ref: string,
  node: TreeNode,
  depth: number,
  focused: boolean,
  includeBounds: boolean,
): string {
  const indent = '  '.repeat(depth);
  const role = resolveDisplayRole(node);
  const rawText = node.text || node.label || '';
  const text = rawText ? normalizeInlineText(rawText) : '';
  const parts: string[] = [`${indent}${ref} [${role}]`];
  if (text) parts.push(JSON.stringify(text));
  if (node.testID) parts.push(`#${node.testID}`);

  const flags: string[] = [];
  if (focused) flags.push('focused');
  if (node.state?.disabled) flags.push('disabled');
  if (node.state?.selected) flags.push('selected');
  if (node.state?.checked === true) flags.push('checked');
  else if (node.state?.checked === 'mixed') flags.push('checked=mixed');
  if (node.state?.expanded === true) flags.push('expanded');
  if (includeBounds && node.frame) {
    const [x, y, w, h] = node.frame;
    flags.push(
      `${Math.round(x)},${Math.round(y)} ${Math.round(w)}x${Math.round(h)}`,
    );
  }
  if (flags.length > 0) parts.push(`(${flags.join(', ')})`);
  return parts.join(' ');
}

export function projectSnapshot(
  tree: TreeResponse | TreeNode,
  focusReadout?: FocusReadout | null,
  options: SnapshotOptions = {},
): ProjectedSnapshot {
  const roots = isTreeResponse(tree) ? (tree.children ?? []) : [tree];
  let scopedRoots = roots;

  if (options.scopeTag !== undefined) {
    const match = findNode(roots, node => node.tag === options.scopeTag);
    if (!match) {
      throw new Error(
        `Snapshot scope target not found: tag:${options.scopeTag}`,
      );
    }
    scopedRoots = [match];
  } else if (options.scopeTestId !== undefined) {
    const match = findNode(roots, node => node.testID === options.scopeTestId);
    if (!match) {
      throw new Error(
        `Snapshot scope target not found: #${options.scopeTestId}`,
      );
    }
    scopedRoots = [match];
  }

  const focusedTag =
    focusReadout?.focusedTag ?? focusReadout?.focusedNode?.tag ?? null;
  const interactiveOnly = Boolean(options.interactive);
  const includeBounds = Boolean(options.includeBounds);

  let nextRefIndex = 1;
  const refs: Record<string, SnapshotNodeRef> = {};
  const nodes: SnapshotNodeEntry[] = [];
  const lines: string[] = [];

  const visit = (node: TreeNode, depth: number) => {
    const focused = focusedTag !== null && node.tag === focusedTag;
    const interactive = isInteractiveNode(node, focused);
    const hasMetadata = Boolean(
      node.testID ||
      node.role ||
      node.label ||
      node.text ||
      node.state?.disabled ||
      node.state?.selected ||
      node.state?.checked != null ||
      node.state?.expanded === true,
    );

    const shouldEmit = interactiveOnly
      ? interactive
      : interactive || hasMetadata;
    let nextDepth = depth;

    if (shouldEmit) {
      const ref = `@e${nextRefIndex++}`;
      const emitDepth = interactiveOnly ? 0 : depth;
      const line = formatLine(ref, node, emitDepth, focused, includeBounds);
      const entry: SnapshotNodeRef = {
        ref,
        tag: node.tag,
        component: node.component,
        testID: node.testID,
        role: resolveDisplayRole(node),
        label: node.label,
        text: node.text,
        focused,
        disabled: Boolean(node.state?.disabled),
        selected: Boolean(node.state?.selected),
        checked: node.state?.checked ?? null,
        frame: node.frame,
      };
      refs[ref] = entry;
      nodes.push({ ...entry, depth: emitDepth, line });
      lines.push(line);
      nextDepth = depth + 1;
    }

    for (const child of node.children ?? []) {
      visit(child, nextDepth);
    }
  };

  for (const root of scopedRoots) {
    visit(root, 0);
  }

  return {
    text: lines.join('\n'),
    lines,
    refs,
    nodes,
  };
}

function toLines(snapshot: string | ProjectedSnapshot): string[] {
  if (typeof snapshot !== 'string') return snapshot.lines;
  return snapshot === '' ? [] : snapshot.split('\n');
}

export function diffSnapshots(
  before: string | ProjectedSnapshot,
  after: string | ProjectedSnapshot,
): SnapshotDiff {
  const a = toLines(before);
  const b = toLines(after);
  const m = a.length;
  const n = b.length;

  // Classic LCS table so small UI snapshots produce deterministic +/- line diffs.
  const dp: number[][] = Array.from({ length: m + 1 }, () =>
    new Array<number>(n + 1).fill(0),
  );
  for (let i = m - 1; i >= 0; i--) {
    for (let j = n - 1; j >= 0; j--) {
      if (a[i] === b[j]) {
        dp[i][j] = dp[i + 1][j + 1] + 1;
      } else {
        dp[i][j] = Math.max(dp[i + 1][j], dp[i][j + 1]);
      }
    }
  }

  const diffLines: SnapshotDiffLine[] = [];
  let i = 0;
  let j = 0;
  let additions = 0;
  let removals = 0;
  while (i < m && j < n) {
    if (a[i] === b[j]) {
      diffLines.push({ kind: 'same', line: a[i] });
      i++;
      j++;
    } else if (dp[i + 1][j] >= dp[i][j + 1]) {
      diffLines.push({ kind: 'remove', line: a[i] });
      removals++;
      i++;
    } else {
      diffLines.push({ kind: 'add', line: b[j] });
      additions++;
      j++;
    }
  }
  while (i < m) {
    diffLines.push({ kind: 'remove', line: a[i++] });
    removals++;
  }
  while (j < n) {
    diffLines.push({ kind: 'add', line: b[j++] });
    additions++;
  }

  const changed = additions > 0 || removals > 0;
  const formatted = changed
    ? diffLines
        .filter(entry => entry.kind !== 'same')
        .map(entry => `${entry.kind === 'add' ? '+' : '-'} ${entry.line}`)
        .join('\n')
    : '';

  return {
    changed,
    additions,
    removals,
    lines: diffLines,
    text: formatted,
  };
}
