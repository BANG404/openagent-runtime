# Runtime server ownership control

The production `openagent-server --desktop-api` uses control-stdin EOF or the
line `shutdown` for desktop-owner loss and orderly shutdown. This remains the
default transport.

An automation owner may select `--control-file <path>` when its sandbox cannot
create child stdio pipes, notably Node under Windows restricted tokens. The
owner creates a private file containing `running` before launching the server;
the server polls it every 100 ms and shuts down when the owner writes `shutdown`
or removes the file. Unknown content or read failures terminate with an error.
This selects file ownership control instead of stdin; it grants no API,
filesystem or process permission. The same authenticated production API and
Runtime cleanup run in either mode. Child stdout/stderr may be inherited regular
file descriptors so the owner can retain bounded diagnostics.

The owner must bound lifetime, clean up on failure and retain process/job
ownership. A sandbox job reaps descendants if their package process disappears.
The plugin developer runner stores control and logs in its isolated run directory,
uses a fresh token/home, and never controls an existing installed Runtime.
