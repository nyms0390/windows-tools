use super::*;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::sync::mpsc;
use std::thread;

#[derive(Default)]
struct Fake {
    runs: AtomicUsize,
    stopped: AtomicBool,
    interactive: AtomicBool,
}
impl Execution for Arc<Fake> {
    fn run(&self, _: Value, stop: &dyn Fn() -> bool) -> RpcResult {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.stopped.store(stop(), Ordering::SeqCst);
        Ok(json!({"exitCode":0}))
    }
    fn parse(&self, _: Value, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(json!({"commands": []}))
    }
}
impl Session for Arc<Fake> {
    fn describe(&self, target: &Target, human: bool) -> Value {
        json!({"target": target, "controlOwner": if human { "human" } else { "agent" },
               "interactiveDesktop": self.interactive.load(Ordering::SeqCst)})
    }
}
impl Screen for Arc<Fake> {
    fn windows(&self) -> RpcResult {
        Ok(json!({"windows": []}))
    }
    fn elements(&self, stop: &dyn Fn() -> bool) -> RpcResult {
        self.stopped.store(stop(), Ordering::SeqCst);
        Ok(json!({"elements": []}))
    }
    fn at(&self, args: Value, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(json!({"element": null, "asked": args}))
    }
    fn selection(&self, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(json!({"items": []}))
    }
}
impl Disks for Arc<Fake> {
    /// All but a folder that stands for one on another computer.
    fn keeps_times(&self, folder: &Path) -> bool {
        !folder.to_string_lossy().contains("another-computer")
    }
}

fn setup() -> (Toolset, Arc<Fake>) {
    let fake = Arc::new(Fake::default());
    fake.interactive.store(true, Ordering::SeqCst);
    let base = Target {
        host_instance: "a".into(),
        control_epoch: 0,
    };
    let lease = Lease::new(Duration::from_secs(5));
    let tools = Toolset::new(
        base,
        lease,
        Box::new(fake.clone()),
        Box::new(fake.clone()),
        Box::new(fake.clone()),
        Arc::new(fake.clone()),
    );
    (tools, fake)
}
fn run(d: &Toolset, target: &Target) -> RpcResult {
    d.run(
        json!({"command":"hostname"}),
        Some(target.clone()),
        &AtomicBool::new(false),
    )
}
fn code(result: RpcResult) -> String {
    result.unwrap_err().code
}

