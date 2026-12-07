import { describe, expect, it } from 'vitest';
import { diffSnapshots, projectSnapshot } from './snapshot.js';
import type { TreeResponse } from './types.js';

const sampleTree: TreeResponse = {
  surface: 1,
  generation: 1,
  children: [
    {
      tag: 10,
      component: 'View',
      testID: '',
      text: '',
      role: '',
      label: '',
      frame: [0, 0, 800, 600],
      children: [
        {
          tag: 11,
          component: 'View',
          testID: 'sidebar',
          text: '',
          role: 'navigation',
          label: 'Sidebar',
          frame: [0, 0, 200, 600],
          children: [
            {
              tag: 12,
              component: 'View',
              testID: 'nav-home',
              text: 'Home',
              role: 'button',
              label: '',
              interactive: true,
              state: { disabled: false, selected: true, checked: null },
              frame: [10, 10, 180, 32],
              children: [],
            },
            {
              tag: 13,
              component: 'Text',
              testID: '',
              text: 'Status: Ready',
              role: '',
              label: '',
              frame: [10, 50, 180, 20],
              children: [],
            },
          ],
        },
        {
          tag: 20,
          component: 'View',
          testID: 'main-form',
          text: '',
          role: '',
          label: '',
          frame: [200, 0, 600, 600],
          children: [
            {
              tag: 21,
              component: 'TextInput',
              testID: 'email-input',
              text: 'alice@example.com',
              role: '',
              label: 'Email',
              interactive: true,
              frame: [220, 20, 300, 36],
              children: [],
            },
            {
              tag: 22,
              component: 'View',
              testID: 'retry-btn',
              text: 'Retry',
              role: 'button',
              label: '',
              interactive: true,
              state: { disabled: true, selected: false, checked: null },
              frame: [220, 70, 100, 36],
              children: [],
            },
          ],
        },
      ],
    },
  ],
};

describe('projectSnapshot', () => {
  it('renders compact tree with @eN refs, focus marker, state, and elides anonymous wrappers', () => {
    const snap = projectSnapshot(sampleTree, { focusedTag: 21 });
    expect(snap.lines).toEqual([
      '@e1 [navigation] "Sidebar" #sidebar',
      '  @e2 [button] "Home" #nav-home (selected)',
      '  @e3 [text] "Status: Ready"',
      '@e4 [view] #main-form',
      '  @e5 [textbox] "alice@example.com" #email-input (focused)',
      '  @e6 [button] "Retry" #retry-btn (disabled)',
    ]);
    expect(snap.refs['@e2']?.tag).toBe(12);
    expect(snap.refs['@e5']?.tag).toBe(21);
    expect(snap.refs['@e5']?.focused).toBe(true);
  });

  it('filters to interactive elements when interactive=true (-i)', () => {
    const snap = projectSnapshot(
      sampleTree,
      { focusedTag: 21 },
      { interactive: true },
    );
    expect(snap.lines).toEqual([
      '@e1 [button] "Home" #nav-home (selected)',
      '@e2 [textbox] "alice@example.com" #email-input (focused)',
      '@e3 [button] "Retry" #retry-btn (disabled)',
    ]);
    expect(Object.keys(snap.refs)).toEqual(['@e1', '@e2', '@e3']);
    expect(snap.refs['@e2']?.tag).toBe(21);
  });

  it('scopes snapshot by scopeTestId or scopeTag and throws when missing', () => {
    const scoped = projectSnapshot(sampleTree, null, {
      scopeTestId: 'sidebar',
    });
    expect(scoped.lines).toEqual([
      '@e1 [navigation] "Sidebar" #sidebar',
      '  @e2 [button] "Home" #nav-home (selected)',
      '  @e3 [text] "Status: Ready"',
    ]);

    const byTag = projectSnapshot(sampleTree, null, {
      scopeTag: 20,
      interactive: true,
    });
    expect(byTag.lines).toEqual([
      '@e1 [textbox] "alice@example.com" #email-input',
      '@e2 [button] "Retry" #retry-btn (disabled)',
    ]);

    expect(() =>
      projectSnapshot(sampleTree, null, { scopeTestId: 'does-not-exist' }),
    ).toThrow(/scope target not found/i);
  });
});

describe('diffSnapshots', () => {
  it('produces concise + / - line diff and detects unchanged snapshots', () => {
    const before = projectSnapshot(
      sampleTree,
      { focusedTag: 21 },
      { interactive: true },
    );
    const unchanged = diffSnapshots(before, before.text);
    expect(unchanged.changed).toBe(false);
    expect(unchanged.additions).toBe(0);
    expect(unchanged.removals).toBe(0);

    const mutated = structuredClone(sampleTree);
    mutated.children[0].children[1].children[1].state = {
      disabled: false,
      selected: false,
      checked: null,
    };
    const after = projectSnapshot(
      mutated,
      { focusedTag: 22 },
      { interactive: true },
    );
    const diff = diffSnapshots(before.text, after);
    expect(diff.changed).toBe(true);
    expect(diff.removals).toBe(2);
    expect(diff.additions).toBe(2);
    expect(diff.text).toContain(
      '- @e2 [textbox] "alice@example.com" #email-input (focused)',
    );
    expect(diff.text).toContain(
      '+ @e2 [textbox] "alice@example.com" #email-input',
    );
    expect(diff.text).toContain('- @e3 [button] "Retry" #retry-btn (disabled)');
    expect(diff.text).toContain('+ @e3 [button] "Retry" #retry-btn (focused)');
  });
});
