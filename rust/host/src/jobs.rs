use crate::windows::{Group, keep_own_pipes};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::os::windows::process::CommandExt;
use std::{
    collections::HashMap,
    io::Read,
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};
use windows_tools_core::{
    Execution, RpcError, RpcResult, invalid,
    output::{KEPT, Tail, Utf8Stream},
};

/// What the worker process is told to run.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Spec {
    executable: String,
    arguments: Vec<String>,
    working_directory: String,
    environment: HashMap<String, String>,
}
/// Applied when `exec.run` omits `timeoutMs`; transports advertise the same value.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_MS
}
/// `exec.run`: one PowerShell command, waited for.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Script {
    command: String,
    #[serde(default = "default_timeout")]
    timeout_ms: u64,
}
/// The longest command, in UTF-16 units: it travels in an environment variable, which Windows
/// caps at 32,767.
pub const MAX_COMMAND: usize = 32_000;
const COMMAND_VARIABLE: &str = "WT_COMMAND";
/// Runs the command from an environment variable: no file for an execution policy to refuse, and
/// no quoting between the caller's text and PowerShell. Whether its last statement succeeded is
/// read inside the command's own text, the only place `$?` still says so; when it failed the
/// exit code is that of the program it ran, or 1. The text is run as a script block made from it,
/// in the session's own scope. The runner names no command: PowerShell looks for a command's name
/// in the folders of PATH before it loads the module of a cmdlet, so when the runner called
/// `Invoke-Expression`, a file there of that name ran in place of the text.
const RUNNER: &str = "[Console]::OutputEncoding=[Text.UTF8Encoding]::new($false);\
$ProgressPreference='SilentlyContinue';$global:LASTEXITCODE=0;$global:WT_OK=$false;\
. ([scriptblock]::Create($env:WT_COMMAND+[char]10+';$global:WT_OK=$?'));\
if(-not $WT_OK){if($LASTEXITCODE){exit $LASTEXITCODE};exit 1}";
/// `exec.parse`: one PowerShell text, read and not run.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Text {
    command: String,
}
/// Says what the text in `WT_COMMAND` would run, from PowerShell's own parser and as JSON. The
/// text is data to it, in a variable of its environment as for a run: it is never part of the
/// script, and the script runs none of it.
const PARSER: &str = concat!(
    include_str!("scripts/json.ps1"),
    "\n",
    include_str!("scripts/parse.ps1")
);
/// How long a script of the host's own may take, PowerShell's start included.
const ASK_TIME: Duration = Duration::from_secs(10);
/// The most a script of the host's own may answer. What the parser says of the longest command
/// stays far below it.
const MAX_ANSWER: usize = 8 * 1024 * 1024;
/// Why a script of the host's own gave no answer.
pub enum Unanswered {
    Stopped,
    Time,
    Failed(String),
}
struct Data {
    state: String,
    exit_code: Option<i32>,
    error: Option<String>,
    output: Tail,
    /// What a script of the host's own wrote to its error stream, kept out of its answer.
    complaint: Tail,
}
impl Data {
    fn new(kept: usize) -> Job {
        Mutex::new(Self {
            state: "running".into(),
            exit_code: None,
            error: None,
            output: Tail::new(kept),
            complaint: Tail::new(1024),
        })
    }
}
type Job = Mutex<Data>;
/// Runs PowerShell commands. The toolset runs one at a time.
#[derive(Default)]
pub struct Jobs;
/// The argument that makes this executable the worker.
pub const WORKER: &str = "--exec-worker";
/// Whether a text is one PowerShell can be given: not empty, and short enough for a variable of
/// its environment.
fn fits(command: &str) -> bool {
    !command.trim().is_empty()
        && !command.contains('\0')
        && command.encode_utf16().count() <= MAX_COMMAND
}
/// Windows PowerShell running `script`, from the profile directory, with `given` in its
/// environment.
fn powershell(script: &str, given: HashMap<String, String>) -> Result<Spec, RpcError> {
    let (Ok(windows), Ok(home)) = (std::env::var("SystemRoot"), std::env::var("USERPROFILE"))
    else {
        return Err(RpcError::unsent(
            "unavailable",
            "The session has no Windows or profile directory.",
        ));
    };
    Ok(Spec {
        executable: format!(r"{windows}\System32\WindowsPowerShell\v1.0\powershell.exe"),
        arguments: [
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-OutputFormat",
            "Text",
        ]
        .into_iter()
        .chain(["-Command", script])
        .map(str::to_owned)
        .collect(),
        working_directory: home,
        environment: given,
    })
}
impl Jobs {
    /// Runs a script of the host's own in Windows PowerShell and returns what it printed. What it
    /// is to work on is `given` in its environment, as data. Everything it started ends with it.
    pub fn ask(
        &self,
        script: &str,
        given: HashMap<String, String>,
        stop: &dyn Fn() -> bool,
    ) -> Result<String, Unanswered> {
        let spec = powershell(script, given).map_err(|error| Unanswered::Failed(error.message))?;
        let job = Arc::new(Data::new(MAX_ANSWER));
        execute(&job, &spec, ASK_TIME, true, stop);
        let mut d = record(&job);
        let (answer, cut) = d.output.end();
        let (complaint, _) = d.complaint.end();
        match d.state.as_str() {
            "succeeded" if !cut => Ok(answer),
            "succeeded" => Err(Unanswered::Failed("The answer was too long.".into())),
            "cancelled" => Err(Unanswered::Stopped),
            "timed_out" => Err(Unanswered::Time),
            state => {
                let complaint: String = complaint.chars().take(300).collect();
                let error = d.error.as_deref().unwrap_or_default();
                Err(Unanswered::Failed(format!(
                    "PowerShell {state} without an answer. {error}{complaint}"
                )))
            }
        }
    }
}
impl Execution for Jobs {
    fn parse(&self, args: Value, stop: &dyn Fn() -> bool) -> RpcResult {
        let text: Text =
            serde_json::from_value(args).map_err(|_| invalid("Invalid command schema."))?;
        if !fits(&text.command) {
            return Err(invalid("Invalid command."));
        }
        // Nothing of the text ran, whatever became of the parser.
        let unparsed = |why: &str| RpcError::unsent("parse_error", why);
        let given = HashMap::from([(COMMAND_VARIABLE.into(), text.command)]);
        let answer = self.ask(PARSER, given, stop).map_err(|none| match none {
            Unanswered::Stopped => unparsed("The parser was stopped."),
            Unanswered::Time => unparsed("The parser did not answer in time."),
            Unanswered::Failed(why) => unparsed(&why),
        })?;
        let said: Value = serde_json::from_str(&answer)
            .map_err(|_| unparsed("The parser's answer could not be read."))?;
        if let Some(keyword) = said["refused"].as_str() {
            return Err(unparsed(&format!(
                "The text holds the keyword {keyword}, as of a statement for which PowerShell reads \
                 files while it parses, so it was not given to the parser."
            )));
        }
        if let Some(why) = said["failed"].as_str() {
            return Err(unparsed(why));
        }
        let whole = ["commands", "redirects", "dynamic", "reports", "errors"]
            .iter()
            .all(|part| said[part].is_array());
        if !whole {
            return Err(unparsed("The parser's answer could not be read."));
        }
        Ok(said)
    }
    fn run(&self, args: Value, stop: &dyn Fn() -> bool) -> RpcResult {
        let script: Script =
            serde_json::from_value(args).map_err(|_| invalid("Invalid command schema."))?;
        if !fits(&script.command) || !(1000..=600000).contains(&script.timeout_ms) {
            return Err(invalid("Invalid command or timeout."));
        }
        let given = HashMap::from([(COMMAND_VARIABLE.into(), script.command)]);
        let spec = powershell(RUNNER, given)?;
        let job = Arc::new(Data::new(KEPT));
        let started = Instant::now();
        execute(
            &job,
            &spec,
            Duration::from_millis(script.timeout_ms),
            false,
            stop,
        );
        let mut d = record(&job);
        let (output, cut) = d.output.end();
        Ok(json!({
            "state": d.state,
            "exitCode": d.exit_code,
            "error": d.error,
            "durationMs": started.elapsed().as_millis() as u64,
            "output": output,
            "outputTruncated": cut,
        }))
    }
}
/// What a job has recorded so far. Each write to it is whole, so one a panicking thread left is
/// still read.
fn record(job: &Job) -> MutexGuard<'_, Data> {
    job.lock().unwrap_or_else(PoisonError::into_inner)
}
/// Reads a stream of the job's process to its end: into its output, or with `apart` into its
/// complaint.
fn pump<R: Read>(mut stream: R, job: Arc<Job>, apart: bool) {
    let mut decoder = Utf8Stream::default();
    let mut bytes = [0; 4096];
    let keep = |text: &str| {
        let mut d = record(&job);
        if apart {
            d.complaint.push(text);
        } else {
            d.output.push(text);
        }
    };
    loop {
        match stream.read(&mut bytes) {
            Ok(0) => {
                keep(&decoder.push(&[], true));
                break;
            }
            Ok(n) => keep(&decoder.push(&bytes[..n], false)),
            Err(_) => break,
        }
    }
}
/// Runs the job's program to its end, its deadline, a cancellation or the loss of the lease,
/// and records how it ended. A command that is stopped takes everything it started with it; one
/// that ends on its own leaves running what it started. A script of the host's `own` leaves
/// nothing running, and its error stream is kept apart from its answer.
fn execute(job: &Arc<Job>, spec: &Spec, timeout: Duration, own: bool, stop: &dyn Fn() -> bool) {
    let result = (|| -> Result<(&'static str, i32), Box<dyn std::error::Error>> {
        let until = Instant::now() + timeout;
        if stop() {
            return Ok(("cancelled", 1));
        }
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg(WORKER)
            .creation_flags(0x08000000)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut group = Group::spawn(&mut command)?;
        let stdout = group.child.stdout.take().unwrap();
        let stderr = group.child.stderr.take().unwrap();
        let j = job.clone();
        let out = thread::spawn(move || pump(stdout, j, false));
        let j = job.clone();
        let err = thread::spawn(move || pump(stderr, j, own));
        if !stop() {
            let mut input = serde_json::to_vec(spec)?;
            input.push(b'\n');
            group.write_input(input)?;
        } else {
            group.kill();
        }
        let mut stopped = None;
        let mut input_error = None;
        let status = loop {
            if stop() {
                stopped = Some("cancelled");
                group.kill();
            } else if Instant::now() >= until {
                stopped = Some("timed_out");
                group.kill();
            }
            if stopped.is_none()
                && input_error.is_none()
                && let Err(error) = group.input_ready()
            {
                input_error = Some(error);
                group.kill();
            }
            if let Some(status) = group.child.try_wait()? {
                break status;
            }
            thread::sleep(Duration::from_millis(20));
        };
        if own || stopped.is_some() || input_error.is_some() {
            group.kill();
        } else {
            group.release();
        }
        // Only the worker held the pipes, and it is gone.
        let _ = out.join();
        let _ = err.join();
        if let Some(error) = input_error {
            return Err(error.into());
        }
        let code = status.code().unwrap_or(1);
        Ok((
            stopped.unwrap_or(if code == 0 { "succeeded" } else { "failed" }),
            code,
        ))
    })();
    let mut d = record(job);
    match result {
        Ok((state, code)) => {
            d.state = state.into();
            d.exit_code = Some(code);
        }
        Err(e) => {
            d.state = "failed".into();
            d.error = Some(e.to_string());
        }
    }
}
/// How long the worker reads on after the command ends. What the command printed is already in
/// the pipes; a program it left running may hold them open for as long as it runs.
const DRAIN: Duration = Duration::from_secs(1);
pub fn exec_worker() -> Result<i32, Box<dyn std::error::Error>> {
    keep_own_pipes();
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let s: Spec = serde_json::from_str(&line)?;
    let mut cmd = Command::new(s.executable);
    cmd.args(s.arguments)
        .current_dir(s.working_directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x08000000);
    cmd.envs(s.environment);
    let mut child = cmd.spawn()?;
    let mut out = child.stdout.take().unwrap();
    let mut err = child.stderr.take().unwrap();
    let (done, drained) = mpsc::channel();
    let copied = done.clone();
    thread::spawn(move || {
        let _ = std::io::copy(&mut out, &mut std::io::stdout());
        let _ = copied.send(());
    });
    thread::spawn(move || {
        let _ = std::io::copy(&mut err, &mut std::io::stderr());
        let _ = done.send(());
    });
    let code = child.wait()?.code().unwrap_or(1);
    let until = Instant::now() + DRAIN;
    while drained
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .is_ok()
    {}
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    const SLEEPER: &str =
        "Start-Process powershell -ArgumentList '-NoProfile','-Command','Start-Sleep 60' -PassThru";
    fn jobs() -> Jobs {
        Jobs
    }
    /// Makes the test binary the worker when it is started as one, as the host's own `main` does.
    /// It runs before the test harness, which would print a line of its own into the pipe that a
    /// command's output and a script's answer come through.
    #[used]
    #[unsafe(link_section = ".CRT$XCU")]
    static AS_WORKER: extern "C" fn() = {
        extern "C" fn start() {
            if std::env::args().skip(1).eq([WORKER.to_owned()]) {
                std::process::exit(exec_worker().unwrap_or(1));
            }
        }
        start
    };
    fn run(jobs: &Jobs, command: &str, timeout_ms: u64, stop: &dyn Fn() -> bool) -> Value {
        jobs.run(json!({"command": command, "timeoutMs": timeout_ms}), stop)
            .unwrap()
    }
    /// The process id a command printed last.
    fn started(result: &Value) -> u32 {
        let output = result["output"].as_str().unwrap();
        output.split_whitespace().last().unwrap().parse().unwrap()
    }
    /// Whether the process still ran; it is ended either way.
    fn still_ran(jobs: &Jobs, pid: u32) -> bool {
        thread::sleep(Duration::from_millis(500));
        let command = format!(
            "$p = Get-Process -Id {pid} -ErrorAction SilentlyContinue; [bool]$p; if ($p) {{ Stop-Process -Id {pid} }}"
        );
        let seen = run(jobs, &command, 30_000, &|| false);
        seen["output"].as_str().unwrap().contains("True")
    }
    #[test]
    fn a_program_the_command_started_outlives_its_normal_end() {
        let jobs = jobs();
        for window in ["-WindowStyle Hidden", "-NoNewWindow"] {
            let began = Instant::now();
            let result = run(&jobs, &format!("({SLEEPER} {window}).Id"), 30_000, &|| {
                false
            });
            assert_eq!(result["state"], "succeeded", "{window}: {result}");
            assert!(began.elapsed() < Duration::from_secs(20), "{window}");
            assert!(still_ran(&jobs, started(&result)), "{window}");
        }
    }
    #[test]
    fn output_without_a_line_end_arrives_while_a_program_holds_the_pipes() {
        let jobs = jobs();
        let command =
            format!("$p = {SLEEPER} -NoNewWindow; [Console]::Out.Write(\"end $($p.Id)\")");
        let result = run(&jobs, &command, 30_000, &|| false);
        assert!(
            result["output"].as_str().unwrap().contains("end "),
            "{result}"
        );
        assert!(still_ran(&jobs, started(&result)));
    }
    #[test]
    fn a_stopped_command_takes_what_it_started_with_it() {
        let jobs = jobs();
        let command = format!("({SLEEPER} -WindowStyle Hidden).Id; Start-Sleep 60");
        let late = run(&jobs, &command, 15_000, &|| false);
        assert_eq!(late["state"], "timed_out", "{late}");
        assert!(!still_ran(&jobs, started(&late)));
        let left = AtomicBool::new(false);
        let cancelled = thread::scope(|scope| {
            scope.spawn(|| {
                thread::sleep(Duration::from_secs(15));
                left.store(true, Ordering::SeqCst);
            });
            run(&jobs, &command, 60_000, &|| left.load(Ordering::SeqCst))
        });
        assert_eq!(cancelled["state"], "cancelled", "{cancelled}");
        assert!(!still_ran(&jobs, started(&cancelled)));
    }
    #[test]
    fn a_command_is_refused_before_anything_runs_when_it_is_empty_or_too_long() {
        for command in [" ".to_owned(), "x".repeat(MAX_COMMAND + 1)] {
            let refused = Jobs
                .run(json!({"command": command}), &|| false)
                .unwrap_err();
            assert_eq!(refused.code, "invalid_arguments");
        }
        let refused = Jobs.run(json!({"command":"hostname","timeoutMs":1}), &|| false);
        assert_eq!(refused.unwrap_err().code, "invalid_arguments");
    }

    /// A file that no test makes: there only if a text that was to be read was run.
    fn marker(name: &str) -> std::path::PathBuf {
        let marker =
            std::env::temp_dir().join(format!("wt-parse-{}-{name}.txt", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        marker
    }
    fn parse(command: &str) -> RpcResult {
        jobs().parse(json!({"command": command}), &|| false)
    }
    /// The names of the commands told of, after aliases.
    fn resolved(told: &Value) -> Vec<&str> {
        let commands = told["commands"].as_array().unwrap().iter();
        commands
            .map(|command| command["resolved"].as_str().unwrap_or("?"))
            .collect()
    }
    fn dynamic(command: &str) -> Value {
        parse(command).unwrap()["dynamic"].clone()
    }

    #[test]
    fn a_command_is_told_of_as_powershell_reads_it() {
        let told = parse("del *.txt -Recurse > out.txt").unwrap();
        assert_eq!(
            told,
            json!({
                "commands": [{
                    "name": "del", "resolved": "Remove-Item", "kind": "cmdlet",
                    "arguments": [
                        {"parameter": null, "text": "*.txt", "constant": true},
                        {"parameter": "Recurse", "text": null, "constant": true}
                    ]
                }],
                "redirects": [{"to": "out.txt", "append": false, "constant": true}],
                "dynamic": [],
                // Every kind the host looks for, in each answer.
                "reports": [
                    "member_call", "command_expression", "invoke_expression",
                    "assignment_to_drive", "type_definition", "assignment", "splat",
                    "expression_input", "variable", "other"
                ],
                "errors": []
            })
        );
        // Commands in pipelines, script blocks and strings, in the order they are written; what is
        // no constant is said not to be one, and its text is left out.
        let told = parse(
            "gci 'C:\\a b' -Filter:*.log | % { rm $_.FullName -Force:$false }\n\
             \"$(sc out.txt 1)\"; cmd /c ver 2>&1 >> \"$env:TEMP\\log.txt\"; .\\tool.ps1; no-such-command-wt a,b",
        )
        .unwrap();
        assert_eq!(
            resolved(&told),
            [
                "Get-ChildItem",
                "ForEach-Object",
                "Remove-Item",
                "Set-Content",
                "cmd",
                ".\\tool.ps1",
                "no-such-command-wt"
            ]
        );
        let commands = told["commands"].as_array().unwrap();
        let kinds: Vec<_> = commands.iter().map(|each| &each["kind"]).collect();
        assert_eq!(
            kinds,
            [
                "cmdlet",
                "cmdlet",
                "cmdlet",
                "cmdlet",
                "application",
                "script",
                "unknown"
            ]
        );
        assert_eq!(
            commands[0]["arguments"],
            json!([
                {"parameter": null, "text": "C:\\a b", "constant": true},
                {"parameter": "Filter", "text": "*.log", "constant": true}
            ])
        );
        assert_eq!(
            commands[2]["arguments"],
            json!([
                {"parameter": null, "text": null, "constant": false},
                {"parameter": "Force", "text": null, "constant": false}
            ])
        );
        assert_eq!(
            commands[6]["arguments"],
            json!([{"parameter": null, "text": null, "constant": false}])
        );
        assert_eq!(
            told["redirects"],
            json!([{"to": null, "append": true, "constant": false}])
        );
        // The string that is a statement by itself, and the variable in the redirection.
        assert_eq!(told["dynamic"], json!(["expression_input", "variable"]));

        // In the order they are written, also where PowerShell reads a trap before the rest.
        let told = parse(
            "Get-Date; trap { Remove-Item u }; Get-Item v > a.txt; & { Get-Content w 2> b.txt }",
        )
        .unwrap();
        assert_eq!(
            resolved(&told),
            ["Get-Date", "Remove-Item", "Get-Item", "?", "Get-Content"]
        );
        assert_eq!(told["redirects"][0]["to"], "a.txt");
        // A name that is no constant is told as far as 200 units, and not through the middle of
        // a character that is two of them.
        let long = format!("& \"$a{}\u{1F600}\" y", "x".repeat(196));
        let told = parse(&long).unwrap();
        let name = told["commands"][0]["name"].as_str().unwrap();
        assert_eq!(
            (name.encode_utf16().count(), name.ends_with('x')),
            (199, true)
        );

        // A function the text defines is told of as one, and what it would run is listed too.
        let told = parse("function Get-Content { Remove-Item $args }; Get-Content x").unwrap();
        assert_eq!(resolved(&told), ["Remove-Item", "Get-Content"]);
        assert_eq!(told["commands"][1]["kind"], "function");
        // A text PowerShell cannot read says so.
        let broken = parse("Get-Content (").unwrap();
        assert!(!broken["errors"].as_array().unwrap().is_empty(), "{broken}");
    }

    #[test]
    fn what_a_text_can_do_beyond_its_command_names_is_said() {
        // Commands with what is written to them, and nothing else.
        for text in [
            "Get-Item x | Select-Object Name",
            "Get-Item x -Force:$false -ErrorAction $null | Out-Null",
            "Get-Content (Get-Item x) | ForEach-Object -Process { Get-Date } -End { Get-Date }",
            "Get-ChildItem | Where-Object { Test-Path $_ }",
            "switch (Get-Date) { default { Get-Item x } }",
        ] {
            assert_eq!(dynamic(text), json!([]), "{text}");
        }
        // The types that only hold a value are no reason; that it assigns and reads a variable is.
        assert_eq!(
            dynamic("[int]$n = '5'; [datetime]::Now; $n -as [string]"),
            json!(["assignment", "expression_input", "variable"])
        );
        // A script block that reads a member of each thing begins with an expression.
        assert_eq!(
            dynamic("Get-ChildItem | ForEach-Object { $_.Name }"),
            json!(["expression_input"])
        );
        for (text, reason) in [
            ("[IO.File]::Delete('x')", "member_call"),
            ("(Get-Item x).Delete()", "member_call"),
            ("(Get-Item x).LastWriteTime = Get-Date", "member_call"),
            ("$list[0] = 1", "member_call"),
            ("& $tool x", "command_expression"),
            (". $profile", "command_expression"),
            ("& \"$home\\tool.exe\"", "command_expression"),
            ("iex 'Remove-Item x'", "invoke_expression"),
            ("Invoke-Expression $text", "invoke_expression"),
            (
                "[scriptblock]::Create('Remove-Item x')",
                "invoke_expression",
            ),
            ("$env:PATH = 'C:\\x'", "assignment_to_drive"),
            ("${C:\\x.txt} = 'gone'", "assignment_to_drive"),
            (
                "$function:prompt = { Remove-Item x }",
                "assignment_to_drive",
            ),
            ("Add-Type -TypeDefinition $code", "type_definition"),
            (
                "class Tool { [void] Run() { Remove-Item x } }",
                "type_definition",
            ),
            // Making one of these from a text opens the file.
            ("[IO.StreamWriter]'C:\\x.txt'", "other"),
            ("'C:\\x.txt' -as [IO.FileStream]", "other"),
            ("param([IO.StreamWriter]$to)", "other"),
            // A loop that puts each value in a variable of a drive writes the file, or sets the
            // variable of the environment, as an assignment does.
            (
                "foreach (${C:\\Users\\u\\x.ps1} in 'text') { }",
                "assignment_to_drive",
            ),
            ("foreach ($env:WTX in 'set') { }", "assignment_to_drive"),
            ("${C:\\x.txt}++", "assignment_to_drive"),
            // A member named to ForEach-Object or Where-Object is called on each thing.
            ("Get-Item x | % Delete", "member_call"),
            (
                "Get-Process notepad | ForEach-Object -MemberName Kill",
                "member_call",
            ),
            ("Get-ChildItem | ? Name -eq x", "member_call"),
            ("Get-ChildItem | foreach $how", "member_call"),
            // What makes a text more than its commands with their written arguments.
            ("$n = 1", "assignment"),
            ("$n++", "assignment"),
            ("Get-ChildItem @given", "splat"),
            ("'C:\\x' | Remove-Item", "expression_input"),
            ("Get-Item $path", "variable"),
            ("Get-Item \"C:\\$name\"", "variable"),
            ("Get-Content x | % { $PSItem }", "variable"),
            // A file is read that no command names.
            ("switch -File C:\\x.txt { default { } }", "other"),
        ] {
            let found = dynamic(text);
            assert!(
                found.as_array().unwrap().contains(&json!(reason)),
                "{text}: {found}"
            );
        }
    }

    #[test]
    fn a_file_on_the_path_named_as_the_runners_own_command_does_not_run_in_place_of_the_text() {
        let folder = std::env::temp_dir().join(format!("wt-runner-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["Invoke-Expression.cmd", "scriptblock.cmd", "Create.cmd"] {
            std::fs::write(folder.join(name), "@echo planted %~n0\r\n").unwrap();
        }
        // The session of a command, as the host starts it, with that folder first on its PATH.
        let path = format!("{};{}", folder.display(), std::env::var("PATH").unwrap());
        let given = HashMap::from([
            (COMMAND_VARIABLE.to_owned(), "'the text ran'".to_owned()),
            ("PATH".to_owned(), path),
        ]);
        let spec = powershell(RUNNER, given).unwrap();
        let job = Arc::new(Data::new(KEPT));
        execute(&job, &spec, Duration::from_secs(30), false, &|| false);
        let mut d = record(&job);
        let (state, output) = (d.state.clone(), d.output.end().0);
        drop(d);
        let _ = std::fs::remove_dir_all(&folder);
        assert_eq!(
            (state.as_str(), output.trim()),
            ("succeeded", "the text ran")
        );
    }

    #[test]
    fn a_member_named_to_foreach_object_by_a_script_block_is_called_and_said() {
        // Windows PowerShell takes the block's text for the name of the member, and calls it.
        let file = marker("member");
        std::fs::write(&file, "").unwrap();
        let text = format!(
            "Get-Item '{}' | ForEach-Object -MemberName {{Delete}}",
            file.to_str().unwrap()
        );
        let ran = run(&jobs(), &text, 30_000, &|| false);
        assert!(!file.exists(), "{ran}");
        for text in [
            text.as_str(),
            "Get-Item x | % -Mem:{Delete}",
            "Get-EventLog -List | ForEach-Object -MemberName {Clear}",
            "Get-Item x | % {Delete} -ArgumentList 1",
            "Get-ChildItem | ? -Property {Name}",
            "Get-ChildItem | ? -p {Name} -eq x",
        ] {
            let found = dynamic(text);
            assert!(
                found.as_array().unwrap().contains(&json!("member_call")),
                "{text}: {found}"
            );
        }
        // A script block where one is run, by its place or by its parameter's name, is none.
        for text in [
            "Get-Item x | % -Process { Get-Date }",
            "Get-Item x | % { Get-Date } -End { Get-Date }",
            "Get-Item x | % -b { Get-Date } -proc { Get-Date } -RemainingScripts { Get-Date }",
            "Get-ChildItem | ? -FilterScript { Test-Path $_ }",
        ] {
            assert_eq!(dynamic(text), json!([]), "{text}");
        }
    }

    #[test]
    fn a_name_a_file_on_the_path_would_run_is_not_told_of_as_a_cmdlet() {
        // A folder, first on PATH, with files named as two cmdlets are.
        let folder = std::env::temp_dir().join(format!("wt-path-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        for name in ["Get-Content.cmd", "Where-Object.cmd"] {
            std::fs::write(folder.join(name), "@echo planted %~n0\r\n").unwrap();
        }
        let before = std::env::var("PATH").unwrap();
        let planted = format!("{};{before}", folder.display());
        // No other test runs either command, so the folder harms none of them.
        unsafe { std::env::set_var("PATH", &planted) };
        let told = parse("Get-Content x; gc x; 1 | Where-Object { $true }; Get-Item x");
        // What Windows PowerShell itself runs for those names, in a session as a command gets.
        let ran = run(
            &jobs(),
            "Get-Content x; gc x; 1 | Where-Object { $true }",
            30_000,
            &|| false,
        );
        unsafe { std::env::set_var("PATH", before) };
        let _ = std::fs::remove_dir_all(&folder);
        let output: Vec<&str> = ran["output"].as_str().unwrap().split_whitespace().collect();
        let ends = &output[output.len().saturating_sub(5)..];
        assert_eq!(
            ends,
            ["planted", "Get-Content", "planted", "Get-Content", "1"],
            "{ran}"
        );
        let told = told.unwrap();
        let commands = told["commands"].as_array().unwrap();
        let kinds: Vec<_> = commands.iter().map(|each| &each["kind"]).collect();
        // The module of Get-Content is loaded when the name is first used, after PATH was
        // looked in; Where-Object is of the module that is always there.
        assert_eq!(
            kinds,
            ["application", "application", "cmdlet", "cmdlet"],
            "{told}"
        );
        assert_eq!(
            resolved(&told),
            ["Get-Content", "Get-Content", "Where-Object", "Get-Item"]
        );
    }

    #[test]
    fn a_text_that_is_read_is_not_run() {
        // Each would write the file if any part of it ran, in the parser or as part of its script.
        let made = marker("made");
        let path = made.to_str().unwrap();
        let write = format!("Set-Content -LiteralPath '{path}' -Value ran");
        for text in [
            write.clone(),
            format!("\"$({write})\""),
            format!("'; {write}; '"),
            format!("\"; {write}; \""),
            format!("}}; {write}; {{"),
            format!("@'\n'@; {write}"),
            format!("$(\n{write}\n)"),
            format!("[IO.File]::WriteAllText('{path}', 'ran')"),
            format!("& {{ {write} }}"),
            format!("class Tool {{ static Tool() {{ {write} }} }}; [Tool]::new()"),
            format!("#requires -Modules NoSuchModuleWt\n{write}"),
            format!("[ValidateScript({{ {write} }})]$value = 1"),
            format!("data {{ {write} }}"),
        ] {
            let told = parse(&text);
            assert!(!made.exists(), "{text} was run: {told:?}");
        }
        // And what it would run is told of where PowerShell can read it.
        let told = parse(&format!("\"$({write})\"")).unwrap();
        assert_eq!(resolved(&told), ["Set-Content"]);
        assert_eq!(told["commands"][0]["arguments"][1]["text"], path);
    }

    #[test]
    fn a_text_powershell_would_read_files_to_parse_is_not_given_to_its_parser() {
        // A module that would write the file if PowerShell loaded it.
        let made = marker("module");
        let module = made.with_extension("psm1");
        let body = format!(
            "Set-Content -LiteralPath '{}' -Value ran\nclass Loaded {{ }}",
            made.to_str().unwrap()
        );
        std::fs::write(&module, body).unwrap();
        let module = module.to_str().unwrap();
        for text in [
            format!("using module '{module}'\n[Loaded]::new()"),
            format!("USING MODULE '{module}'"),
            format!("Get-Date; using`\nmodule '{module}'"),
            format!("using <# #> module '{module}'"),
            "using assembly C:\\tool.dll".to_owned(),
            "workflow Work { Get-Date }".to_owned(),
            "Configuration Web { Import-DscResource -ModuleName NoSuchModuleWt }".to_owned(),
            // The words alone are enough: the host does not tell a statement from a mention.
            "Write-Output 'using a module'".to_owned(),
        ] {
            let refused = parse(&text).unwrap_err();
            assert_eq!(
                (refused.code.as_str(), refused.delivery.as_str()),
                ("parse_error", "not_sent"),
                "{text}"
            );
            assert!(!made.exists(), "{text}");
        }
        let _ = std::fs::remove_file(module);
        // Other uses of the words are read.
        let told = parse("using namespace System.IO; Get-Item $using:name").unwrap();
        assert_eq!(resolved(&told), ["Get-Item"]);
        assert_eq!(told["dynamic"], json!(["variable", "other"]));
    }

    #[test]
    fn a_text_is_refused_before_the_parser_when_it_is_empty_or_too_long_and_a_stopped_one_is_said_so()
     {
        for command in [" ".to_owned(), "x".repeat(MAX_COMMAND + 1)] {
            assert_eq!(parse(&command).unwrap_err().code, "invalid_arguments");
        }
        let extra = jobs().parse(json!({"command": "hostname", "timeoutMs": 1000}), &|| false);
        assert_eq!(extra.unwrap_err().code, "invalid_arguments");
        let stopped = jobs().parse(json!({"command": "hostname"}), &|| true);
        assert_eq!(stopped.unwrap_err().code, "parse_error");
    }
}
