using System.Net.Http.Headers;
using System.Net.Http.Json;
using System.Runtime.CompilerServices;
using System.Text;
using System.Text.Json;
using System.Text.Json.Serialization;

namespace OpenAgent.Sdk;

public sealed class OpenAgentClient : IDisposable
{
    internal static readonly JsonSerializerOptions JsonOptions = new(JsonSerializerDefaults.Web)
    {
        PropertyNamingPolicy = JsonNamingPolicy.SnakeCaseLower,
        DictionaryKeyPolicy = JsonNamingPolicy.SnakeCaseLower,
        DefaultIgnoreCondition = JsonIgnoreCondition.WhenWritingNull,
    };

    private readonly HttpClient http;
    private readonly bool ownsHttpClient;

    public OpenAgentClient(Uri endpoint, string bearerToken, HttpMessageHandler? handler = null)
    {
        ArgumentNullException.ThrowIfNull(endpoint);
        if (!endpoint.IsAbsoluteUri)
        {
            throw new ArgumentException("The OpenAgent endpoint must be absolute.", nameof(endpoint));
        }
        if (string.IsNullOrWhiteSpace(bearerToken))
        {
            throw new ArgumentException("A bearer token is required.", nameof(bearerToken));
        }

        http = handler is null ? new HttpClient() : new HttpClient(handler, disposeHandler: true);
        ownsHttpClient = true;
        http.BaseAddress = new Uri(endpoint.AbsoluteUri.TrimEnd('/') + "/", UriKind.Absolute);
        http.DefaultRequestHeaders.Authorization = new AuthenticationHeaderValue("Bearer", bearerToken);
    }

    public async Task<ProductCapabilities> ConnectAsync(CancellationToken cancellationToken = default)
    {
        var capabilities = await ReadAsync<ProductCapabilities>("api/capabilities", cancellationToken);
        if (capabilities.ProtocolVersion != OpenAgentProtocol.Version)
        {
            throw new OpenAgentException(
                $"OpenAgent protocol mismatch: server {capabilities.ProtocolVersion}, client {OpenAgentProtocol.Version}.");
        }
        return capabilities;
    }

    public Task<IReadOnlyList<RemoteWorkspace>> ListWorkspacesAsync(CancellationToken cancellationToken = default) =>
        ReadListAsync<RemoteWorkspace>("api/workspaces", cancellationToken);

    public Task<IReadOnlyList<AgentRole>> ListRolesAsync(string workspaceId, CancellationToken cancellationToken = default) =>
        ReadListAsync<AgentRole>($"api/workspaces/{Escape(workspaceId)}/roles", cancellationToken);

    public Task<IReadOnlyList<string>> ListWorkspaceFilesAsync(
        string workspaceId,
        string? query = null,
        CancellationToken cancellationToken = default) =>
        ReadListAsync<string>(
            $"api/workspaces/{Escape(workspaceId)}/files{(string.IsNullOrWhiteSpace(query) ? "" : $"?query={Escape(query)}")}",
            cancellationToken);

    public Task<IReadOnlyList<RemoteModel>> ListModelsAsync(CancellationToken cancellationToken = default) =>
        ReadListAsync<RemoteModel>("api/models", cancellationToken);

    public Task<IReadOnlyList<AgentCommandSpec>> ListCommandsAsync(CancellationToken cancellationToken = default) =>
        ReadListAsync<AgentCommandSpec>("api/commands", cancellationToken);

    public Task<RemotePreferences> GetPreferencesAsync(CancellationToken cancellationToken = default) =>
        ReadAsync<RemotePreferences>("api/preferences", cancellationToken);

    public Task<NativeMemoryView> GetMemoryAsync(
        string scope,
        CancellationToken cancellationToken = default) =>
        ReadAsync<NativeMemoryView>($"api/native/memory/{Escape(scope)}", cancellationToken);

    public Task SaveMemoryAsync(
        string scope,
        string content,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Put,
            $"api/native/memory/{Escape(scope)}",
            new { content },
            cancellationToken);

    public Task DeleteAgentMemoryAsync(string id, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Delete,
            $"api/native/memory/entries/{Escape(id)}",
            new { },
            cancellationToken);

    public Task<AgentRole> SaveRoleAsync(
        string? id,
        string scope,
        string name,
        string description,
        CancellationToken cancellationToken = default) =>
        WriteAsync<AgentRole>(HttpMethod.Post, "api/native/roles", new
        {
            id,
            scope,
            name,
            description,
        }, cancellationToken);

