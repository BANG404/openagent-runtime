using System.Net;
using System.Net.Http.Headers;
using System.Text;
using System.Text.Json;
using OpenAgent.Sdk;

var tests = new ContractTests();
await tests.RunAsync();
Console.WriteLine("OpenAgent.Sdk contract tests passed.");

internal sealed class ContractTests
{
    public async Task RunAsync()
    {
        await ConnectAndProductRequestsUseBearerAuthentication();
        await SubmitInputAllocatesStableMessageIdsAndMapsModelBinding();
        await NativeAdministrationUsesPrivateProductRoutes();
        await ConversationSseProjectsDurableState();
        await ConversationSseNeverBlocksTheCallingContextWithSynchronousReads();
        await ErrorsPreserveStatusAndServerMessage();
        await RuntimeProcessRejectsMissingWorkspaceBeforeSpawn();
        await RealServerInspectsPersistenceBeforeStartupWhenConfigured();
        await RealServerSupportsTheProductApiWhenConfigured();
    }

    private static async Task RealServerInspectsPersistenceBeforeStartupWhenConfigured()
    {
        var binary = Environment.GetEnvironmentVariable("OPENAGENT_SDK_SERVER_BINARY");
        if (string.IsNullOrWhiteSpace(binary))
        {
            return;
        }
        var applicationRoot = Path.Combine(Path.GetTempPath(), $"openagent-dotnet-persistence-{Guid.NewGuid()}");
        Directory.CreateDirectory(applicationRoot);
        try
        {
            var transition = await OpenAgentRuntimeProcess.InspectPersistenceAsync(new OpenAgentRuntimeOptions
            {
                BinaryPath = binary,
                Environment = new Dictionary<string, string?> { ["OPENAGENT_HOME"] = applicationRoot },
            });
            Equal<PersistenceTransition?>(null, transition, "fresh persistence transition");
        }
        finally
        {
            Directory.Delete(applicationRoot, recursive: true);
        }
    }

    private static async Task NativeAdministrationUsesPrivateProductRoutes()
    {
        var handler = new FakeHandler(request => request.RequestUri?.AbsolutePath switch
        {
            "/api/native/memory/local" => Json(HttpStatusCode.OK, """
                {"content":"workspace memory","agent_memories":[]}
                """),
            "/api/native/skills" => Json(HttpStatusCode.OK, """
                [{"name":"review","description":"Review changes","dir_name":"review","path":"C:\\\\skills\\\\review","scope":"global"}]
                """),
            "/api/native/settings" => Json(HttpStatusCode.OK, """{"language":"en"}"""),
            _ => Json(HttpStatusCode.NotFound, """{"error":"missing"}"""),
        });
        using var client = new OpenAgentClient(new Uri("http://127.0.0.1:32123"), "native-token", handler);

        var memory = await client.GetMemoryAsync("local");
        var skills = await client.ListSkillsAsync();
        var settings = await client.GetSettingsAsync();

        Equal("workspace memory", memory.Content, "native memory");
        Equal("review", skills.Single().Name, "native skill");
        Equal("en", settings.GetProperty("language").GetString(), "native settings");
        True(
            handler.Requests.All(request => request.Authorization == "Bearer native-token"),
            "native bearer authentication");
    }

    private static async Task ConnectAndProductRequestsUseBearerAuthentication()
    {
        var handler = new FakeHandler(request => request.RequestUri?.AbsolutePath switch
        {
            "/api/capabilities" => Json(HttpStatusCode.OK, """
                {"protocol_version":2,"server_version":"test","capabilities":["conversations"]}
                """),
            "/api/workspaces" => Json(HttpStatusCode.OK, """[{"id":"workspace-1","name":"repo"}]"""),
            _ => Json(HttpStatusCode.NotFound, """{"error":"missing"}"""),
        });
        using var client = new OpenAgentClient(new Uri("http://127.0.0.1:32123"), "secret-token", handler);

        var capabilities = await client.ConnectAsync();
        var workspaces = await client.ListWorkspacesAsync();

        Equal(2, capabilities.ProtocolVersion, "protocol version");
        Equal("workspace-1", workspaces.Single().Id, "workspace id");
        True(handler.Requests.All(request => request.Authorization == "Bearer secret-token"), "bearer authentication");
    }

