const text = await Bun.file(new URL("../openapi.yaml", import.meta.url)).text();
const document = Bun.YAML.parse(text) as {
  openapi?: string;
  paths?: Record<string, unknown>;
  components?: {
    schemas?: {
      Capabilities?: {
        properties?: { protocol_version?: { const?: number } };
      };
    };
  };
};

if (document.openapi !== "3.1.0") throw new Error("Harness OpenAPI must use version 3.1.0");
for (const path of [
  "/v1/capabilities",
  "/v1/workspaces",
  "/v1/sessions",
  "/v1/sessions/{session_id}/runs",
  "/v1/runs/{run_id}",
  "/v1/runs/{run_id}/events",
  "/v1/runs/{run_id}/cancel",
  "/v1/runs/{run_id}/interrupts/{interrupt_id}/response",
]) {
  if (!document.paths?.[path]) throw new Error(`Harness OpenAPI is missing ${path}`);
}
const protocol = document.components?.schemas?.Capabilities?.properties?.protocol_version?.const;
if (protocol !== 2) throw new Error(`Unexpected OpenAPI protocol version: ${protocol}`);
console.log("Harness OpenAPI contract is valid");