    public Task DeleteRoleAsync(string id, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Delete, $"api/native/roles/{Escape(id)}", new { }, cancellationToken);

    public Task<IReadOnlyList<SkillMetadata>> ListSkillsAsync(CancellationToken cancellationToken = default) =>
        ReadListAsync<SkillMetadata>("api/native/skills", cancellationToken);

    public Task<SkillMetadata> CreateSkillAsync(
        string scope,
        string name,
        string description,
        CancellationToken cancellationToken = default) =>
        WriteAsync<SkillMetadata>(HttpMethod.Post, "api/native/skills", new
        {
            scope,
            name,
            description,
        }, cancellationToken);

    public Task DeleteSkillAsync(string path, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Delete, "api/native/skills", new { path }, cancellationToken);

    public Task<string> GetSkillContentAsync(string path, CancellationToken cancellationToken = default) =>
        ReadAsync<string>($"api/native/skills/content?path={Escape(path)}", cancellationToken);

    public Task SaveSkillContentAsync(
        string path,
        string content,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Put,
            "api/native/skills/content",
            new { path, content },
            cancellationToken);

    public Task<JsonElement> GetSettingsAsync(CancellationToken cancellationToken = default) =>
        ReadAsync<JsonElement>("api/native/settings", cancellationToken);

    public Task<JsonElement> SaveSettingsAsync(
        JsonElement config,
        JsonElement? baseConfig,
        CancellationToken cancellationToken = default) =>
        WriteAsync<JsonElement>(HttpMethod.Put, "api/native/settings", new
        {
            config,
            base_config = baseConfig,
        }, cancellationToken);

    public Task<IReadOnlyList<RemoteConversationMeta>> ListConversationsAsync(
        string workspaceId,
        CancellationToken cancellationToken = default) =>
        ReadListAsync<RemoteConversationMeta>($"api/workspaces/{Escape(workspaceId)}/conversations", cancellationToken);

    public Task<RemoteConversation> CreateConversationAsync(
        string workspaceId,
        string? roleId,
        CancellationToken cancellationToken = default) =>
        WriteAsync<RemoteConversation>(HttpMethod.Post, "api/conversations", new
        {
            workspace_id = workspaceId,
            role_id = roleId,
        }, cancellationToken);

    public Task<RemoteConversationState> GetConversationStateAsync(
        string conversationId,
        CancellationToken cancellationToken = default) =>
        ReadAsync<RemoteConversationState>($"api/conversations/{Escape(conversationId)}", cancellationToken);

    public Task<RemoteConversationHistory> GetConversationHistoryAsync(
        string conversationId,
        CancellationToken cancellationToken = default) =>
        ReadAsync<RemoteConversationHistory>($"api/conversations/{Escape(conversationId)}/history", cancellationToken);

    public Task SwitchConversationBranchAsync(
        string conversationId,
        string checkpointId,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Post, $"api/conversations/{Escape(conversationId)}/active-tip", new
        {
            checkpoint_id = checkpointId,
        }, cancellationToken);

    public Task UpdateConversationAsync(
        string conversationId,
        ConversationPatch patch,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Patch, $"api/conversations/{Escape(conversationId)}", new { patch }, cancellationToken);

    public Task DeleteConversationAsync(string conversationId, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Delete, $"api/conversations/{Escape(conversationId)}", new { }, cancellationToken);

    public async Task<SubmittedRun> SubmitInputAsync(
        SubmitAgentInputRequest request,
        CancellationToken cancellationToken = default)
    {
        var userMessageId = request.UserMessageId ?? Guid.NewGuid().ToString();
        var assistantMessageId = request.AssistantMessageId ?? Guid.NewGuid().ToString();
        var outcome = await WriteAsync<SubmitAgentInputOutcome>(
            HttpMethod.Post,
            $"api/conversations/{Escape(request.ConvId)}/runs",
            new
            {
                text = request.Text,
                user_message_id = userMessageId,
                assistant_message_id = assistantMessageId,
                attachments = request.Attachments,
                model_binding = request.ModelBinding,
            },
            cancellationToken);
        return new SubmittedRun(outcome, userMessageId, assistantMessageId);
    }

