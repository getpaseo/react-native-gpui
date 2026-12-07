import { describe, expect, it } from 'vitest';
import { parseTarget, resolveTarget } from './target.js';
import type { GpuiDriverClient } from './client.js';
import type { QueryMatch, SnapshotNodeRef } from './types.js';

function fakeClient(matches: QueryMatch[]): GpuiDriverClient {
  return {
    query: async () => matches,
  } as unknown as GpuiDriverClient;
}

describe('parseTarget', () => {
  it('parses @eN refs, #testID, testID:<id>, and tag:<n>', () => {
    expect(parseTarget('@e1')).toEqual({ kind: 'ref', ref: '@e1' });
    expect(parseTarget('#retry-btn')).toEqual({
      kind: 'testID',
      testID: 'retry-btn',
    });
    expect(parseTarget('testID:retry-btn')).toEqual({
      kind: 'testID',
      testID: 'retry-btn',
    });
    expect(parseTarget('tag:42')).toEqual({ kind: 'tag', tag: 42 });
  });

  it('rejects malformed targets', () => {
    expect(() => parseTarget('retry-btn')).toThrow(/Invalid target/);
    expect(() => parseTarget('tag:abc')).toThrow(/Invalid target/);
    expect(() => parseTarget('#')).toThrow(/Invalid target/);
  });
});

describe('resolveTarget', () => {
  const refs: Record<string, SnapshotNodeRef> = {
    '@e1': {
      ref: '@e1',
      tag: 101,
      component: 'View',
      testID: 'submit',
      role: 'button',
      label: 'Submit',
      text: 'Submit',
      focused: false,
      disabled: false,
      selected: false,
      checked: null,
    },
  };

  it('resolves @eN from session refs and fails clearly when missing', async () => {
    const resolved = await resolveTarget('@e1', fakeClient([]), refs);
    expect(resolved.tag).toBe(101);
    await expect(resolveTarget('@e9', fakeClient([]), refs)).rejects.toThrow(
      /Unknown ref @e9/,
    );
  });

  it('resolves tag:<n> directly', async () => {
    const resolved = await resolveTarget('tag:77', fakeClient([]), refs);
    expect(resolved.tag).toBe(77);
  });

  it('resolves #testID preferring visible match and rejects ambiguity', async () => {
    const hiddenAndVisible: QueryMatch[] = [
      {
        tag: 10,
        component: 'View',
        testID: 'cta',
        text: 'Go',
        role: 'button',
        label: 'Go',
        frame: { x: 0, y: 0, width: 100, height: 30 },
        visible: false,
        enabled: true,
        state: { disabled: false, selected: false, checked: null },
      },
      {
        tag: 20,
        component: 'View',
        testID: 'cta',
        text: 'Go',
        role: 'button',
        label: 'Go',
        frame: { x: 0, y: 0, width: 100, height: 30 },
        visible: true,
        enabled: true,
        state: { disabled: false, selected: false, checked: null },
      },
    ];
    const resolved = await resolveTarget('#cta', fakeClient(hiddenAndVisible));
    expect(resolved.tag).toBe(20);

    await expect(resolveTarget('#missing', fakeClient([]))).rejects.toThrow(
      /No element found/,
    );

    const twoVisible = [
      hiddenAndVisible[1],
      { ...hiddenAndVisible[1], tag: 21 },
    ];
    await expect(
      resolveTarget('testID:cta', fakeClient(twoVisible)),
    ).rejects.toThrow(/Multiple visible elements/);
  });
});