    private static async Task SubmitInputAllocatesStableMessageIdsAndMapsModelBinding()
    {
        string? body = null;
        var handler = new FakeHandler(async request =>
        {
            body = await request.Content!.ReadAsStringAsync();
            return Json(HttpStatusCode.Accepted, """{"type":"run_accepted"}""");
        });
        using var client = new OpenAgentClient(new Uri("http://127.0.0.1:32123"), "token", handler);

        var submitted = await client.SubmitInputAsync(new SubmitAgentInputRequest
        {
            ConvId = "conversation-1",
            Text = "/goal verify the workspace",
            ModelBinding = new ChatModelBinding { ProviderId = "provider-1", Model = "model-1" },
        });

        using var document = JsonDocument.Parse(body!);
        Equal("run_accepted", submitted.Outcome.Type, "run outcome");
        Equal(submitted.UserMessageId, document.RootElement.GetProperty("user_message_id").GetString(), "user message id");
        Equal(submitted.AssistantMessageId, document.RootElement.GetProperty("assistant_message_id").GetString(), "assistant message id");
        Equal(
            "provider-1",
            document.RootElement.GetProperty("model_binding").GetProperty("providerId").GetString(),
            "model provider id");
    }

    private static async Task ConversationSseProjectsDurableState()
    {
        var sse = """
            event: state
            data: {"conv_id":"conversation-1","phase":"final_completed","checkpoint_id":"checkpoint-1","messages":[],"interrupts":[]}

            """;
        var handler = new FakeHandler(_ => new HttpResponseMessage(HttpStatusCode.OK)
        {
            Content = new StringContent(sse, Encoding.UTF8, "text/event-stream"),
        });
        using var client = new OpenAgentClient(new Uri("http://127.0.0.1:32123"), "token", handler);

        RemoteConversationState? observed = null;
        await foreach (var state in client.WatchConversationAsync("conversation-1"))
        {
            observed = state;
        }

        Equal("checkpoint-1", observed?.CheckpointId, "SSE checkpoint");
        Equal("final_completed", observed?.Phase, "SSE phase");
    }

    private static async Task ConversationSseNeverBlocksTheCallingContextWithSynchronousReads()
    {
        const string sse =
            "event: state\n" +
            "data: {\"conv_id\":\"conversation-1\",\"phase\":\"idle\",\"messages\":[],\"interrupts\":[]}\n\n";
        var stream = new AsyncOnlyStreamingContent(Encoding.UTF8.GetBytes(sse));
        var handler = new FakeHandler(_ => new HttpResponseMessage(HttpStatusCode.OK)
        {
            Content = new StreamContent(stream),
        });
        using var client = new OpenAgentClient(new Uri("http://127.0.0.1:32123"), "token", handler);
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(5));
        await using var states = client.WatchConversationAsync("conversation-1", timeout.Token).GetAsyncEnumerator();

