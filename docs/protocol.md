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
| `exec.parse` | `windows_exec_parse` | Says what a PowerShell command would run, from PowerShell's own parser, and runs none of it |
| `file.read` | `windows_file_read` | Reads a piece of a file, as the session's user |
| `file.write` | `windows_file_write` | Writes a piece of a file, as the session's user |
| `file.list` | `windows_file_list` | Lists the files a set of paths names, with their sizes and ages |
| `screen.windows` | `windows_screen_windows` | Lists the windows on the screen, and says which has the keyboard |
| `screen.elements` | `windows_screen_elements` | Reads the elements of the window in front |
| `screen.at` | `windows_screen_at` | Reads the one element at a point of the screen, or the one that has the keyboard |
| `screen.selection` | `windows_screen_selection` | Reads what is selected where the keyboard is in the window in front |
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

## exec.parse

For a controller that decides, before it runs a command, whether a person has to see it first. Argument: `command`,
as for `exec.run`. The text is given to the parser of the same Windows PowerShell that `exec.run` uses, as data in a
variable of its environment: no part of it is run, and the host looks up no command through PowerShell, which
would load the module that holds it. It runs like `exec.run`, one action at a time and only under the lease, and
takes about as long as PowerShell takes to start; it is given up after 10 seconds.

Result:

- `commands`: every command in the text, those inside script blocks, subexpressions and strings too, in the order
  they are written. `name` is as written. `resolved` is the name after aliases, and `kind` what that name is in a
  session that has loaded nothing: `function` (one of PowerShell's own, or one the text defines), `cmdlet` (one of
  those PowerShell comes with, also when named with its module), `script` or `application` (a file named by its path,
  told by its ending alone, or a bare name found in the folders of `PATH`), else `unknown`, as a command of a module
  that is installed but not loaded is. A command whose name is no constant has the text that stands for the name
  in `name` (its first 200 units), null in `resolved`, and `unknown`.
- A file in a folder of `PATH` comes before a cmdlet whose module is not loaded yet: Windows PowerShell looks there
  first, so with a `Get-Content.cmd` on `PATH`, `Get-Content` and its alias `gc` run that file. Such a name is
  `application` or `script`, not `cmdlet`. Only the cmdlets of `Microsoft.PowerShell.Core`, which every session has
  from its start (`Where-Object`, `ForEach-Object`, `Get-Command`), are `cmdlet` whatever is on `PATH`, as is a name
  written with its module. The folders of `PATH` are listed once for a call.
- `arguments` of each command, in order: `parameter` is the name as written after the dash, or null; `text` is the
  argument's text when it is a constant, else null; `constant` is false for a variable, an expression, a script
  block or several values with commas between them. The host knows no cmdlet's parameters: the value that follows a
  parameter is the next argument, with `parameter` null, and one written `-Name:value` is in the parameter's own
  entry. A parameter name may be shortened as written.
- `redirects`: each redirection to a file, with `to` (null when no constant), `append` and `constant`. A merge such
  as `2>&1` is none.
