//! The model-facing MCP tools: wire names, descriptions and argument schemas. The lease calls
//! are not tools; a connector makes them on its own route.
use rmcp::model::Tool;
use serde_json::{Value, json};
use std::sync::LazyLock;

pub const DESCRIBE: &str = "windows_describe";
pub const EXEC_RUN: &str = "windows_exec_run";
pub const EXEC_PARSE: &str = "windows_exec_parse";
pub const FILE_READ: &str = "windows_file_read";
pub const FILE_WRITE: &str = "windows_file_write";
pub const FILE_LIST: &str = "windows_file_list";
pub const SCREEN_WINDOWS: &str = "windows_screen_windows";
pub const SCREEN_ELEMENTS: &str = "windows_screen_elements";
pub const SCREEN_AT: &str = "windows_screen_at";
pub const SCREEN_SELECTION: &str = "windows_screen_selection";

/// In this order, which keeps `tools/list` deterministic.
pub static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    vec![
        tool(
            DESCRIBE,
            true,
            "Read the Windows session's identity, who holds it and what the host can do. This grants nothing.",
            json!({}),
            &[],
        ),
        tool(
            EXEC_RUN,
            false,
            "Run a PowerShell command in the Windows session and wait for it: returns how it ended, its exit code and the end of what it printed. It starts in the user's profile directory and is stopped at the deadline. A program it starts with Start-Process keeps running once the command ends on its own, but not when it is stopped; that program's output is not returned. Nothing is replayed: after a lost reply, check what it did before running it again.",
            json!({
                "command": {"type": "string", "minLength": 1, "maxLength": crate::jobs::MAX_COMMAND},
                "timeoutMs": {
                    "type": "integer",
                    "minimum": 1000,
                    "maximum": 600000,
                    "default": crate::jobs::DEFAULT_TIMEOUT_MS
                }
            }),
            &["command"],
        ),
        tool(
            EXEC_PARSE,
            true,
            "Say what a PowerShell command would run, from PowerShell's own parser, without running any of it: each command in the text with its name, the name after aliases, its kind (cmdlet, function, application, script or unknown) and its arguments, each redirection to a file, and in dynamic the ways the text is more than commands with what is written to them, such as a .NET method call, Invoke-Expression, an assignment or a variable; reports lists every such way the host looks for. errors holds the parser's errors. A name is told as a session that has loaded nothing reads it: where a file on PATH has the name of a cmdlet whose module is not loaded yet, that file is what would run, and the kind is application or script. A text that holds a using module, using assembly, workflow or configuration keyword is refused with parse_error: PowerShell reads files while it parses those.",
            json!({
                "command": {"type": "string", "minLength": 1, "maxLength": crate::jobs::MAX_COMMAND}
            }),
            &["command"],
        ),
        tool(
            FILE_READ,
            true,
            "Read a piece of a file in the Windows session, as its user: the bytes from offset as base64, how many, and the file's whole size. A call reads up to length bytes and none past the end.",
            json!({
                "path": {"type": "string", "minLength": 1, "description": "The file's absolute path."},
                "offset": {"type": "integer", "minimum": 0, "default": 0},
                "length": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": windows_tools_core::files::MAX_PIECE,
                    "default": windows_tools_core::files::MAX_PIECE
                }
            }),
            &["path"],
        ),
        tool(
            FILE_WRITE,
            false,
            "Write a piece of a file in the Windows session, as its user, and return the file's size afterwards. Without append the bytes become the file, replacing one that is there, and folders that are missing are made; with append they are added to the end of the file that is there. Nothing is replayed: after a lost reply, read the file's size before writing the piece again.",
            json!({
                "path": {"type": "string", "minLength": 1, "description": "The file's absolute path."},
                "data": {
                    "type": "string",
                    "description": format!("The bytes as base64, at most {} of them.", windows_tools_core::files::MAX_PIECE)
                },
                "append": {"type": "boolean", "default": false}
            }),
            &["path", "data"],
        ),
        tool(
            FILE_LIST,
            true,
            "List the files and folders a set of paths names in the Windows session, PowerShell's wildcards resolved: each one's path, whether it is a folder or a link, its size, and how many milliseconds ago it was made and last written by the computer's own clock. missing holds the paths without wildcards that name nothing. told is false when a time is no age to trust: the disk is not a fixed NTFS or ReFS disk of the computer, or a time is later than its clock. A link is listed and not followed. A path on another computer is refused and that computer is not asked. A path PowerShell would resolve in a way of its own is refused too, as one with .. after a wildcard. cut says why not all were listed: count, time or stopped.",
            json!({
                "paths": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1},
                    "description": "Absolute paths, or paths relative to from. * ? and [a-c] are wildcards, and a backtick before one of * ? [ ] takes it as written."
                },
                "from": {"type": "string", "description": "The absolute path of the folder that relative paths start in."},
                "deep": {"type": "boolean", "default": false, "description": "Also list all that is beneath a folder that is named."},
                "most": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": windows_tools_core::files::MAX_LISTED,
                    "default": windows_tools_core::files::MAX_LISTED
                },
                "literal": {"type": "boolean", "default": false, "description": "Take every path as written, without wildcards."}
            }),
            &["paths"],
        ),
        tool(
            SCREEN_WINDOWS,
            true,
            "List the windows on the Windows session's screen, front to back, each with its id, process and place in screen pixels, and say which is in front, what has the keyboard and whose menu is open. Some of the shell's own, such as the Start menu, are only told of as the one in front.",
            json!({}),
            &[],
        ),
        tool(
            SCREEN_ELEMENTS,
            true,
            "Read the elements of the window in front, or of the top program's window when that one is the desktop or too small to see, and of its own menus and dialogs above it, as the program tells assistive tools of them: each one's role, name, text, place in screen pixels and states, outermost first. A password's text is left out. cut says why not all were read: count, size, time, unanswered or stopped.",
            json!({}),
            &[],
        ),
        tool(
            SCREEN_AT,
            true,
            "Read the one element at a point of the screen, or without a point the element that has the keyboard, as its program tells assistive tools of it: its role, name, text, place in screen pixels and states, its ancestors in inside, outermost first, and the window it is in with its id, title and program. lands is the window Windows itself has a click there land in, or without a point the window in front; when it is another window than the element's, a click does not reach the element. A password's text is left out. element is null when the program tells of nothing there. cut is unanswered when the program did not answer within about a second, or stopped.",
            json!({
                "x": {"type": "integer", "description": "In screen pixels; give both x and y, or neither."},
                "y": {"type": "integer"}
            }),
            &[],
        ),
        tool(
            SCREEN_SELECTION,
            true,
            "Read what is selected where the keyboard is in the window in front: the names of the selected items, and for files selected in a File Explorer window or on the desktop their full paths, as the shell tells them. files says whether every item has a path; a File Explorer window with several tabs gives names only, as does any other program. cut says why not all were read: count, unanswered, time or stopped.",
            json!({}),
            &[],
        ),
    ]
});

