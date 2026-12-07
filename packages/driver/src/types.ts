export type NodeState = {
  disabled: boolean;
  selected: boolean;
  checked?: boolean | 'mixed' | null;
  expanded?: boolean | null;
};

export type TreeNode = {
  tag: number;
  component: string;
  testID: string;
  text: string;
  role: string;
  label: string;
  frame: [number, number, number, number];
  state?: NodeState;
  interactive?: boolean;
  native?: boolean;
  contentSize?: [number, number] | null;
  scrollOffset?: [number, number];
  scrollIndicatorShown?: boolean;
  intrinsicSize?: [number, number] | null;
  backgroundColor?: number;
  opacity?: number;
  children: TreeNode[];
};

export type TreeResponse = {
  surface: number;
  generation: number;
  children: TreeNode[];
};

export type QueryMatch = {
  tag: number;
  component: string;
  testID: string;
  text: string;
  role: string;
  label: string;
  frame: { x: number; y: number; width: number; height: number };
  visible: boolean;
  enabled: boolean;
  state: NodeState;
};

export type FocusReadout = {
  mirrorIsFocused?: boolean | null;
  focusedTag?: number | null;
  focusedNode?: {
    tag: number;
    testID: string;
    component: string;
    role: string;
    label: string;
  } | null;
  [key: string]: unknown;
};

export type NodeProps = {
  tag: number;
  component: string;
  testID: string;
  text: string;
  disabled?: boolean;
  accessibilityLabel?: string;
  accessibilityRole?: string;
  frame: { x: number; y: number; width: number; height: number } | null;
  [key: string]: unknown;
};

export type DriverHello = {
  protocol: number;
  platform?: string;
  scale?: number;
  capture?: boolean;
  generation?: number;
  animationsDisabled?: boolean;
  windowSize?: { width: number; height: number };
  appName?: string;
};

export type ModifiersState = {
  control?: boolean;
  alt?: boolean;
  shift?: boolean;
  platform?: boolean;
  function?: boolean;
};

export type ClickOptions = {
  button?: 'left' | 'right' | 'middle' | 'back' | 'forward';
  clickCount?: number;
  modifiers?: ModifiersState;
};

export type WheelOptions = {
  lines?: boolean;
  modifiers?: ModifiersState;
};

export type IdleOptions = {
  timeout?: number;
  ignoreUrls?: readonly string[];
  ignore?: readonly string[];
};

export type IdleStatus = {
  idle: boolean;
  stableFrames: number;
  busySources: Array<{ source: string; detail: string }>;
  trackedSources?: string[];
  untrackedSources?: string[];
  timeout?: boolean;
};

export type PerfMonitorMetrics = {
  enabled: boolean;
  uiFps: number;
  jsFps: number;
  memoryBytes: number;
  mountedViews: number;
  lastMountMs: number;
};

export type LogEntry = {
  seq: number;
  timestampMs: number;
  level: 'error' | 'warn' | 'info' | 'debug' | 'trace' | string;
  target: string;
  message: string;
};

export type LogsResponse = {
  entries: LogEntry[];
  nextSeq: number;
  dropped: number;
};

export type WindowBounds = {
  x: number;
  y: number;
  width: number;
  height: number;
  hidden: boolean;
};

export type ConnectDriverOptions = {
  endpoint: string;
  token: string;
  timeout?: number;
};

export type LaunchAppOptions = {
  executable: string;
  bundle?: string;
  args?: string[];
  env?: Record<string, string | undefined>;
  offscreen?: boolean;
  headed?: boolean;
  logFile?: string;
  timeout?: number;
  disableAnimations?: boolean;
  idleOptions?: IdleOptions;
};

export type SnapshotNodeRef = {
  ref: string;
  tag: number;
  component: string;
  testID: string;
  role: string;
  label: string;
  text: string;
  focused: boolean;
  disabled: boolean;
  selected: boolean;
  checked: boolean | 'mixed' | null;
  frame?: [number, number, number, number];
};

export type SnapshotNodeEntry = SnapshotNodeRef & {
  depth: number;
  line: string;
};

export type SnapshotOptions = {
  interactive?: boolean;
  scopeTag?: number;
  scopeTestId?: string;
  includeBounds?: boolean;
};

export type ProjectedSnapshot = {
  text: string;
  lines: string[];
  refs: Record<string, SnapshotNodeRef>;
  nodes: SnapshotNodeEntry[];
};

export type SnapshotDiffLine = {
  kind: 'same' | 'add' | 'remove';
  line: string;
};

export type SnapshotDiff = {
  changed: boolean;
  additions: number;
  removals: number;
  lines: SnapshotDiffLine[];
  text: string;
};

export type SessionData = {
  endpoint: string;
  token: string;
  pid?: number;
  logFile?: string;
  executable?: string;
  refs: Record<string, SnapshotNodeRef>;
  lastSnapshot?: string;
  lastSnapshotOptions?: SnapshotOptions;
};

export type ParsedTarget =
  | { kind: 'ref'; ref: string }
  | { kind: 'testID'; testID: string }
  | { kind: 'tag'; tag: number };

export type ResolvedTarget = {
  tag: number;
  source: string;
  match?: QueryMatch;
};