- `dynamic`: the ways the text is more than commands with what is written to them, each named once and in this
  order:
  - `member_call`: a method is called, or a property or an item of an object is assigned to. Also a
    `ForEach-Object` or `Where-Object` that is given anything but script blocks to run, since a name given to them
    is a member called or read on each thing: `ForEach-Object Delete` deletes, and so does a script block where a
    name is taken, as in `-MemberName {Delete}`. Only a script block by itself, or after a parameter that can be
    none but `-Begin`, `-Process`, `-End`, `-RemainingScripts` or `-FilterScript`, is run and not such a name.
  - `command_expression`: a command whose name is no constant, as in `& $x`, and a script block that is called with
    `&` or `.`.
  - `invoke_expression`: `Invoke-Expression` or `[scriptblock]::Create`.
  - `assignment_to_drive`: a variable of a PowerShell drive is given a value, as `$env:` and `$function:` are and a
    file named `${C:\x}`: by an assignment, by `++` or `--`, or as the variable of a `foreach`, which writes the
    file once for each thing. It is said too where such a variable is a parameter or stands after `[ref]`.
  - `type_definition`: `Add-Type`, a class or an enum.
  - `assignment`: an assignment, `++` or `--`.
  - `splat`: a variable given to a command as `@name`.
  - `expression_input`: a pipeline that begins with something other than a command. A value written as a
    statement by itself is one, so a script block such as `{ $_.Name }` has it and `{ Get-Item $_ }` has not.
  - `variable`: any variable but `$_`, `$true`, `$false` and `$null`, also inside a string. One on a drive reads
    through that drive: `${C:\x.txt}` reads the file.
  - `other`: a `using` statement, a `switch -File`, which reads the file it names, an attribute other than those of
    parameters, or a type other than the plain ones that only hold a value (numbers, text, dates and the like),
    since making one from a text, as a cast does, may open a file.

  Reading a property is none of these.
- `reports`: every kind this host can put in `dynamic`, the same list in each answer, in the order above. A kind
  that is not in it is one the host does not look for.
- `errors`: the parser's errors, at most 20. What it read of such a text is still told, and may not be all.

PowerShell itself reads files while it parses some statements, before anything runs: the module or assembly a
`using module` or `using assembly` names, and those a `workflow` or a `configuration` needs. A text that holds the
word `workflow` or `configuration`, or `using` together with `module` or `assembly`, each as a whole word and in any
case, is therefore not given to the parser and comes back `parse_error`, also when the words only stand in a string.
A text the parser cannot be asked about for another reason, or in time, comes back `parse_error` too. All of these
are `not_sent`.

What a name means is told for a new session without a profile, as `exec.run` starts one. It cannot be told what the
name will mean once the text has run in part: a text may set an alias or add a folder to `PATH`, and a module in the
user's own module folder may hold a command of the same name as one PowerShell would load.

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

## file.list

For a controller that decides whether files a step would delete, overwrite or move are ones it made a moment ago.
It reads only, and runs like `exec.run`: one action at a time and only under the lease.

Arguments: `paths`, each absolute or relative to `from`, the absolute path of a folder; `deep` (default false), which
also lists all that is beneath a folder that is named; `most` (1 to 2,000, the default); and `literal` (default
false). Without `literal` a path is read as PowerShell reads one: `*`, `?` and `[a-c]` are wildcards for the names in
one folder, in either case, and a backtick before one of `*`, `?`, `[` and `]` takes it as written. `?` is one unit
of UTF-16, so two of them for a character outside the first plane, and a range is taken as written, with a name's
letter fitting it in either case, both as in PowerShell. Files that are hidden are listed too, though PowerShell
passes over them unless forced. Before any wildcard, `.` and `..` are taken away by their letters, as PowerShell and
Windows do.

Result: `items`, each with its `path`, `folder`, `size` in bytes (0 for a folder or a link), `madeMsAgo` and
`writtenMsAgo`, how long ago it was made and last written by the computer's own clock, and `link`. They come in the
order of `paths`, a folder before what is in it, names in order, each path once. A file that is named in two
spellings, as in another case, by a short name such as `PROGRA~1` or through a link, is listed under each. A link, whether a symbolic link or
a junction, is listed and not followed: with `deep` nothing beneath it is listed. `missing` holds the paths without
wildcards that name nothing, as a file still to be made does. `cut` is null when all were listed, else `count`
(more than `most`), `time` (10 seconds) or `stopped`. A folder is read to its end to find what a wildcard names, and
whenever one is not, `cut` says so: which of its names were read is then the disk's to choose.

