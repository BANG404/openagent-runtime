using System.Text.Json;
using System.Text.Json.Serialization;

namespace OpenAgent.Sdk;

public static class OpenAgentProtocol
{
    public const int Version = 2;
}

public sealed record ProductCapabilities
{
    public int ProtocolVersion { get; init; }
    public string ServerVersion { get; init; } = "";
    public IReadOnlyList<string> Capabilities { get; init; } = [];
}

public sealed record RemoteWorkspace
{
    public string Id { get; init; } = "";
    public string Name { get; init; } = "";
}

public sealed record RemotePreferences
{
    public string Theme { get; init; } = "system";
    public string Language { get; init; } = "zh";
}

public sealed record AgentRole
{
    public string Id { get; init; } = "";
    public string Scope { get; init; } = "";
    public string Name { get; init; } = "";
    public string Description { get; init; } = "";
    public long UsageCount { get; init; }
    public long CreatedAt { get; init; }
    public long UpdatedAt { get; init; }
    public long LastUsedAt { get; init; }
}

public sealed record RemoteModel
{
    public string ProviderId { get; init; } = "";
    public string ProviderName { get; init; } = "";
    public string Model { get; init; } = "";
    public bool IsDefault { get; init; }
}

public sealed record AgentCommandSpec
{
    public string Name { get; init; } = "";
    public string Owner { get; init; } = "runtime";
    public string Argument { get; init; } = "none";
    public string LabelKey { get; init; } = "";
    public string DescriptionKey { get; init; } = "";
}

public sealed record ChatModelBinding
{
    [JsonPropertyName("providerId")]
    public string ProviderId { get; init; } = "";

    [JsonPropertyName("model")]
    public string Model { get; init; } = "";
}

public sealed record RemoteConversation
{
    public string ConvId { get; init; } = "";
    public string BranchId { get; init; } = "";
}

public sealed record RemoteConversationMeta
{
    public string Id { get; init; } = "";
    public string Title { get; init; } = "";
    public long CreatedAt { get; init; }
    public long UpdatedAt { get; init; }
    public bool Pinned { get; init; }
    public string? ParentConvId { get; init; }
    public string? CompactedFromConvId { get; init; }
    public string? FlowKind { get; init; }
    public string? FlowStatus { get; init; }
    public string? RoleId { get; init; }
}

public sealed record AskUserField
{
    public string Type { get; init; } = "text";
    public string Name { get; init; } = "";
    public string Label { get; init; } = "";
    public string? Placeholder { get; init; }
    public JsonElement? Default { get; init; }
    public bool? Required { get; init; }
    public IReadOnlyList<string>? Options { get; init; }
}

public sealed record RemoteInterrupt
{
    public string Id { get; init; } = "";
    public string Kind { get; init; } = "";
    public string ToolName { get; init; } = "";
    public JsonElement Arguments { get; init; }
    public IReadOnlyList<AskUserField> Fields { get; init; } = [];
}

public sealed record CheckpointMessage
{
    public string Id { get; init; } = "";
    public string Role { get; init; } = "";
    public IReadOnlyList<JsonElement> Content { get; init; } = [];
    public string? Items { get; init; }
    public string Status { get; init; } = "completed";
    public long Timestamp { get; init; }
    public long? FirstTokenAt { get; init; }
    public long? CompletedAt { get; init; }
    public IReadOnlyList<string> Tags { get; init; } = [];
}

public sealed record RemoteConversationState
{
    public string ConvId { get; init; } = "";
    public string? Title { get; init; }
    public string? Phase { get; init; }
    public string? CheckpointId { get; init; }
    public IReadOnlyList<CheckpointMessage> Messages { get; init; } = [];
    public IReadOnlyList<RemoteInterrupt> Interrupts { get; init; } = [];
}

public sealed record BranchMeta
{
    public string Id { get; init; } = "";
    public string ConvId { get; init; } = "";
    public string? ParentBranchId { get; init; }
    public string? ForkedFromCheckpointId { get; init; }
    public string? ForkedFromMessageId { get; init; }
    public string? HeadCheckpointId { get; init; }
    public long CreatedAt { get; init; }
    public long UpdatedAt { get; init; }
}

public sealed record CheckpointMeta
{
    public string ThreadId { get; init; } = "";
    public string CheckpointId { get; init; } = "";
    public string? ParentCheckpointId { get; init; }
    public string Metadata { get; init; } = "";
    public long CreatedAt { get; init; }
}

public sealed record CheckpointFlow
{
    public string Kind { get; init; } = "";
    public JsonElement State { get; init; }
}