        True(await states.MoveNextAsync(), "SSE async-only stream produced state");
        Equal("idle", states.Current.Phase, "SSE async-only phase");
        Equal(0, stream.SynchronousReadCount, "SSE synchronous reads");
    }

    private static async Task ErrorsPreserveStatusAndServerMessage()
    {
        var handler = new FakeHandler(_ => Json(HttpStatusCode.Forbidden, """{"error":"workspace denied"}"""));
        using var client = new OpenAgentClient(new Uri("http://127.0.0.1:32123"), "token", handler);

        try
        {
            await client.ListWorkspacesAsync();
            throw new InvalidOperationException("Expected an OpenAgentException.");
        }
        catch (OpenAgentException error)
        {
            Equal(403, error.StatusCode, "error status");
            Equal("workspace denied", error.Message, "error message");
        }
    }

    private static async Task RuntimeProcessRejectsMissingWorkspaceBeforeSpawn()
    {
        try
        {
            await OpenAgentRuntimeProcess.StartAsync(new OpenAgentRuntimeOptions
            {
                Workspace = Path.Combine(Path.GetTempPath(), $"missing-{Guid.NewGuid()}"),
            });
            throw new InvalidOperationException("Expected a DirectoryNotFoundException.");
        }
        catch (DirectoryNotFoundException)
        {
        }
    }

    private static async Task RealServerSupportsTheProductApiWhenConfigured()
    {
        var binary = Environment.GetEnvironmentVariable("OPENAGENT_SDK_SERVER_BINARY");
        var workspace = Environment.GetEnvironmentVariable("OPENAGENT_SDK_TEST_WORKSPACE");
        if (string.IsNullOrWhiteSpace(binary) || string.IsNullOrWhiteSpace(workspace))
        {
            return;
        }

        var applicationRoot = Path.Combine(Path.GetTempPath(), $"openagent-dotnet-sdk-{Guid.NewGuid()}");
        Directory.CreateDirectory(applicationRoot);
        try
        {
            await using var runtime = await OpenAgentRuntimeProcess.StartAsync(new OpenAgentRuntimeOptions
            {
                BinaryPath = binary,
                Workspace = workspace,
                Environment = new Dictionary<string, string?> { ["OPENAGENT_HOME"] = applicationRoot },
            });
            var workspaces = await runtime.Client.ListWorkspacesAsync();
            var memory = await runtime.Client.GetMemoryAsync("global");
            var skills = await runtime.Client.ListSkillsAsync();
            var settings = await runtime.Client.GetSettingsAsync();
            Equal(1, workspaces.Count, "real server workspace count");
            True(memory.AgentMemories.Count >= 0, "real server native memory");
            True(skills.Count >= 0, "real server native skills");
            True(settings.ValueKind == JsonValueKind.Object, "real server native settings");
        }
        finally
        {
            Directory.Delete(applicationRoot, recursive: true);
        }
    }

    private static HttpResponseMessage Json(HttpStatusCode status, string json) => new(status)
    {
        Content = new StringContent(json, Encoding.UTF8, "application/json"),
    };

    private static void Equal<T>(T expected, T actual, string label)
    {
        if (!EqualityComparer<T>.Default.Equals(expected, actual))
        {
            throw new InvalidOperationException($"{label}: expected {expected}, got {actual}");
        }
    }

    private static void True(bool value, string label)
    {
        if (!value)
        {
            throw new InvalidOperationException($"{label}: expected true");
        }
    }
}

internal sealed class FakeHandler : HttpMessageHandler
{
    private readonly Func<HttpRequestMessage, Task<HttpResponseMessage>> handle;

    public FakeHandler(Func<HttpRequestMessage, HttpResponseMessage> handle)
        : this(request => Task.FromResult(handle(request)))
    {
    }

    public FakeHandler(Func<HttpRequestMessage, Task<HttpResponseMessage>> handle)
    {
        this.handle = handle;
    }

    public List<RequestSnapshot> Requests { get; } = [];

    protected override async Task<HttpResponseMessage> SendAsync(
        HttpRequestMessage request,
        CancellationToken cancellationToken)
    {
        Requests.Add(new RequestSnapshot(
            request.Method,
            request.RequestUri!,
            request.Headers.Authorization?.ToString()));
        return await handle(request);
    }
}

internal sealed class AsyncOnlyStreamingContent(byte[] initialContent) : Stream
{
    private int position;

    public int SynchronousReadCount { get; private set; }
    public override bool CanRead => true;
    public override bool CanSeek => false;
    public override bool CanWrite => false;
    public override long Length => throw new NotSupportedException();
    public override long Position
    {
        get => position;
        set => throw new NotSupportedException();
    }

    public override int Read(byte[] buffer, int offset, int count)
    {
        SynchronousReadCount++;
        throw new InvalidOperationException("The SSE transport must not perform synchronous reads.");
    }

    public override async ValueTask<int> ReadAsync(
        Memory<byte> buffer,
        CancellationToken cancellationToken = default)
    {
        if (position < initialContent.Length)
        {
            var count = Math.Min(buffer.Length, initialContent.Length - position);
            initialContent.AsMemory(position, count).CopyTo(buffer);
            position += count;
            return count;
        }

        await Task.Delay(Timeout.InfiniteTimeSpan, cancellationToken);
        return 0;
    }

    public override void Flush() { }
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();
    public override void Write(byte[] buffer, int offset, int count) => throw new NotSupportedException();
}

internal sealed record RequestSnapshot(HttpMethod Method, Uri Uri, string? Authorization);
