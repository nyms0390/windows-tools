# Protocol

The host serves one Windows session over HTTPS. A controller reaches it on two routes with one bearer token:
`/mcp` for the tools a model may call, and `/connector/control` for the lease, which a model never sees.

## Methods

`describe` lists them in `capabilities`.

| Method | MCP tool | What it does |
| --- | --- | --- |
| `describe` | `windows_describe` | The session's identity, who holds it, and what the host can do. Grants nothing |
| `control.resume` | none | Takes the lease for the described target. Joining a lease already held keeps it as it is |
| `control.heartbeat` | none | Renews the lease |
| `control.takeover` | none | Hands the session back to the human and stops what is running |
| `exec.run` | `windows_exec_run` | Runs one PowerShell command to its end and returns how it ended and what it printed |
| `file.read` | `windows_file_read` | Reads a piece of a file, as the session's user |
| `file.write` | `windows_file_write` | Writes a piece of a file, as the session's user |
| `screen.windows` | `windows_screen_windows` | Lists the windows on the screen, and says which has the keyboard |
| `screen.elements` | `windows_screen_elements` | Reads the elements of the window in front |
| none | `browser_*` | Relayed to Chrome DevTools MCP, when installed (see below) |

To add a tool: give `Toolset` a method for it, list it in `rust/host/src/mcp/catalog.rs` with its schema, and call
it from the handler in `rust/host/src/mcp/handler.rs`.

## Target and lease

`describe` returns a `target`: `hostInstance`, new each time a host starts, and `controlEpoch`. Every other call
names a target, and one naming another instance or epoch is refused with `stale_session`.

A host starts with the human owning the session. `control.resume` gives the controller a lease that lasts
5 seconds unless `control.heartbeat` renews it. The lease ends, and whatever is running is
stopped, when heartbeats stop or on `control.takeover`; each starts a new epoch, and `describe` reports why in
`lastRevocation`. Nothing resumes by itself: the controller describes the session again and resumes.

The lease says only who controls the session, the controller or the human. Whether the session is locked or
disconnected changes neither: a lock is not someone taking the session back. `describe` says it in `interactiveDesktop`, for a controller that also drives the screen.

## Calls

A lease call is a POST to `/connector/control`:

```json
{"version": 1, "id": "any-id", "method": "control.heartbeat", "target": {"hostInstance": "h", "controlEpoch": 4}, "args": {}}
```

and answers `{"id", "result", "error"}`. A tool call is MCP `tools/call` on `/mcp` (Streamable HTTP, JSON
responses), with the target in `_meta["windows-tools/target"]`; a call without one is made for the current
target. The same envelope comes back as
`structuredContent`, with `isError` set when `error` is.

An error carries `code`, `message` and `delivery`. `not_sent` means the call surely did not run. `unknown` means
it may have: nothing is replayed, so the caller looks at what happened before it tries again.

## exec.run

Arguments: `command` (PowerShell, up to 32,000 UTF-16 units) and `timeoutMs` (1,000 to 600,000, default 30,000).
Each command runs in a new Windows PowerShell process as the session's user, from the profile directory, inside a
job object. It is stopped with everything it started at the deadline, when the lease ends, or when the caller closes
the HTTP response. A command that ends on its own leaves running what it started, such as a program opened with
`Start-Process`; output such a program writes to the command's own console is read for at most a second more.

Result: `state` (`succeeded`, `failed`, `timed_out` or `cancelled`), `exitCode`, `durationMs`, `output` (stdout and
stderr in the order they arrived, the last 64 KiB), `outputTruncated`, and `error`: why the host could not run it,
with `exitCode` null, or null. The exit code is that of
`powershell -Command` for the same text, except that a program's own code is kept: non-zero only when the last
statement failed. One command runs at a time; a second waits for the first to end.

## file.read and file.write

The host reads and writes the file itself, as the session's user, so a copy needs no process for each piece. Both
run like `exec.run`: one action at a time and only under the lease. A path is absolute. A piece is at most 524,288
bytes (512 KiB), which as base64 stays under the 1 MiB a request may be.

`file.read` takes `path`, `offset` (default 0) and `length` (1 to 524,288, the default) and returns `size`, the
file's whole size, `offset`, `bytes`, how many were read, and `data`, those bytes as base64. Past the end it reads
none. A caller reads on from `offset + bytes` until that reaches `size`.

