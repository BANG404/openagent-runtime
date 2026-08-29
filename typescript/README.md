# OpenAgent TypeScript SDK

Typed, behavior-free clients and transports for OpenAgent frontends. Runtime
execution, prompts, providers, persistence, and checkpoints remain in the
private OpenAgent Runtime process.

```ts
import { OpenAgentClient } from "@bang404/openagent-sdk";
import { HttpTransport } from "@bang404/openagent-sdk/httpTransport";

const client = new OpenAgentClient(new HttpTransport());
```

Use the version paired with the selected OpenAgent Runtime manifest. Development
snapshots identify the immutable SDK commit that produced both artifacts.
