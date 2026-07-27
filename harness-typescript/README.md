# OpenAgent Harness Client

Thin TypeScript client for the private OpenAgent runtime. The package contains
only the public wire contract and process-management helpers; the agent loop,
prompts, providers, tools, persistence, and checkpoint implementation remain in
the private `openagent-server` binary.

```ts
import { spawnOpenAgent } from "@bang404/openagent-harness/node";

const agent = await spawnOpenAgent({ workspace: process.cwd() });
const [workspace] = await agent.client.listWorkspaces();
const session = await agent.client.createSession(workspace.id);
const result = await agent.client.runToCompletion(session.session_id, {
  input: "Fix the failing tests",
});
console.log(result.status);
await agent.stop();
```

The daemon listens on an ephemeral loopback port and uses a process-scoped
Bearer token. Do not expose the endpoint or token to untrusted code.