public sealed record CheckpointData
{
    public IReadOnlyList<CheckpointMessage> Messages { get; init; } = [];
    public IReadOnlyList<string> FileChangeIds { get; init; } = [];
    public string? Phase { get; init; }
    public CheckpointFlow? Flow { get; init; }
}

public sealed record RenderableCheckpoint
{
    public CheckpointMeta Meta { get; init; } = new();
    public CheckpointData Data { get; init; } = new();
}

public sealed record FileChange
{
    public string Id { get; init; } = "";
    public string ConvId { get; init; } = "";
    public string CheckpointId { get; init; } = "";
    public string Path { get; init; } = "";
    public string Operation { get; init; } = "";
    public string? OldPatch { get; init; }
    public IReadOnlyList<byte>? OldContentZ { get; init; }
    public IReadOnlyList<byte>? NewContentZ { get; init; }
    public string? NewHash { get; init; }
    public long Seq { get; init; }
    public long CreatedAt { get; init; }
}

public sealed record RemoteConversationHistory
{
    public IReadOnlyList<RenderableCheckpoint> Checkpoints { get; init; } = [];
    public IReadOnlyList<BranchMeta> Branches { get; init; } = [];
    public string? ActiveBranchTip { get; init; }
    public IReadOnlyList<FileChange> FileChanges { get; init; } = [];
}

public sealed record ChatAttachment
{
    public string Path { get; init; } = "";
    public string Name { get; init; } = "";
    public string Kind { get; init; } = "document";
    public string? MimeType { get; init; }
}

public sealed record AttachmentPreview
{
    public string Kind { get; init; } = "file";
    public string? DataUrl { get; init; }
    public string? Text { get; init; }
}

public sealed record WorkspaceTextSnippet
{
    public int StartLine { get; init; }
    public IReadOnlyList<string> Lines { get; init; } = [];
}

public sealed record WorkspaceMediaSource
{
    public string Url { get; init; } = "";
    public string MimeType { get; init; } = "";
}

public sealed record HtmlPreviewFile
{
    public string Content { get; init; } = "";
    public string AssetBaseUrl { get; init; } = "";
}

public sealed record SubmitAgentInputRequest
{
    public string ConvId { get; init; } = "";
    public string Text { get; init; } = "";
    public IReadOnlyList<string> Attachments { get; init; } = [];
    public ChatModelBinding? ModelBinding { get; init; }
    public string? UserMessageId { get; init; }
    public string? AssistantMessageId { get; init; }
}

public sealed record SubmitAgentInputOutcome
{
    public string Type { get; init; } = "";
    public string? Command { get; init; }
    public bool? Changed { get; init; }
}

public sealed record SubmittedRun(
    SubmitAgentInputOutcome Outcome,
    string UserMessageId,
    string AssistantMessageId);

public sealed record ForkRemoteRunRequest
{
    public string ConvId { get; init; } = "";
    public string Text { get; init; } = "";
    public string? ParentCheckpointId { get; init; }
    public string ForkedFromMessageId { get; init; } = "";
    public IReadOnlyList<RemoteAttachmentInput> Attachments { get; init; } = [];
    public ChatModelBinding? ModelBinding { get; init; }
    public string? UserMessageId { get; init; }
    public string? AssistantMessageId { get; init; }
}

public sealed record RemoteAttachmentInput
{
    public string Locator { get; init; } = "";
    public string Name { get; init; } = "";
}

public sealed record ConversationPatch
{
    public string? Title { get; init; }
    public bool? Pinned { get; init; }
}

public sealed record AgentMemoryEntry
{
    public string Id { get; init; } = "";
    public string Scope { get; init; } = "";
    public string Content { get; init; } = "";
    public long CreatedAt { get; init; }
    public long UpdatedAt { get; init; }
    public long LastAccessedAt { get; init; }
    public long LastConfirmedAt { get; init; }
    public string Status { get; init; } = "active";
    public string? SourceConvId { get; init; }
    public string? SourceMessageId { get; init; }
}

public sealed record NativeMemoryView
{
    public string Content { get; init; } = "";
    public IReadOnlyList<AgentMemoryEntry> AgentMemories { get; init; } = [];
}

public sealed record SkillMetadata
{
    public string Name { get; init; } = "";
    public string Description { get; init; } = "";
    public string? Category { get; init; }
    public string DirName { get; init; } = "";
    public string Path { get; init; } = "";
    public string Scope { get; init; } = "global";
}

public sealed record PersistenceTransition
{
    public string DataDir { get; init; } = "";
    public string BackupDir { get; init; } = "";
    public bool ResetConfig { get; init; }
    public bool ResetConversations { get; init; }
}