#[test]
fn a_host_starts_with_a_human_and_runs_nothing_until_resumed() {
    let (d, f) = setup();
    let described = d.describe();
    assert_eq!(described["controlOwner"], "human");
    assert_eq!(code(run(&d, &d.target())), "human_control");
    assert!(d.control(Control::Resume, &d.target()).is_ok());
    assert_eq!(run(&d, &d.target()).unwrap()["exitCode"], 0);
    // A call that names no target is made for the current one.
    assert!(d.run(json!({}), None, &AtomicBool::new(false)).is_ok());
    assert_eq!(f.runs.load(Ordering::SeqCst), 2);
}
#[test]
fn the_screen_is_read_only_under_the_lease() {
    let (d, _) = setup();
    let here = AtomicBool::new(false);
    let human = d.target();
    assert_eq!(
        code(d.read_windows(Some(human.clone()), &here)),
        "human_control"
    );
    assert_eq!(
        code(d.read_elements(Some(human.clone()), &here)),
        "human_control"
    );
    d.control(Control::Resume, &human).unwrap();
    assert_eq!(
        d.read_windows(Some(d.target()), &here).unwrap()["windows"],
        json!([])
    );
    assert_eq!(
        d.read_elements(Some(d.target()), &here).unwrap()["elements"],
        json!([])
    );
    assert_eq!(
        code(d.read_windows(Some(human.clone()), &here)),
        "stale_session"
    );
    assert_eq!(code(d.read_elements(Some(human), &here)), "stale_session");
}
#[test]
fn what_a_step_would_touch_is_told_only_under_the_lease() {
    let (d, f) = setup();
    let here = AtomicBool::new(false);
    let human = d.target();
    let point = json!({"x": 3, "y": 4});
    let command = json!({"command": "del *.txt"});
    // Each call, and a part of what it tells.
    let ask = |call: usize, target: Option<Target>| match call {
        0 => (d.read_at(point.clone(), target, &here), "element"),
        1 => (d.read_selection(target, &here), "items"),
        2 => (d.parse(command.clone(), target, &here), "commands"),
        _ => (d.list_files(json!({"paths": []}), target, &here), "items"),
    };
    for call in 0..4 {
        assert_eq!(code(ask(call, Some(human.clone())).0), "human_control");
    }
    d.control(Control::Resume, &human).unwrap();
    for call in 0..4 {
        let (answer, told) = ask(call, Some(d.target()));
        assert!(answer.unwrap().get(told).is_some(), "{told}");
        assert!(ask(call, None).0.is_ok());
        assert_eq!(code(ask(call, Some(human.clone())).0), "stale_session");
    }
    assert_eq!(
        d.read_at(point.clone(), None, &here).unwrap()["asked"],
        point
    );
    // Asking runs nothing.
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    let all = d.describe()["capabilities"].clone();
    for method in ["screen.at", "screen.selection", "exec.parse", "file.list"] {
        assert!(all.as_array().unwrap().contains(&json!(method)), "{method}");
    }
}
#[test]
fn a_caller_that_left_is_refused_before_delivery_and_stopped_after() {
    let (d, f) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let left = AtomicBool::new(true);
    let refused = d.run(json!({}), Some(d.target()), &left);
    assert_eq!(code(refused), "request_cancelled");
    assert_eq!(f.runs.load(Ordering::SeqCst), 0);
    assert!(run(&d, &d.target()).is_ok());
    assert!(!f.stopped.load(Ordering::SeqCst));
    // The lease stays.
    assert!(d.control(Control::Heartbeat, &d.target()).is_ok());
}
#[test]
fn a_call_for_another_epoch_is_refused() {
    let (d, _) = setup();
    let before = d.target();
    d.control(Control::Resume, &before).unwrap();
    assert_eq!(code(run(&d, &before)), "stale_session");
    let held = d.target();
    assert!(d.control(Control::Heartbeat, &held).is_ok());
    assert!(d.control(Control::Takeover, &held).is_ok());
    assert!(d.lease.human() && !d.lease.owns(held.control_epoch));
    assert_eq!(code(d.control(Control::Heartbeat, &held)), "stale_session");
    assert_eq!(
        d.lease.last_revocation().unwrap().reason,
        Revocation::Takeover
    );
}
#[test]
fn resuming_a_held_lease_keeps_it() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let target = d.target();
    // A second connector of the same controller joins the lease instead of taking it.
    let again = d.control(Control::Resume, &target).unwrap();
    assert_eq!(again["target"], json!(target));
    assert_eq!(d.target(), target);
}
#[test]
fn a_lease_ends_without_heartbeats_and_what_runs_is_told_to_stop() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let held = d.target();
    drop(d.lease.at(Instant::now() + Duration::from_secs(4)));
    assert!(d.lease.owns(held.control_epoch));
    drop(d.lease.at(Instant::now() + Duration::from_secs(6)));
    assert!(d.lease.human() && !d.lease.owns(held.control_epoch));
    assert_eq!(
        d.lease.last_revocation().unwrap().reason,
        Revocation::Expired
    );
    assert_eq!(code(run(&d, &held)), "stale_session");
    // Nothing to revoke: a human already has it.
    let human = d.target();
    d.lease.revoke(Revocation::Takeover);
    assert_eq!(d.target(), human);
}
#[test]
fn a_locked_or_disconnected_session_is_resumed_and_says_so() {
    let (d, f) = setup();
    f.interactive.store(false, Ordering::SeqCst);
    let resumed = d.control(Control::Resume, &d.target()).unwrap();
    // Who controls the session is the lease's business; whether its desktop shows is a fact for the controller.
    assert_eq!(resumed["controlOwner"], "agent");
    assert_eq!(resumed["interactiveDesktop"], false);
    assert_eq!(run(&d, &d.target()).unwrap()["exitCode"], 0);
}
/// Holds the first command until told, so a second one queues behind it.
struct Held(Mutex<mpsc::Receiver<()>>, AtomicUsize);
impl Execution for Arc<Held> {
    fn run(&self, _: Value, _: &dyn Fn() -> bool) -> RpcResult {
        if self.1.fetch_add(1, Ordering::SeqCst) == 0 {
            self.0.lock().unwrap().recv().unwrap();
        }
        Ok(json!({}))
    }
    fn parse(&self, _: Value, _: &dyn Fn() -> bool) -> RpcResult {
        Ok(json!({}))
    }
}
#[test]
fn a_queued_call_without_a_target_runs_only_in_the_epoch_it_arrived_in() {
    let (old, fake) = setup();
    let (release, wait) = mpsc::channel();
    let held = Arc::new(Held(Mutex::new(wait), AtomicUsize::new(0)));
    let d = Toolset::new(
        old.target(),
        Lease::new(Duration::from_secs(5)),
        Box::new(held.clone()),
        Box::new(fake.clone()),
        Box::new(fake.clone()),
        Arc::new(fake),
    );
    d.control(Control::Resume, &d.target()).unwrap();
    let never = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| d.run(json!({}), None, &never));
        while d.describe()["desktopBusy"] != true {
            thread::yield_now();
        }
        let queued = scope.spawn(|| d.run(json!({}), None, &never));
        thread::sleep(Duration::from_millis(50));
        // The session changes hands and is resumed while the second call waits.
        d.control(Control::Takeover, &d.target()).unwrap();
        d.control(Control::Resume, &d.target()).unwrap();
        release.send(()).unwrap();
        assert_eq!(code(queued.join().unwrap()), "stale_session");
    });
    assert_eq!(held.1.load(Ordering::SeqCst), 1);
}
#[test]
fn an_action_that_panicked_does_not_stop_the_next() {
    let (d, f) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let left = AtomicBool::new(false);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        d.gated(None, &left, |_| panic!("an action failed"))
    }));
    assert!(panicked.is_err());
    assert_eq!(d.describe()["desktopBusy"], false);
    assert_eq!(run(&d, &d.target()).unwrap()["exitCode"], 0);
    assert_eq!(f.runs.load(Ordering::SeqCst), 1);
}

