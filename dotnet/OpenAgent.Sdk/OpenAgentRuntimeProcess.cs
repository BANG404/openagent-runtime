using System.Diagnostics;
using System.Security.Cryptography;
using System.Text;
using System.Text.Json;

namespace OpenAgent.Sdk;

public sealed record OpenAgentRuntimeOptions
{
    public string Workspace { get; init; } = "";
    public string BinaryPath { get; init; } = "openagent-server";
    public string Listen { get; init; } = "127.0.0.1:0";
    public TimeSpan StartupTimeout { get; init; } = TimeSpan.FromSeconds(30);
    public IReadOnlyDictionary<string, string?> Environment { get; init; } =
        new Dictionary<string, string?>();
}

public sealed class OpenAgentRuntimeProcess : IAsyncDisposable
{
    private const int MaxDiagnosticCharacters = 16_384;
    private readonly Process process;
    private readonly StringBuilder diagnostics;
    private int stopped;

    private OpenAgentRuntimeProcess(Process process, OpenAgentClient client, Uri endpoint, StringBuilder diagnostics)
    {
        this.process = process;
        Client = client;
        Endpoint = endpoint;
        this.diagnostics = diagnostics;
    }

    public OpenAgentClient Client { get; }
    public Uri Endpoint { get; }
    public int ProcessId => process.Id;

    public static async Task<OpenAgentRuntimeProcess> StartAsync(
        OpenAgentRuntimeOptions options,
        CancellationToken cancellationToken = default)
    {
        ArgumentNullException.ThrowIfNull(options);
        if (string.IsNullOrWhiteSpace(options.Workspace))
        {
            throw new ArgumentException("A workspace is required.", nameof(options));
        }
        var workspace = Path.GetFullPath(options.Workspace);
        if (!Directory.Exists(workspace))
        {
            throw new DirectoryNotFoundException($"OpenAgent workspace does not exist: {workspace}");
        }

        var token = Convert.ToHexString(RandomNumberGenerator.GetBytes(32)).ToLowerInvariant();
        var tokenEnvironment = $"OPENAGENT_DOTNET_TOKEN_{Environment.ProcessId}_{DateTimeOffset.UtcNow.ToUnixTimeMilliseconds()}";
        var startInfo = new ProcessStartInfo
        {
            FileName = options.BinaryPath,
            UseShellExecute = false,
            RedirectStandardInput = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            CreateNoWindow = true,
        };
        startInfo.ArgumentList.Add("--workspace");
        startInfo.ArgumentList.Add(workspace);
        startInfo.ArgumentList.Add("--listen");
        startInfo.ArgumentList.Add(options.Listen);
        startInfo.ArgumentList.Add("--token-env");
        startInfo.ArgumentList.Add(tokenEnvironment);
        startInfo.ArgumentList.Add("--output");
        startInfo.ArgumentList.Add("json");
        startInfo.ArgumentList.Add("--shutdown-on-stdin-close");
        startInfo.Environment[tokenEnvironment] = token;
        foreach (var pair in options.Environment)
        {
            startInfo.Environment[pair.Key] = pair.Value;
        }

        var process = new Process { StartInfo = startInfo, EnableRaisingEvents = true };
        var diagnostics = new StringBuilder();
        process.ErrorDataReceived += (_, eventArgs) =>
        {
            if (eventArgs.Data is null)
            {
                return;
            }
            lock (diagnostics)
            {
                if (diagnostics.Length < MaxDiagnosticCharacters)
                {
                    diagnostics.AppendLine(eventArgs.Data);
                }
            }
        };

        if (!process.Start())
        {
            process.Dispose();
            throw new OpenAgentException("Failed to start openagent-server.");
        }
        process.BeginErrorReadLine();

        try
        {
            using var startupTimeout = new CancellationTokenSource(options.StartupTimeout);
            using var linked = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, startupTimeout.Token);
            var ready = await ReadReadyMessageAsync(process, diagnostics, linked.Token);
            if (ready.Protocol.Min > OpenAgentProtocol.Version || ready.Protocol.Max < OpenAgentProtocol.Version)
            {
                throw new OpenAgentException(
                    $"OpenAgent protocol mismatch: server {ready.Protocol.Min}-{ready.Protocol.Max}, client {OpenAgentProtocol.Version}.");
            }
            if (!Uri.TryCreate(ready.Endpoint, UriKind.Absolute, out var endpoint) || !IsLoopback(endpoint))
            {
                throw new OpenAgentException("openagent-server returned an invalid loopback endpoint.");
            }

            var client = new OpenAgentClient(endpoint, token);
            try
            {
                await client.ConnectAsync(linked.Token);
            }
            catch
            {
                client.Dispose();
                throw;
            }
            return new OpenAgentRuntimeProcess(process, client, endpoint, diagnostics);
        }
        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
        {
            Kill(process);
            var detail = ReadDiagnostics(diagnostics);
            process.Dispose();
            throw new TimeoutException(
                detail.Length == 0
                    ? $"openagent-server did not become ready within {options.StartupTimeout}."
                    : $"openagent-server did not become ready within {options.StartupTimeout}: {detail}");
        }
        catch
        {
            Kill(process);
            process.Dispose();
            throw;
        }
    }

    public async Task StopAsync(CancellationToken cancellationToken = default)
    {
        if (Interlocked.Exchange(ref stopped, 1) != 0)
        {
            return;
        }
        Client.Dispose();
        if (process.HasExited)
        {
            process.Dispose();
            return;
        }

        process.StandardInput.Close();
        using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(5));
        using var linked = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken, timeout.Token);
        try
        {
            await process.WaitForExitAsync(linked.Token);
        }
        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
        {
            Kill(process);
            await process.WaitForExitAsync(CancellationToken.None);
        }
        finally
        {
            process.Dispose();
        }
    }

    public ValueTask DisposeAsync() => new(StopAsync());

    private static async Task<ReadyMessage> ReadReadyMessageAsync(
        Process process,
        StringBuilder diagnostics,
        CancellationToken cancellationToken)
    {
        while (true)
        {
            var line = await process.StandardOutput.ReadLineAsync(cancellationToken);
            if (line is null)
            {
                throw new OpenAgentException(
                    $"openagent-server exited before becoming ready ({process.ExitCode}). {ReadDiagnostics(diagnostics)}".Trim());
            }
            try
            {
                var ready = JsonSerializer.Deserialize<ReadyMessage>(line, OpenAgentClient.JsonOptions);
                if (ready?.Type == "ready")
                {
                    return ready;
                }
            }
            catch (JsonException)
            {
            }
        }
    }

    private static bool IsLoopback(Uri endpoint) =>
        endpoint.Scheme is "http" &&
        (endpoint.Host.Equals("localhost", StringComparison.OrdinalIgnoreCase) ||
         endpoint.Host == "127.0.0.1" ||
         endpoint.Host == "::1");

    private static void Kill(Process process)
    {
        if (!process.HasExited)
        {
            process.Kill(entireProcessTree: true);
        }
    }

    private static string ReadDiagnostics(StringBuilder diagnostics)
    {
        lock (diagnostics)
        {
            return diagnostics.ToString().Trim();
        }
    }

    private sealed record ReadyMessage
    {
        public string Type { get; init; } = "";
        public string Endpoint { get; init; } = "";
        public ReadyProtocol Protocol { get; init; } = new();
    }

    private sealed record ReadyProtocol
    {
        public int Min { get; init; }
        public int Max { get; init; }
    }
}