`told` is false when a time among the items tells no age to trust: the item is not on a fixed disk of the computer
with NTFS or ReFS, wherever links on the way to it lead, or the system gives no such time or one more than 2 seconds
later than its clock, which is then given as 0. On NTFS a file keeps the time it was made when it is saved in
place, copied over, or deleted and made again at once, and a file moved from another disk gets a new one but keeps
when it was last written, so the earlier of the two is the oldest the file can be.

The host looks only at drives of the computer, named by their letter. A path that names another computer
(`\\server\share`) or a device is refused with `invalid_arguments` and nothing is asked of that computer: it would be
asked as the session's user before anyone has seen the path. Refused too, with `invalid_arguments`, is a path that
PowerShell reads in a way of its own, since a list that differs from what a command would touch is worse than none:

- a first part `~`, a name with a colon in it (a stream of a file, or a drive of PowerShell's own such as `HKCU:`),
  a path on a drive without its root (`C:name`), and one that begins `\\?\`;
- `..` after a part with a wildcard: PowerShell takes it away with the part before it, by their letters, so
  `none*\..\a.txt` is `a.txt` to it whatever the wildcard finds. A name that ends in a dot or a space there is
  refused too, as Windows drops those;
- a backtick anywhere but before `*`, `?`, `[` or `]`: PowerShell keeps one before a letter as part of the name, and
  reads two in a row in more than one way;
- a `[` without its `]`, and a range that runs backwards, as `[c-a]`, with which PowerShell finds nothing.

A folder that cannot be read comes back `file_error`, since what is in it is not known, and so does a name that is
no text. All of these are `not_sent`. The letters i of Turkish, with and without a dot, are taken for one letter, so
that the list is not short of what a session in that language would find.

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

## screen.at and screen.selection

For a controller that decides, before a click or a key, what it would land on. Both read only and run like
`exec.run`: one action at a time and only under the lease. Places are in the screen's own pixels as above.

`screen.at` takes `x` and `y`, both or neither, and returns the element at that point as its program tells assistive
tools of it, or without a point the element that has the keyboard. `element` has the `role`, `name`, `value`, place
and `states` of `screen.elements`, without `depth`, and is null when the program tells of nothing there. Its `value`
is what the element itself holds: the text of a document is not asked for, and a password's is always null.
`inside` holds its ancestors, outermost first and the screen itself left out, each with `role` and `name`: the 12
nearest when there are more. `window` is the top-level window it is in, by the `id` that `screen.windows` lists it
under, with its `title` and `process`, the file name of its program, each as Windows itself keeps them; `process`
is null when Windows does not say. `lands` is the window, told in the same way, that Windows itself has a click at
the point land in, or without a point the window in front, which takes the keys; no program is asked for it. An
element is what its program says is there, so when `window` is not the window of `lands`, a click or key does not
reach the element that was told of. `screen` is as above. `cut` is null, or `unanswered` when the program did not
answer a question: each question is given 0.8 seconds and the call 1 second, after which `element` is null. When no
element tells of a window, `window` is `lands`. It is `stopped` when the caller left. The first call after the host
starts also starts UI Automation.

`screen.selection` takes no arguments and returns `window`, the window in front as above, `items`, `files` and
`cut`. When the window is a File Explorer window or the desktop and the keyboard is in its view of files, the shell
is asked, in a Windows PowerShell of the host's own: each selected item has its `name` as shown and its full `path`,
or null for one that is no file or folder on a disk, and `files` is true when every item has a path. A File
Explorer window with several tabs cannot say which tab shows, so it is not told of this way. In every other case,
with the keyboard in the folder tree or in another program, `items` holds the names the program itself tells
assistive tools are selected, each with `path` null, and `files` is false: those of the element that has the
keyboard when it holds a selection, as a list does, else of the list or tree that the item with the keyboard
belongs to, else none. Selected text is no item. `cut` is null, `count` (2,000 items), `unanswered` (the program
did not answer within 3 seconds), `time` (the shell did not answer within 10 seconds) or `stopped`. With no window
in front it comes back `screen_error`.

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