fn scratch(name: &str) -> std::path::PathBuf {
    let folder = std::env::temp_dir().join(format!("windows-tools-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    folder
}

#[test]
fn a_file_is_written_and_read_in_pieces_only_under_the_lease() {
    let (d, _) = setup();
    let path = scratch("pieces").join("made").join("report.bin");
    let name = path.to_str().unwrap();
    let left = AtomicBool::new(false);
    let write = |data: &str, append: bool| {
        d.write_file(
            json!({"path": name, "data": data, "append": append}),
            None,
            &left,
        )
    };
    assert_eq!(code(write("aGVsbG8=", false)), "human_control");
    assert!(!path.exists());
    assert!(d.control(Control::Resume, &d.target()).is_ok());

    // Folders that are missing are made; a second piece is added to the end.
    assert_eq!(write("aGVsbG8=", false).unwrap()["size"], 5);
    assert_eq!(write("IHdvcmxk", true).unwrap()["size"], 11);
    assert_eq!(std::fs::read(&path).unwrap(), b"hello world");

    let read = |offset: u64, length: u64| {
        d.read_file(
            json!({"path": name, "offset": offset, "length": length}),
            None,
            &left,
        )
    };
    let first = read(0, 5).unwrap();
    assert_eq!(
        first,
        json!({"size": 11, "offset": 0, "bytes": 5, "data": "aGVsbG8="})
    );
    assert_eq!(read(5, 100).unwrap()["data"], "IHdvcmxk");
    assert_eq!(read(11, 100).unwrap()["bytes"], 0);
    // Without a length a call reads as much as one call may.
    let whole = d.read_file(json!({"path": name}), None, &left).unwrap();
    assert_eq!(whole["bytes"], 11);

    // Writing anew replaces what was there.
    assert_eq!(write("", false).unwrap()["size"], 0);
    let _ = std::fs::remove_dir_all(scratch("pieces"));
}

#[test]
fn a_file_call_that_cannot_be_made_says_why_and_writes_nothing() {
    let (d, _) = setup();
    assert!(d.control(Control::Resume, &d.target()).is_ok());
    let folder = scratch("refused");
    std::fs::create_dir_all(&folder).unwrap();
    let left = AtomicBool::new(false);
    let inside = |name: &str| folder.join(name).to_str().unwrap().to_owned();
    let read = |args: Value| d.read_file(args, None, &left);
    let write = |args: Value| d.write_file(args, None, &left);

    assert_eq!(
        code(read(json!({"path": "report.bin"}))),
        "invalid_arguments"
    );
    assert_eq!(
        code(read(json!({"path": inside("gone.bin")}))),
        "file_error"
    );
    assert_eq!(
        code(read(json!({"path": folder.to_str().unwrap()}))),
        "file_error"
    );
    let long = files::MAX_PIECE + 1;
    assert_eq!(
        code(read(json!({"path": inside("gone.bin"), "length": long}))),
        "invalid_arguments"
    );
    assert_eq!(
        code(write(
            json!({"path": inside("a.bin"), "data": "not base64!"})
        )),
        "invalid_arguments"
    );
    assert_eq!(
        code(write(json!({"path": "a.bin", "data": ""}))),
        "invalid_arguments"
    );
    // Adding to a file that is not there makes none.
    let added = write(json!({"path": inside("a.bin"), "data": "aGVsbG8=", "append": true}));
    assert_eq!(added.unwrap_err().delivery, "not_sent");
    assert!(std::fs::read_dir(&folder).unwrap().next().is_none());
    let _ = std::fs::remove_dir_all(&folder);
}

/// A folder of the test's own with `a.txt` (12 bytes), `b.log`, `r[1].txt` and `sub/c.txt`.
fn tree(name: &str) -> std::path::PathBuf {
    let folder = scratch(name);
    std::fs::create_dir_all(folder.join("sub")).unwrap();
    std::fs::write(folder.join("a.txt"), "twelve bytes").unwrap();
    std::fs::write(folder.join("b.log"), "").unwrap();
    std::fs::write(folder.join("r[1].txt"), "").unwrap();
    std::fs::write(folder.join("sub").join("c.txt"), "c").unwrap();
    folder
}
/// The listing, and the paths of its items below `folder`, with `/` between their parts.
fn list(d: &Toolset, folder: &Path, args: Value) -> (Value, Vec<String>) {
    let listed = d.list_files(args, None, &AtomicBool::new(false)).unwrap();
    let names = listed["items"].as_array().unwrap().iter().map(|item| {
        let path = Path::new(item["path"].as_str().unwrap());
        let below = path.strip_prefix(folder).unwrap().components();
        let parts: Vec<_> = below
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect();
        parts.join("/")
    });
    let names = names.collect();
    (listed, names)
}

#[test]
fn the_files_paths_name_are_listed_with_their_sizes_and_ages() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = tree("listed");
    let inside = |name: &str| folder.join(name).to_str().unwrap().to_owned();

    let (listed, names) = list(
        &d,
        &folder,
        json!({"paths": [inside("*.TXT"), inside("none.txt"), inside("sub")]}),
    );
    assert_eq!(names, ["a.txt", "r[1].txt", "sub"]);
    let first = &listed["items"][0];
    assert_eq!(
        (&first["folder"], &first["size"], &first["link"]),
        (&json!(false), &json!(12), &json!(false))
    );
    // Made and written within the last minute, by the clock of the computer that holds them.
    let written = first["writtenMsAgo"].as_u64().unwrap();
    assert!(written < 60_000, "{first}");
    if std::fs::metadata(folder.join("a.txt"))
        .unwrap()
        .created()
        .is_ok()
    {
        assert!(first["madeMsAgo"].as_u64().unwrap() < 60_000, "{first}");
        assert_eq!(listed["told"], true);
    }
    assert_eq!(listed["items"][2]["folder"], true);
    // Only a path without a pattern is said to name nothing.
    assert_eq!(listed["missing"], json!([inside("none.txt")]));
    assert_eq!(listed["cut"], Value::Null);
    let (none, names) = list(&d, &folder, json!({"paths": [inside("*.none")]}));
    assert!(names.is_empty());
    assert_eq!(none["missing"], json!([]));

    // A path relative to a folder, a pattern in the middle of one, and a file named twice.
    let from = folder.to_str().unwrap();
    let (_, names) = list(
        &d,
        &folder,
        json!({"paths": ["s?b/[a-c].txt", "*/c.txt", "./a.txt"], "from": from}),
    );
    assert_eq!(names, ["sub/c.txt", "a.txt"]);

    // All that is beneath a folder, each folder before what is in it.
    let (_, names) = list(&d, &folder, json!({"paths": [from], "deep": true}));
    assert_eq!(
        names,
        ["", "a.txt", "b.log", "r[1].txt", "sub", "sub/c.txt"]
    );
    let (cut, names) = list(
        &d,
        &folder,
        json!({"paths": [from], "deep": true, "most": 3}),
    );
    assert_eq!((names.len(), &cut["cut"]), (3, &json!("count")));

    // A name with a pattern's characters: written with a backtick before each, or as it is.
    let (_, names) = list(&d, &folder, json!({"paths": [inside("r`[1`].txt")]}));
    assert_eq!(names, ["r[1].txt"]);
    let (taken, names) = list(
        &d,
        &folder,
        json!({"paths": [inside("r[1].txt"), inside("*.txt")], "literal": true}),
    );
    assert_eq!(names, ["r[1].txt"]);
    assert_eq!(taken["missing"], json!([inside("*.txt")]));
    let (_, names) = list(&d, &folder, json!({"paths": [inside("r[1].txt")]}));
    assert!(names.is_empty());
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn an_age_that_cannot_be_trusted_is_said_so() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = tree("ages");
    let from = folder.to_str().unwrap();
    let told = |args: Value| list(&d, &folder, args).0;
    assert_eq!(
        told(json!({"paths": ["b.log"], "from": from}))["cut"],
        Value::Null
    );

    // A time later than the clock is no age.
    let ahead = std::time::SystemTime::now() + Duration::from_secs(3600);
    let file = std::fs::File::options()
        .write(true)
        .open(folder.join("b.log"));
    file.unwrap().set_modified(ahead).unwrap();
    let later = told(json!({"paths": ["b.log", "a.txt"], "from": from}));
    assert_eq!(
        (&later["told"], &later["items"][0]["writtenMsAgo"]),
        (&json!(false), &json!(0))
    );

    // A folder on a disk whose times tell nothing, as one on another computer.
    let far = folder.join("another-computer");
    std::fs::create_dir_all(&far).unwrap();
    std::fs::write(far.join("d.txt"), "").unwrap();
    let there = told(json!({"paths": ["another-computer/*"], "from": from}));
    assert_eq!(
        (&there["told"], there["items"].as_array().unwrap().len()),
        (&json!(false), 1)
    );

    // The caller stopped waiting.
    let stopped = files::list(
        json!({"paths": [from]}),
        Arc::new(Arc::new(Fake::default())),
        &|| true,
    );
    assert_eq!(stopped.unwrap()["cut"], "stopped");
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_link_is_listed_and_not_followed() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = tree("links");
    let link = folder.join("link");
    #[cfg(unix)]
    std::os::unix::fs::symlink(folder.join("sub"), &link).unwrap();
    // A junction: making one needs no right a test may lack.
    #[cfg(windows)]
    assert!(
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .args([&link, &folder.join("sub")])
            .output()
            .unwrap()
            .status
            .success()
    );
    let from = folder.to_str().unwrap();
    let (listed, names) = list(
        &d,
        &folder,
        json!({"paths": ["link", "sub"], "from": from, "deep": true}),
    );
    assert_eq!(names, ["link", "sub", "sub/c.txt"]);
    assert_eq!(
        (&listed["items"][0]["link"], &listed["items"][1]["link"]),
        (&json!(true), &json!(false))
    );
    #[cfg(windows)]
    assert!(std::fs::remove_dir(&link).is_ok());
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_path_the_host_would_read_in_another_way_than_powershell_is_refused() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = tree("refused-paths");
    let from = folder.to_str().unwrap();
    let refused = |args: Value| code(d.list_files(args, None, &AtomicBool::new(false)));
    for args in [
        json!({"paths": ["a.txt"]}),
        json!({"paths": ["a.txt"], "from": "relative"}),
        json!({"paths": ["~/a.txt"], "from": from}),
        json!({"paths": ["[a.txt"], "from": from}),
        json!({"paths": [""], "from": from}),
        json!({"paths": ["a.txt"], "from": from, "most": 0}),
        json!({"paths": ["a.txt"], "from": from, "most": files::MAX_LISTED + 1}),
        json!({"paths": "a.txt", "from": from}),
        json!({"paths": ["a.txt"], "from": from, "follow": true}),
    ] {
        assert_eq!(refused(args.clone()), "invalid_arguments", "{args}");
    }
    // Another computer is not asked, and no drive of PowerShell's own is taken for a folder.
    #[cfg(windows)]
    for path in [
        r"\\server.example.test\share\a.txt",
        r"\\?\UNC\server.example.test\share\a.txt",
        r"\\.\pipe\a",
        r"HKCU:\Software",
        r"C:a.txt",
        r"\a.txt",
        "a.txt:stream",
    ] {
        assert_eq!(
            refused(json!({"paths": [path], "from": from})),
            "invalid_arguments",
            "{path}"
        );
    }
    #[cfg(windows)]
    assert_eq!(
        refused(json!({"paths": ["a.txt"], "from": r"\\server.example.test\share"})),
        "invalid_arguments"
    );
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_path_powershell_would_resolve_in_another_way_is_refused_and_not_listed_wrongly() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = tree("unlike");
    std::fs::write(folder.join("ab.txt"), "").unwrap();
    let from = folder.to_str().unwrap();
    let refused = |path: &str| {
        let args = json!({"paths": [path], "from": from});
        code(d.list_files(args, None, &AtomicBool::new(false)))
    };
    // PowerShell takes `..` away with the part before it, by their letters, before it looks for
    // the names a pattern finds: each of these is a.txt to it, whatever the pattern finds.
    for path in [
        "none*/../a.txt",
        "*/../a.txt",
        "s?b/../a.txt",
        "sub/*/../../a.txt",
        "[r-t]ub/..",
    ] {
        assert_eq!(refused(path), "invalid_arguments", "{path}");
    }
    // It keeps a backtick before a letter, and reads two of them in more than one way.
    for path in ["a`b.txt", "a``b*.txt", "*`b.txt", "[`a]b.txt", "ab.txt`"] {
        assert_eq!(refused(path), "invalid_arguments", "{path}");
    }
    // Before any pattern `..` is taken away by the letters, as PowerShell and Windows do.
    let (told, names) = list(
        &d,
        &folder,
        json!({"paths": ["sub/../a.txt", "sub/../none/../*.log", "./sub/./c.txt"], "from": from}),
    );
    assert_eq!(names, ["a.txt", "b.log", "sub/c.txt"]);
    assert_eq!(told["missing"], json!([]));
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_pattern_finds_the_names_powershell_finds() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = scratch("patterns");
    std::fs::create_dir_all(&folder).unwrap();
    for name in [
        "x_y.txt",
        "B.dat",
        "_u.dat",
        "\u{1F600}.txt",
        "\u{e9}.txt",
        "INFO.md",
    ] {
        std::fs::write(folder.join(name), "").unwrap();
    }
    let from = folder.to_str().unwrap();
    let found = |pattern: &str| list(&d, &folder, json!({"paths": [pattern], "from": from})).1;
    // A range is taken as written, and a name's letter fits it in either case.
    assert_eq!(found("x[A-z]y.txt"), ["x_y.txt"]);
    assert_eq!(found("[A-_].dat"), ["B.dat"]);
    assert_eq!(found("[Z-a]u.dat"), ["_u.dat"]);
    assert_eq!(found("[a-c].DAT"), ["B.dat"]);
    // `?` is one unit of UTF-16, of which a character outside the first plane has two.
    assert_eq!(found("??.txt"), ["\u{1F600}.txt"]);
    assert_eq!(found("?.txt"), ["\u{e9}.txt"]);
    // The four letters i of Turkish are one letter: a session in that language finds this name.
    assert_eq!(found("\u{131}nfo.*"), ["INFO.md"]);
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_folder_that_was_not_read_to_its_end_is_said_to_be_cut() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = scratch("ends");
    let many = folder.join("many");
    std::fs::create_dir_all(&many).unwrap();
    for number in 0..1500 {
        std::fs::write(many.join(format!("a{number:04}.txt")), "").unwrap();
    }
    for number in 0..10 {
        std::fs::write(many.join(format!("zzz{number}.txt")), "").unwrap();
    }
    let from = folder.to_str().unwrap();
    let last = |names: &[String]| names.iter().filter(|name| name.contains("zzz")).count();
    // What an earlier path listed takes no room from what a later one finds in the same folder.
    let (told, names) = list(
        &d,
        &folder,
        json!({"paths": ["many/a*", "many"], "from": from, "deep": true}),
    );
    assert_eq!(
        (last(&names), names.len(), &told["cut"]),
        (10, 1511, &Value::Null)
    );
    // With no room for all of a folder it is said, whichever of its names were read.
    let (told, names) = list(
        &d,
        &folder,
        json!({"paths": ["many/a*", "many"], "from": from, "deep": true, "most": 1505}),
    );
    assert_eq!((names.len(), &told["cut"]), (1505, &json!("count")));
    let _ = std::fs::remove_dir_all(&folder);
}

/// A folder with more names than the host once read of one: the files a pattern finds are all
/// found, wherever in the folder they are read. Making it takes long on Windows.
#[cfg(not(windows))]
#[test]
fn a_pattern_finds_its_files_in_a_folder_of_any_size() {
    let folder = scratch("large");
    std::fs::create_dir_all(&folder).unwrap();
    // Half of them made before the others and half after, for a disk that lists in either order.
    let made = |name: String| drop(std::fs::File::create(folder.join(name)).unwrap());
    (0..50).for_each(|number| made(format!("victim{number:03}.tmp")));
    (0..200_100).for_each(|number| made(format!("f{number:06}.dat")));
    (50..100).for_each(|number| made(format!("victim{number:03}.tmp")));
    // Not through a lease, which making so many files would outlast.
    let told = files::list(
        json!({"paths": ["victim*.tmp"], "from": folder.to_str().unwrap()}),
        Arc::new(Arc::new(Fake::default())),
        &|| false,
    )
    .unwrap();
    assert_eq!(
        (told["items"].as_array().unwrap().len(), &told["cut"]),
        (100, &Value::Null)
    );
    let _ = std::fs::remove_dir_all(&folder);
}

/// What Windows PowerShell finds for each path, with `Get-Item -Force -Path`: the full paths.
#[cfg(windows)]
fn powershell_finds(folder: &Path, paths: &[String]) -> Vec<Vec<String>> {
    // Beside the folder, not in it, where a pattern would find them.
    let asked = folder.with_extension("asked");
    let answered = folder.with_extension("answered");
    // UTF-16 with its mark, which Windows PowerShell reads as it is.
    let mut text = vec![0xFEFFu16];
    for path in paths {
        text.extend(format!("{path}\r\n").encode_utf16());
    }
    let bytes: Vec<u8> = text.iter().flat_map(|unit| unit.to_le_bytes()).collect();
    std::fs::write(&asked, bytes).unwrap();
    let script = "$ErrorActionPreference = 'SilentlyContinue'; \
        $out = New-Object Collections.Generic.List[string]; \
        foreach ($line in [IO.File]::ReadAllLines($env:WT_ASKED)) { \
        $found = @(Get-Item -Force -Path $line | ForEach-Object { $_.FullName }); \
        $out.Add([string]::Join('|', [string[]]$found)) }; \
        [IO.File]::WriteAllLines($env:WT_ANSWERED, $out)";
    let ran = std::process::Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            script,
        ])
        .env("WT_ASKED", &asked)
        .env("WT_ANSWERED", &answered)
        .output()
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    let found = std::fs::read_to_string(&answered).unwrap();
    let _ = (
        std::fs::remove_file(&asked),
        std::fs::remove_file(&answered),
    );
    let found: Vec<Vec<String>> = found
        .lines()
        .map(|line| below(folder, line.split('|')))
        .collect();
    assert_eq!(found.len(), paths.len());
    found
}