fn tool(
    name: &str,
    read_only: bool,
    description: &str,
    properties: Value,
    required: &[&str],
) -> Tool {
    let definition = json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false
        },
        "outputSchema": envelope(),
        "annotations": {
            "readOnlyHint": read_only,
            "destructiveHint": !read_only,
            "idempotentHint": false,
            "openWorldHint": true
        }
    });
    serde_json::from_value(definition).expect("Static MCP schema")
}

/// A relayed tool as listed, returning the same envelope as the host's own.
pub fn relayed(listed: &Value) -> Option<Tool> {
    let mut definition = listed.clone();
    definition["outputSchema"] = envelope();
    serde_json::from_value(definition).ok()
}

/// Every tool returns the native response envelope; failures also set `isError`.
fn envelope() -> Value {
    json!({
        "type": "object",
        "properties": {
            "id": {"type": "string"},
            "result": {"description": "Method result; null when error is set."},
            "error": {
                "anyOf": [
                    {"type": "null"},
                    {
                        "type": "object",
                        "properties": {
                            "code": {"type": "string"},
                            "message": {"type": "string"},
                            "delivery": {"type": "string", "enum": ["not_sent", "unknown"]}
                        },
                        "required": ["code", "message", "delivery"]
                    }
                ]
            }
        },
        "required": ["id", "result", "error"]
    })
}
