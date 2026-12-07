# @react-native-gpui/driver

Zero-dependency TypeScript driver SDK and `agent-gpui` CLI for inspecting and automating React Native GPUI desktop applications over the built-in `test-driver` WebSocket protocol.

## Requirements

- Node.js `>=22.13.0` (uses native `WebSocket` and `node:*` built-ins).
- A React Native GPUI app built with `--features test-driver`.

## CLI (`agent-gpui`)

The GPUI app's own `test-driver` WebSocket server is the persistent process; `agent-gpui` stores connection metadata and `@eN` snapshot refs in `~/.cache/agent-gpui/<session>.json` (override with `AGENT_GPUI_SESSION_DIR`).

```sh
# Launch an app (or attach to a running dev/test-driver instance)
agent-gpui open ./desktop/target/debug/MyApp --bundle ./desktop/build/index.bundle
agent-gpui connect ws://127.0.0.1:49200 --token "$RN_GPUI_TEST_DRIVER_TOKEN"

# Inspect the UI tree with @eN refs
agent-gpui snapshot -i
agent-gpui snapshot -s "#sidebar"

# Interact using @eN refs, #testID / testID:<id>, or tag:<n>
agent-gpui click @e1
agent-gpui fill @e2 "hello@example.com"
agent-gpui keydown Control && agent-gpui press Tab && agent-gpui keyup Control
agent-gpui scroll down 300

# Inspect state, diff changes, wait, and capture
agent-gpui diff snapshot
agent-gpui get text @e1
agent-gpui get bounds @e1
agent-gpui get focus
agent-gpui perf
agent-gpui logs --limit 50
agent-gpui wait --idle
agent-gpui screenshot out.png
agent-gpui close
```

Global flags: `--session <name>`, `--json`, `--help`.

## TypeScript SDK

```ts
import {
  connectGpuiDriver,
  launchGpuiApp,
  projectSnapshot,
  diffSnapshots,
  SessionStore,
} from '@react-native-gpui/driver';

const client = await launchGpuiApp({
  executable: './desktop/target/debug/MyApp',
  bundle: './desktop/build/index.bundle',
  offscreen: true,
});

const [tree, focus] = await Promise.all([client.tree(), client.focusReadout()]);
const snap = projectSnapshot(tree, focus, { interactive: true });
console.log(snap.text);

await client.click(snap.refs['@e1'].tag);
await client.close();
```

## License

MIT. See [LICENSE](LICENSE).