    public async Task<SubmittedRun> ForkConversationRunAsync(
        ForkRemoteRunRequest request,
        CancellationToken cancellationToken = default)
    {
        var userMessageId = request.UserMessageId ?? Guid.NewGuid().ToString();
        var assistantMessageId = request.AssistantMessageId ?? Guid.NewGuid().ToString();
        var outcome = await WriteAsync<SubmitAgentInputOutcome>(
            HttpMethod.Post,
            $"api/conversations/{Escape(request.ConvId)}/fork-runs",
            new
            {
                text = request.Text,
                parent_checkpoint_id = request.ParentCheckpointId,
                forked_from_message_id = request.ForkedFromMessageId,
                attachments = request.Attachments,
                model_binding = request.ModelBinding,
                user_message_id = userMessageId,
                assistant_message_id = assistantMessageId,
            },
            cancellationToken);
        return new SubmittedRun(outcome, userMessageId, assistantMessageId);
    }

    public async Task<string> ResumeInterruptAsync(
        string conversationId,
        string interruptId,
        JsonElement response,
        ChatModelBinding? modelBinding = null,
        string? assistantMessageId = null,
        CancellationToken cancellationToken = default)
    {
        assistantMessageId ??= Guid.NewGuid().ToString();
        await WriteNoContentAsync(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/interrupts/{Escape(interruptId)}",
            new
            {
                response,
                assistant_message_id = assistantMessageId,
                model_binding = modelBinding,
            },
            cancellationToken);
        return assistantMessageId;
    }

    public Task SubmitInterruptResponseAsync(
        string conversationId,
        string interruptId,
        JsonElement response,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/interrupts/{Escape(interruptId)}/response",
            new { response },
            cancellationToken);

    public Task CancelConversationAsync(string conversationId, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Post, $"api/conversations/{Escape(conversationId)}/cancel", new { }, cancellationToken);

    public Task SetStreamPausedAsync(string conversationId, bool paused, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/stream/pause",
            new { paused },
            cancellationToken);

    public Task SkipMemoryRetrievalAsync(string conversationId, CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/memory-retrieval/skip",
            new { },
            cancellationToken);

    public Task<ChatAttachment> UploadAttachmentAsync(
        string name,
        ReadOnlyMemory<byte> content,
        CancellationToken cancellationToken = default) =>
        WriteAsync<ChatAttachment>(HttpMethod.Post, "api/attachments", new
        {
            name,
            content_base64 = Convert.ToBase64String(content.Span),
        }, cancellationToken);

    public async Task<ChatAttachment> UploadAttachmentFileAsync(
        string path,
        CancellationToken cancellationToken = default)
    {
        var content = await File.ReadAllBytesAsync(path, cancellationToken);
        return await UploadAttachmentAsync(Path.GetFileName(path), content, cancellationToken);
    }

    public Task<AttachmentPreview> GetAttachmentPreviewAsync(
        string blobId,
        string name,
        CancellationToken cancellationToken = default) =>
        ReadAsync<AttachmentPreview>($"api/attachments/{Escape(blobId)}?name={Escape(name)}", cancellationToken);

