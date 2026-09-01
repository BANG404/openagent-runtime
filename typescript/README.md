# OpenAgent Internal TypeScript Client

Private typed, behavior-free clients and transports for pinned OpenAgent
frontends. This source is not published as `@bang404/openagent-sdk`. Runtime
execution, prompts, providers, persistence, and checkpoints remain in the
private OpenAgent Runtime process.

```ts
import { OpenAgentClient } from "./src/client";
import { HttpTransport } from "./src/httpTransport";

const client = new OpenAgentClient(new HttpTransport());
```

Use the version paired with the selected OpenAgent Runtime manifest. Development
snapshots identify the immutable SDK commit that produced both artifacts.