`file.write` takes `path`, `data` (base64) and `append` (default false) and returns `size`, the file's size
afterwards, and `bytes`. Without `append` the bytes become the file: one that is there is replaced and folders that
are missing are made. With `append` they are added to the end of the file that is there, and a file that is not
there is an error. A file sent in pieces is one call without `append`, then one with it for each further piece.

A call that could not be made comes back `invalid_arguments` or `file_error` with the system's reason, `not_sent`;
a write that failed after it began comes back `file_error`, `unknown`, and the file's size tells how much arrived.

## screen.windows and screen.elements

Both read what Windows itself says of the session's screen and change nothing. They run like `exec.run`: one action at
a time and only under the lease. Places are in the screen's own pixels, as in a screenshot, on the primary display's
origin. `screen` is that display's `width` and `height`. Neither takes arguments. Windows that cannot be asked comes
back `screen_error`, `not_sent`.

`screen.windows` returns `windows`, front to back, each with its `id`, `process`, `left`, `top`, `right` and `bottom`.
Hidden and minimized windows are left out, and so are those that let clicks through. `front` is the id of the window
in front, `focus` of what has the keyboard, which is often a control inside it, and `menu` of the window whose menu is
open; each is null when there is none. A few of the shell's own windows, such as the Start menu, may be `front`
without being listed. Titles are left out.

`screen.elements` returns `elements`, those of the window in front as its program tells assistive tools of them (UI
Automation), after those of the windows above it that its own thread made, such as an open menu; each window is told of
once. An element comes before what is inside it, and `depth` says how far inside its window it is. Each has a `role`, `name`, `value` (null when it holds
none), place and `states`: any of `focused`, `disabled`, `offscreen`, `password`, `checked`, `unchecked`, `mixed`,
`selected`, `expanded` and `collapsed`. The value of a password box is always null. A name or value ends at 200,000
characters; Windows can give less of a very long name, or none. `cut` is null when all were read, else why not: `count`
(5,000 elements), `size` (1,000,000 characters of names and values), `time` (10 seconds), `unanswered` (a part whose program did not answer a question within 2 seconds
is left out) or `stopped`. When the window in front is the desktop, or has a side of
under 8 pixels, as background programs keep one that nobody sees, and nothing larger of its own is above it, the top
window that is larger and no tool window (as the taskbar is) is read in its place, if there is one. With no window in front, or while a program read before still holds up a question, it comes
back `screen_error`. A program tells as much of itself as it was made to: some tell only of their window.

## Browser tools

When installed, `tools/list` adds Chrome DevTools MCP's tools with `browser_` before each name, their schemas as the
server lists them. The host lists them from `browser\tools.json` beside it, the server's own list, which
`install-browser-tools.ps1` writes by running the host with `--list-browser-tools`; each start of the server lists them
again and rewrites the file when they changed. Without that file, listing them starts their server, so until a
`tools/list` has been made under the lease they are left out, and a controller lists tools again after `control.resume`. A call runs like `exec.run`: one action at a time, only under the lease, its target in `_meta`.
`result` is the server's own `tools/call` result (`content`, `isError`). A call the server refuses as unreadable or unknown
(JSON-RPC -32700, -32600, -32601 or -32602) comes back `invalid_arguments`, `not_sent`; any other JSON-RPC error comes
back `server_error`, `unknown`, and the server keeps running. A call stopped when the lease ends or the caller leaves (`cancelled`), after 60
seconds (`timed_out`), or whose server exits (`exited`) comes back `unknown`; the server and its Chrome are ended,
and the next call starts them again.

## Who is let in

One token of at least 32 characters, made by `--install` and sent as `Authorization: Bearer`. A request without it
gets 401 with an RFC 6750 challenge. The host serves 64 connections at once, at most 16 from one address; a
connection past either limit is closed at once. A browser Origin other than the host's own is refused. A request may
name another host than the address given to `--install`, as one through a forwarded port does: the token lets it in. A command has all of the user's access, so the token is the
key to the machine.

`--install <IPv4>` makes the token and a certificate for that address that signs itself, once, in
`%LOCALAPPDATA%\WindowsTools\state`, which only the user can read; a later run keeps them. It prints one line for the
controller, `https://<token>@<IPv4>:8767/<hex SHA-256 of the certificate>`, and the controller pins that fingerprint.