    public Task RepairAttachmentAsync(
        string blobId,
        string name,
        ReadOnlyMemory<byte> content,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(HttpMethod.Post, $"api/attachments/{Escape(blobId)}", new
        {
            name,
            content_base64 = Convert.ToBase64String(content.Span),
        }, cancellationToken);

    public Task RevertFileChangeAsync(
        string conversationId,
        string changeId,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/file-changes/{Escape(changeId)}/revert",
            new { },
            cancellationToken);

    public Task OpenWorkspacePathAsync(
        string conversationId,
        string path,
        CancellationToken cancellationToken = default) =>
        WriteNoContentAsync(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/workspace/open",
            new { path },
            cancellationToken);

    public Task<WorkspaceTextSnippet> ReadWorkspaceTextSnippetAsync(
        string conversationId,
        string path,
        int startLine,
        int endLine,
        CancellationToken cancellationToken = default) =>
        WriteAsync<WorkspaceTextSnippet>(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/workspace/text-snippet",
            new { path, start_line = startLine, end_line = endLine },
            cancellationToken);

    public Task<WorkspaceMediaSource> ResolveWorkspaceMediaAsync(
        string conversationId,
        string path,
        string kind,
        CancellationToken cancellationToken = default) =>
        WriteAsync<WorkspaceMediaSource>(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/workspace/media",
            new { path, kind },
            cancellationToken);

    public Task<HtmlPreviewFile> ReadHtmlPreviewAsync(
        string conversationId,
        string path,
        CancellationToken cancellationToken = default) =>
        WriteAsync<HtmlPreviewFile>(
            HttpMethod.Post,
            $"api/conversations/{Escape(conversationId)}/workspace/html-preview",
            new { path },
            cancellationToken);

    public async IAsyncEnumerable<RemoteConversationState> WatchConversationAsync(
        string conversationId,
        [EnumeratorCancellation] CancellationToken cancellationToken = default)
    {
        using var request = new HttpRequestMessage(
            HttpMethod.Get,
            $"api/conversations/{Escape(conversationId)}/events");
        request.Headers.Accept.Add(new MediaTypeWithQualityHeaderValue("text/event-stream"));
        using var response = await http.SendAsync(
            request,
            HttpCompletionOption.ResponseHeadersRead,
            cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);
        await using var stream = await response.Content.ReadAsStreamAsync(cancellationToken);
        using var reader = new StreamReader(stream, Encoding.UTF8);
        var eventName = "";
        var data = new StringBuilder();

        while (!reader.EndOfStream)
        {
            var line = await reader.ReadLineAsync(cancellationToken);
            if (line is null)
            {
                break;
            }
            if (line.Length == 0)
            {
                if (eventName == "state" && data.Length > 0)
                {
                    var state = JsonSerializer.Deserialize<RemoteConversationState>(data.ToString(), JsonOptions)
                        ?? throw new OpenAgentException("The runtime returned an empty conversation state.");
                    yield return state;
                }
                eventName = "";
                data.Clear();
                continue;
            }
            if (line.StartsWith("event:", StringComparison.Ordinal))
            {
                eventName = line[6..].Trim();
            }
            else if (line.StartsWith("data:", StringComparison.Ordinal))
            {
                if (data.Length > 0)
                {
                    data.Append('\n');
                }
                data.Append(line[5..].TrimStart());
            }
        }

        if (eventName == "state" && data.Length > 0)
        {
            var state = JsonSerializer.Deserialize<RemoteConversationState>(data.ToString(), JsonOptions)
                ?? throw new OpenAgentException("The runtime returned an empty conversation state.");
            yield return state;
        }
    }

    public void Dispose()
    {
        if (ownsHttpClient)
        {
            http.Dispose();
        }
    }

    private async Task<IReadOnlyList<T>> ReadListAsync<T>(string path, CancellationToken cancellationToken) =>
        await ReadAsync<List<T>>(path, cancellationToken);

    private async Task<T> ReadAsync<T>(string path, CancellationToken cancellationToken)
    {
        using var request = new HttpRequestMessage(HttpMethod.Get, path);
        return await SendAsync<T>(request, cancellationToken);
    }

    private Task<T> WriteAsync<T>(
        HttpMethod method,
        string path,
        object body,
        CancellationToken cancellationToken)
    {
        var request = CreateJsonRequest(method, path, body);
        return SendAndDisposeAsync<T>(request, cancellationToken);
    }

    private async Task WriteNoContentAsync(
        HttpMethod method,
        string path,
        object body,
        CancellationToken cancellationToken)
    {
        using var request = CreateJsonRequest(method, path, body);
        using var response = await http.SendAsync(request, cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);
    }

    private async Task<T> SendAndDisposeAsync<T>(HttpRequestMessage request, CancellationToken cancellationToken)
    {
        using (request)
        {
            return await SendAsync<T>(request, cancellationToken);
        }
    }

    private async Task<T> SendAsync<T>(HttpRequestMessage request, CancellationToken cancellationToken)
    {
        using var response = await http.SendAsync(request, cancellationToken);
        await EnsureSuccessAsync(response, cancellationToken);
        var value = await response.Content.ReadFromJsonAsync<T>(JsonOptions, cancellationToken);
        return value ?? throw new OpenAgentException("The runtime returned an empty response.");
    }

    private static HttpRequestMessage CreateJsonRequest(HttpMethod method, string path, object body)
    {
        var json = JsonSerializer.Serialize(body, JsonOptions);
        return new HttpRequestMessage(method, path)
        {
            Content = new StringContent(json, Encoding.UTF8, "application/json"),
        };
    }

    private static async Task EnsureSuccessAsync(HttpResponseMessage response, CancellationToken cancellationToken)
    {
        if (response.IsSuccessStatusCode)
        {
            return;
        }

        string? message = null;
        try
        {
            using var document = JsonDocument.Parse(await response.Content.ReadAsStringAsync(cancellationToken));
            if (document.RootElement.TryGetProperty("error", out var error))
            {
                message = error.GetString();
            }
        }
        catch (JsonException)
        {
        }

        throw new OpenAgentException(
            message ?? $"OpenAgent request failed with HTTP {(int)response.StatusCode}.",
            (int)response.StatusCode);
    }

    private static string Escape(string value) => Uri.EscapeDataString(value);
}