/// The paths as they are below the folder, in small letters and in order. The folder's own path
/// is written in more than one way: Windows has a short name for a long one.
#[cfg(windows)]
fn below<'a>(folder: &Path, paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mark = format!("{}\\", folder.file_name().unwrap().to_str().unwrap()).to_lowercase();
    let mut below: Vec<String> = paths
        .filter(|path| !path.is_empty())
        .map(|path| {
            let path = path.to_lowercase();
            match path.rsplit_once(&mark) {
                Some((_, below)) => below.to_owned(),
                None => path,
            }
        })
        .collect();
    below.sort();
    below
}

/// The paths the host reads name the files Windows PowerShell finds for them, and the ones it
/// refuses are ones PowerShell reads in a way of its own.
#[cfg(windows)]
#[test]
fn the_files_listed_are_the_ones_powershell_finds() {
    let (d, _) = setup();
    d.control(Control::Resume, &d.target()).unwrap();
    let folder = tree("as-powershell");
    for name in [
        "r1.txt",
        "x_y.txt",
        "B.dat",
        "_u.dat",
        "\u{1F600}.txt",
        "\u{e9}.txt",
        "ab.txt",
        "a`b.txt",
        "abc.txt",
        "a`bc.txt",
    ] {
        std::fs::write(folder.join(name), "").unwrap();
    }
    let inside = |path: &str| format!("{}\\{path}", folder.display());
    let read: Vec<String> = [
        "*.txt",
        "*.TXT",
        "A.TXT",
        "a?.txt",
        "a*",
        "x[A-z]y.txt",
        "[A-_].dat",
        "[Z-a]u.dat",
        "[a-c].DAT",
        "??.txt",
        "?.txt",
        "r`[1`].txt",
        "r[1].txt",
        "r[[]1].txt",
        "*[1]*",
        "[abr]*",
        "sub",
        "sub\\*",
        "*\\c.txt",
        "s?b\\[a-c].txt",
        "sub\\..\\a.txt",
        "sub\\..\\*.log",
        "none\\..\\a.txt",
        ".\\sub\\.\\c.txt",
        "s*\\.\\c.txt",
        "none.txt",
        "none*",
        "sub/c.txt",
    ]
    .into_iter()
    .map(inside)
    .collect();
    let theirs = powershell_finds(&folder, &read);
    let mut unlike = Vec::new();
    for (path, theirs) in read.iter().zip(theirs) {
        let listed = d.list_files(json!({"paths": [path]}), None, &AtomicBool::new(false));
        let ours = match &listed {
            Ok(listed) => {
                assert_eq!(listed["cut"], Value::Null, "{path}");
                let items = listed["items"].as_array().unwrap().iter();
                below(&folder, items.map(|item| item["path"].as_str().unwrap()))
            }
            Err(error) => vec![format!("refused: {}", error.message)],
        };
        if ours != theirs {
            unlike.push(format!("{path}: the host {ours:?}, PowerShell {theirs:?}"));
        }
    }
    assert!(unlike.is_empty(), "{unlike:#?}");
    // Refused: PowerShell finds a.txt through the first two whatever the pattern finds, and
    // reads a backtick before a letter in a way of its own.
    let refused: Vec<String> = [
        "none*\\..\\a.txt",
        "s*\\..\\a.txt",
        "a`b.txt",
        "a``b*.txt",
        "a`b*.txt",
        "[c-a].txt",
        "r[[]1[]].txt",
    ]
    .into_iter()
    .map(inside)
    .collect();
    let theirs = powershell_finds(&folder, &refused);
    assert_eq!(
        (&theirs[0], &theirs[1]),
        (&vec!["a.txt".to_owned()], &vec!["a.txt".to_owned()])
    );
    assert_eq!(theirs[2], ["a`b.txt"]);
    for path in &refused {
        let listed = d.list_files(json!({"paths": [path]}), None, &AtomicBool::new(false));
        assert_eq!(code(listed), "invalid_arguments", "{path}");
    }
    let verbatim = format!("\\\\?\\{}\\a.txt", folder.display());
    let listed = d.list_files(json!({"paths": [verbatim]}), None, &AtomicBool::new(false));
    assert_eq!(code(listed), "invalid_arguments");
    let _ = std::fs::remove_dir_all(&folder);
}
