namespace OpenAgent.Sdk;

public sealed class OpenAgentException : Exception
{
    public OpenAgentException(string message, int? statusCode = null, Exception? innerException = null)
        : base(message, innerException)
    {
        StatusCode = statusCode;
    }

    public int? StatusCode { get; }
}
