//! What is on the session's screen, as Windows itself tells it: the windows and which of them has
//! the keyboard here, the elements inside them in `elements`. Reading changes nothing.
mod elements;
mod point;

use crate::jobs::{Jobs, Unanswered};
use point::{Asked, Question, Told};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::HashMap, io, mem::size_of, path::Path, time::Duration};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HWND, LPARAM, POINT, RECT},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    },
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};
use windows_sys::core::BOOL;
use windows_tools_core::{RpcError, RpcResult, Screen, invalid};

/// How long the one element at a point, or with the keyboard, is waited for: it is asked for
/// before each click and key.
const AT_TIME: Duration = Duration::from_millis(1000);
/// How long the names of what is selected are waited for.
const SELECTION_TIME: Duration = Duration::from_millis(3000);
/// Says what is selected in the File Explorer window whose number is in `WT_WINDOW`, or with
/// `WT_DESKTOP` on the desktop, as the shell tells it and as JSON.
const SELECTION: &str = concat!(
    include_str!("scripts/json.ps1"),
    "\n",
    include_str!("scripts/selection.ps1")
);

#[derive(Default)]
pub struct WindowsScreen {
    elements: elements::Reader,
    asker: point::Asker,
    /// Runs the script that asks the shell.
    scripts: Jobs,
}

/// `screen.at`: a point of the screen, or neither number for the element that has the keyboard.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Point {
    x: Option<i32>,
    y: Option<i32>,
}
impl Screen for WindowsScreen {
    fn windows(&self) -> RpcResult {
        let _pixels = Pixels::new();
        windows()
            .map(|seen| json!(seen))
            .map_err(|error| RpcError::unsent("screen_error", &error.to_string()))
    }
    fn elements(&self, stop: &dyn Fn() -> bool) -> RpcResult {
        let windows = {
            let _pixels = Pixels::new();
            front_windows().map_err(failed)?
        };
        self.elements.read(&windows, stop)
    }
    fn at(&self, args: Value, stop: &dyn Fn() -> bool) -> RpcResult {
        let point: Point =
            serde_json::from_value(args).map_err(|_| invalid("Invalid point schema."))?;
        let point = match (point.x, point.y) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => return Err(invalid("Give both x and y, or neither.")),
        };
        let asked = self.asker.ask(Question::At(point), AT_TIME, stop)?;
        let _pixels = Pixels::new();
        let (told, cut) = match asked {
            Asked::Told(Told::At {
                element,
                inside,
                window,
                unanswered,
            }) => (
                Some((element, inside, window)),
                unanswered.then_some("unanswered"),
            ),
            Asked::Told(_) | Asked::Unanswered => (None, Some("unanswered")),
            Asked::Stopped => (None, Some("stopped")),
        };
        let (element, inside, window) = told.unwrap_or_default();
        // The window Windows itself has a click at the point land in, or without a point a key:
        // known without any program's answer, and not always the window the element says it is in.
        let lands = id(match point {
            Some((x, y)) => unsafe { WindowFromPoint(POINT { x, y }) },
            None => unsafe { GetForegroundWindow() },
        });
        Ok(json!({
            "screen": size(),
            "element": element,
            "inside": inside,
            "window": window.or(lands).map(|window| shown(window as HWND)),
            "lands": lands.map(|window| shown(window as HWND)),
            "cut": cut,
        }))
    }
    fn selection(&self, stop: &dyn Fn() -> bool) -> RpcResult {
        let _pixels = Pixels::new();
        let front = unsafe { GetForegroundWindow() };
        if front.is_null() {
            return Err(failed("No window is in front."));
        }
        let told = |items: Value, files: bool, cut: Option<&str>| {
            Ok(json!({"window": shown(front), "items": items, "files": files, "cut": cut}))
        };
        // Files, when the keyboard is in a view of them that the shell can be asked about.
        if let Some(desktop) = file_view(front) {
            let given = HashMap::from([
                ("WT_WINDOW".to_owned(), (front as usize).to_string()),
                ("WT_DESKTOP".to_owned(), u8::from(desktop).to_string()),
            ]);
            match self.scripts.ask(SELECTION, given, stop) {
                Ok(answer) => {
                    if let Some((items, more)) = shell_items(&answer) {
                        let files = items.iter().all(|item| item["path"].is_string());
                        return told(json!(items), files, more.then_some("count"));
                    }
                }
                Err(Unanswered::Stopped) => return told(json!([]), false, Some("stopped")),
                Err(Unanswered::Time) => return told(json!([]), false, Some("time")),
                Err(Unanswered::Failed(_)) => {}
            }
        }
        // Else what the program itself says is selected, by name.
        let (names, cut) = match self.asker.ask(Question::Selection, SELECTION_TIME, stop)? {
            Asked::Told(Told::Selection {
                names,
                more,
                unanswered,
            }) => {
                let cut = if unanswered { Some("unanswered") } else { None };
                (names, cut.or(more.then_some("count")))
            }
            Asked::Told(_) | Asked::Unanswered => (Vec::new(), Some("unanswered")),
            Asked::Stopped => (Vec::new(), Some("stopped")),
        };
        let items: Vec<Value> = names
            .into_iter()
            .map(|name| json!({"name": name, "path": null}))
            .collect();
        told(json!(items), false, cut)
    }
}

/// The selected items the shell told of, and whether there are more. None when it told of no one
/// view: the window is not File Explorer's, or has several tabs.
fn shell_items(answer: &str) -> Option<(Vec<Value>, bool)> {
    let said: Value = serde_json::from_str(answer).ok()?;
    if said["views"] != 1 {
        return None;
    }
    let listed = said["items"].as_array()?;
    let named = |item: &Value| item["name"].is_string() && !item["path"].is_boolean();
    listed
        .iter()
        .all(named)
        .then(|| (listed.clone(), said["more"] == true))
}

/// Whether the keyboard is in a view of files of the front window, and if so whether that is the
/// desktop. None for any window but File Explorer's and the desktop, and when the keyboard is
/// elsewhere in one, as in its folder tree or address bar.
fn file_view(front: HWND) -> Option<bool> {
    let desktop = desktop(front);
    if !desktop && !matches!(class(front).as_str(), "CabinetWClass" | "ExploreWClass") {
        return None;
    }
    let mut of_thread = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetGUIThreadInfo(thread(front), &mut of_thread) } == 0 {
        return None;
    }
    let mut within = of_thread.hwndFocus;
    for _ in 0..32 {
        if within.is_null() {
            return None;
        }
        if class(within) == "SHELLDLL_DefView" {
            return Some(desktop);
        }
        within = unsafe { GetAncestor(within, GA_PARENT) };
    }
    None
}

fn class(window: HWND) -> String {
    let mut class = [0u16; 64];
    let length = unsafe { GetClassNameW(window, class.as_mut_ptr(), 64) };
    String::from_utf16_lossy(&class[..length as usize])
}

/// A top-level window's title: what Windows itself keeps of it, without asking its program.
fn title(window: HWND) -> String {
    let mut text = [0u16; 512];
    let length = unsafe { GetWindowTextW(window, text.as_mut_ptr(), 512) };
    String::from_utf16_lossy(&text[..length as usize])
}

/// The file name of the program a window belongs to.
fn program(window: HWND) -> Option<String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process(window)) };
    if process.is_null() {
        return None;
    }
    let mut path = [0u16; 1024];
    let mut length = path.len() as u32;
    let told = unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut length) };
    unsafe { CloseHandle(process) };
    let path = String::from_utf16_lossy(&path[..length as usize]);
    let name = Path::new(&path).file_name()?.to_str()?.to_owned();
    (told != 0).then_some(name)
}

/// The top-level window that `window` is or is in, by the id `screen.windows` lists it under.
fn shown(window: HWND) -> Value {
    let top = unsafe { GetAncestor(window, GA_ROOT) };
    let top = if top.is_null() { window } else { top };
    json!({"id": top as usize, "title": title(top), "process": program(top)})
}

/// While it lives, this thread is told positions in the screen's own pixels, as a screenshot
/// has them, and not scaled for a display's DPI.
struct Pixels(*mut core::ffi::c_void);
impl Pixels {
    fn new() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}
impl Drop for Pixels {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                SetThreadDpiAwarenessContext(self.0);
            }
        }
    }
}

#[derive(Clone, Copy, Serialize)]
struct Size {
    width: i32,
    height: i32,
}
fn size() -> Size {
    unsafe {
        Size {
            width: GetSystemMetrics(SM_CXSCREEN),
            height: GetSystemMetrics(SM_CYSCREEN),
        }
    }
}

#[derive(Serialize)]
struct Window {
    id: usize,
    process: u32,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}
#[derive(Serialize)]
struct Windows {
    screen: Size,
    /// The window in front, and what in it has the keyboard; null when none does.
    front: Option<usize>,
    focus: Option<usize>,
    /// The window whose menu is open, which then takes the keys.
    menu: Option<usize>,
    /// Front to back.
    windows: Vec<Window>,
}

fn id(window: HWND) -> Option<usize> {
    (!window.is_null()).then_some(window as usize)
}
fn thread(window: HWND) -> u32 {
    unsafe { GetWindowThreadProcessId(window, std::ptr::null_mut()) }
}
fn process(window: HWND) -> u32 {
    let mut process = 0;
    unsafe { GetWindowThreadProcessId(window, &mut process) };
    process
}

/// Whether a person sees the window and a click can land on it: not hidden, minimized, kept
/// invisible by the window manager (as suspended apps are), or let clicks through, which takes both
/// styles.
fn seen(window: HWND) -> bool {
    unsafe {
        if IsWindowVisible(window) == 0 || IsIconic(window) != 0 {
            return false;
        }
        let through = WS_EX_TRANSPARENT | WS_EX_LAYERED;
        if GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & through == through {
            return false;
        }
        let mut cloaked = 0u32;
        let told = DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED as u32,
            (&raw mut cloaked).cast(),
            size_of::<u32>() as u32,
        );
        told != 0 || cloaked == 0
    }
}

/// The windows on the screen, front to back.
fn listed() -> io::Result<Vec<HWND>> {
    unsafe extern "system" fn add(window: HWND, found: LPARAM) -> BOOL {
        // SAFETY: `found` is the vector below, which outlives the enumeration.
        unsafe { (*(found as *mut Vec<HWND>)).push(window) };
        1
    }
    let mut found: Vec<HWND> = Vec::new();
    if unsafe { EnumWindows(Some(add), &raw mut found as LPARAM) } == 0 {
        return Err(io::Error::last_os_error());
    }
    found.retain(|window| seen(*window));
    Ok(found)
}

fn windows() -> io::Result<Windows> {
    let windows = listed()?
        .into_iter()
        .filter_map(|window| {
            place(window).map(|at| Window {
                id: window as usize,
                process: process(window),
                left: at.left,
                top: at.top,
                right: at.right,
                bottom: at.bottom,
            })
        })
        .collect();
    let front = unsafe { GetForegroundWindow() };
    let mut thread = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // Of the thread that has the keyboard; it fails while none has.
    let told = unsafe { GetGUIThreadInfo(0, &mut thread) } != 0;
    let menu = thread.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE) != 0;
    Ok(Windows {
        screen: size(),
        front: id(front),
        focus: told.then_some(thread.hwndFocus).and_then(id),
        menu: (told && menu).then_some(thread.hwndMenuOwner).and_then(id),
        windows,
    })
}

fn place(window: HWND) -> Option<RECT> {
    let mut at = RECT::default();
    let told = unsafe { GetWindowRect(window, &mut at) } != 0;
    (told && at.right > at.left && at.bottom > at.top).then_some(at)
}

/// A window with a side of fewer pixels is nothing a person sees, though Windows says it is shown:
/// background programs keep such a one, and it can have the keyboard.
const LEAST_SIDE: i32 = 8;
fn speck(window: HWND) -> bool {
    place(window)
        .is_none_or(|at| at.right - at.left < LEAST_SIDE || at.bottom - at.top < LEAST_SIDE)
}

/// The desktop, behind all windows: Windows keeps its icons in either of the two.
fn desktop(window: HWND) -> bool {
    matches!(class(window).as_str(), "Progman" | "WorkerW")
}

/// Whether a person would take the window for a program's: the shell's own, such as the taskbar,
/// and the palettes of a program are tool windows.
fn programs(window: HWND) -> bool {
    let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32;
    style & WS_EX_TOOLWINDOW == 0 && !speck(window)
}

/// The windows to read: the one in front, after those above it that its own thread made, such as its
/// open menu. When it is only the desktop or too small to see, the first program's window a person
/// sees, if there is one.
fn front_windows() -> io::Result<Vec<HWND>> {
    let front = unsafe { GetForegroundWindow() };
    if front.is_null() {
        return Err(io::Error::other("No window is in front."));
    }
    Ok(to_read(front, &listed()?))
}

fn to_read(front: HWND, listed: &[HWND]) -> Vec<HWND> {
    let listed: Vec<(HWND, u32)> = listed
        .iter()
        .map(|window| (*window, thread(*window)))
        .collect();
    let windows = with_those_above(front, thread(front), &listed);
    if !windows
        .iter()
        .all(|window| speck(*window) || desktop(*window))
    {
        return windows;
    }
    // Those behind the desktop are covered by it, as when it is shown over a dialog.
    let mut before = listed
        .iter()
        .take_while(|(window, _)| speck(*window) || !desktop(*window));
    match before.find(|(window, _)| programs(*window)) {
        Some((window, thread)) => with_those_above(*window, *thread, &listed),
        None => windows,
    }
}

/// `listed` is front to back. A front window that is not among them, as some of the shell's own are
/// not, has nothing known to be above it. Not all of its program's are told of: the taskbar is
/// Explorer's too, and above each of its folders.
fn with_those_above(front: HWND, thread: u32, listed: &[(HWND, u32)]) -> Vec<HWND> {
    let place = listed.iter().position(|(window, _)| *window == front);
    let mut above: Vec<HWND> = listed[..place.unwrap_or(0)]
        .iter()
        .filter(|(_, made)| *made == thread)
        .map(|(window, _)| *window)
        .collect();
    above.push(front);
    above
}

fn failed(error: impl std::fmt::Display) -> RpcError {
    RpcError::unsent("screen_error", &error.to_string())
}

/// A program of the tests' own, in its own window.
#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Child, Command},
        thread,
        time::{Duration, Instant},
    };

    /// A window with a labelled text box, a password box and a button, in front once shown.
    const FORM: &str = "Add-Type -AssemblyName System.Windows.Forms;\
$f=New-Object Windows.Forms.Form;$f.Text='WT form';$f.TopMost=$true;$f.Left=40;$f.Top=30;$f.StartPosition='Manual';\
$t=New-Object Windows.Forms.TextBox;$t.Text='report.txt';$t.AccessibleName='File name';$f.Controls.Add($t);\
$p=New-Object Windows.Forms.TextBox;$p.UseSystemPasswordChar=$true;$p.Text='hunter2';$p.AccessibleName='Secret';$p.Top=40;$f.Controls.Add($p);\
$b=New-Object Windows.Forms.Button;$b.Text='Save it';$b.Enabled=$false;$b.Top=80;$f.Controls.Add($b);\
$f.Add_Shown({$f.Activate();$t.Focus()});[void]$f.ShowDialog()";

    /// A label, and a text box with more than is told of one, not wrapped.
    const LONG: &str = "$c=New-Object Windows.Forms.Label;$c.Text='y'*3000;$c.Top=160;$f.Controls.Add($c);\
$l=New-Object Windows.Forms.TextBox;$l.Multiline=$true;$l.WordWrap=$false;$l.MaxLength=0;$l.Text='x'*300000;\
$l.AccessibleName='Long';$l.Top=120;$f.Controls.Add($l);";

    struct Program(Child);
    impl Drop for Program {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    /// Elsewhere on the screen than the forms of the other tests, which open at the same time.
    const APART: &str = "$f.Left=560;";
    /// In front again and again with the keyboard in `$c`, though other tests' forms open meanwhile.
    const IN_FRONT: &str = "$k=New-Object Windows.Forms.Timer;$k.Interval=250;$k.Add_Tick({$f.Activate();if(-not $c.Focused){[void]$c.Focus()}});$f.Add_Shown({$k.Start()});";
    /// One at a time for the tests that ask what is at a place or has the keyboard.
    static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    fn alone() -> std::sync::MutexGuard<'static, ()> {
        ALONE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    /// What `ask` tells once `holds` is true of it, asked again for up to 30 seconds.
    fn once(ask: impl Fn() -> Value, holds: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(30);
        loop {
            let told = ask();
            if holds(&told) {
                return told;
            }
            assert!(Instant::now() < until, "never held: {told}");
            thread::sleep(Duration::from_millis(200));
        }
    }
    fn states(element: &Value) -> Vec<&str> {
        let states = element["states"].as_array().unwrap().iter();
        states.map(|state| state.as_str().unwrap()).collect()
    }

    /// The form, once `more` was run on it.
    fn form_that(more: &str) -> (Program, HWND) {
        let script = FORM.replace(
            "[void]$f.ShowDialog()",
            &format!("{more}[void]$f.ShowDialog()"),
        );
        let child = Command::new("powershell")
            .args(["-NoProfile", "-STA", "-Command", &script])
            .spawn()
            .unwrap();
        let mut program = Program(child);
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let own = listed()
                .unwrap()
                .into_iter()
                .find(|window| process(*window) == program.0.id() && title(*window) == "WT form");
            if let Some(window) = own {
                thread::sleep(Duration::from_secs(1));
                return (program, window);
            }
            let ended = program.0.try_wait().unwrap();
            assert!(
                ended.is_none() && Instant::now() < until,
                "the form did not open: ended {ended:?}, its windows {:?}",
                windows_of(program.0.id())
            );
            thread::sleep(Duration::from_millis(200));
        }
    }
    /// Title and whether it counts as seen, for each window of the process, hidden ones too.
    fn windows_of(program: u32) -> Vec<(String, bool)> {
        let mut found = Vec::new();
        let mut window = std::ptr::null_mut();
        loop {
            window = unsafe {
                FindWindowExW(
                    std::ptr::null_mut(),
                    window,
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if window.is_null() {
                return found;
            }
            if process(window) == program {
                found.push((title(window), seen(window)));
            }
        }
    }
    #[test]
    fn a_window_is_listed_where_it_is_and_its_elements_are_read_without_the_password() {
        let (program, window) = form_that(LONG);
        let seen = WindowsScreen::default().windows().unwrap();
        let listed = seen["windows"].as_array().unwrap();
        let own = listed
            .iter()
            .find(|each| each["id"] == window as usize)
            .unwrap();
        assert_eq!(own["process"], program.0.id());
        assert_eq!(
            (own["left"].as_i64(), own["top"].as_i64()),
            (Some(40), Some(30))
        );
        assert!(seen["screen"]["width"].as_i64().unwrap() > 0);

        let read = elements::Reader::default()
            .read(&[window], &|| false)
            .unwrap();
        let found = |name: &str| {
            read["elements"]
                .as_array()
                .unwrap()
                .iter()
                .find(|each| each["name"] == name)
                .unwrap_or_else(|| panic!("no {name:.40} in {read:.2000}"))
                .clone()
        };
        let name = found("File name");
        assert_eq!(
            (&name["role"], &name["value"]),
            (&json!("edit"), &json!("report.txt"))
        );
        assert!(
            name["left"].as_i64().unwrap() >= 40 && name["right"].as_i64() > name["left"].as_i64()
        );
        assert!(
            found("Secret")["states"]
                .as_array()
                .unwrap()
                .contains(&json!("password"))
        );
        assert!(
            found("Save it")["states"]
                .as_array()
                .unwrap()
                .contains(&json!("disabled"))
        );
        let label = read["elements"].as_array().unwrap().iter();
        let label = label.filter_map(|each| each["name"].as_str());
        assert_eq!(
            (
                found("Long")["value"].as_str().unwrap().len(),
                label
                    .filter(|name| name.starts_with("yy"))
                    .map(str::len)
                    .max()
            ),
            (200_000, Some(3000))
        );
        assert!(!read.to_string().contains("hunter2"));
        assert_eq!(read["cut"], Value::Null);
    }

    #[test]
    fn a_program_that_hangs_is_said_not_to_answer_and_does_not_hold_the_reading() {
        let hangs = "$n=New-Object Windows.Forms.Timer;$n.Interval=500;\
$n.Add_Tick({[Threading.Thread]::Sleep(60000)});$f.Add_Shown({$n.Start()});";
        let (_program, window) = form_that(hangs);
        let reader = elements::Reader::default();
        let begun = Instant::now();
        let told = begun + Duration::from_millis(300);
        let read = reader.read(&[window], &|| Instant::now() >= told).unwrap();
        assert!(begun.elapsed() < Duration::from_secs(2));
        assert_eq!(read["cut"], "stopped");
        let read = elements::Reader::default()
            .read(&[window], &|| false)
            .unwrap();
        assert_eq!(read["cut"], "unanswered", "{read}");
    }

    #[test]
    fn a_window_too_small_to_see_is_passed_over_for_the_top_program() {
        let (_program, window) = form_that("");
        // As background programs keep one: shown, of 2 by 2 pixels; and a tool window beside it.
        let more = "$s=New-Object Windows.Forms.Form;$s.FormBorderStyle='None';$s.ShowInTaskbar=$false;\
$s.MinimumSize='1,1';$s.Text='WT speck';$k=New-Object Windows.Forms.Form;$k.FormBorderStyle='FixedToolWindow';\
$k.Text='WT tool';$f.Add_Shown({$s.Show();$s.Size='2,2';$k.Show()});";
        let (program, below) = form_that(more);
        let shown = listed().unwrap();
        let own = |name: &str| {
            let mut found = shown.iter().copied();
            found
                .find(|each| process(*each) == program.0.id() && title(*each) == name)
                .unwrap_or_else(|| panic!("no {name} among those shown"))
        };
        let (small, tool) = (own("WT speck"), own("WT tool"));
        let at = place(small).unwrap();
        assert_eq!((at.right - at.left, at.bottom - at.top), (2, 2));

        assert_eq!(to_read(small, &[small, tool, window, below]), [window]);
        // One a person sees is read though another is above it.
        assert_eq!(to_read(below, &[window, below]), [below]);
        // What the small one has open above it, such as its menu, is read.
        assert_eq!(to_read(small, &[tool, small, window]), [tool, small]);
        assert_eq!(to_read(small, &[small, tool]), [small]);
    }

    /// A window of this test's own thread, not shown, whose class has the name.
    fn of_class(name: &str) -> HWND {
        let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let class = WNDCLASSW {
            lpfnWndProc: Some(DefWindowProcW),
            lpszClassName: name.as_ptr(),
            ..Default::default()
        };
        let none = std::ptr::null_mut;
        let window = unsafe {
            RegisterClassW(&class);
            CreateWindowExW(
                0,
                name.as_ptr(),
                std::ptr::null(),
                WS_POPUP,
                0,
                0,
                100,
                100,
                none(),
                none(),
                none(),
                std::ptr::null(),
            )
        };
        assert!(!window.is_null(), "{}", io::Error::last_os_error());
        window
    }

    #[test]
    fn the_desktop_is_passed_over_for_the_top_program() {
        let (_program, window) = form_that("");
        for name in ["Progman", "WorkerW"] {
            let behind = of_class(name);
            assert_eq!(to_read(behind, &[window, behind]), [window]);
            assert_eq!(to_read(behind, &[behind, window]), [behind]);
            // With no program's window on it, and with a menu of its own open.
            assert_eq!(to_read(behind, &[behind]), [behind]);
            let menu = of_class("WT menu");
            assert_eq!(to_read(behind, &[menu, window, behind]), [menu, behind]);
        }
    }

    #[test]
    fn what_is_above_the_front_window_is_of_its_own_thread() {
        let window = |id: usize| id as HWND;
        let listed = [(1, 7), (2, 8), (3, 7), (4, 7)].map(|(id, thread)| (window(id), thread));
        assert_eq!(
            with_those_above(window(3), 7, &listed),
            [window(1), window(3)]
        );
        // One the system does not list: nothing says what is above it.
        assert_eq!(with_those_above(window(9), 7, &listed), [window(9)]);
    }

    #[test]
    fn the_element_at_a_point_and_the_one_with_the_keyboard_are_told_with_what_they_are_in() {
        let _alone = alone();
        let more = "$g=New-Object Windows.Forms.Button;$g.Text='Send it';$g.Top=120;$f.Controls.Add($g);$c=$t;";
        let (_program, window) = form_that(&format!("{APART}{more}{IN_FRONT}"));
        let screen = WindowsScreen::default();
        let read = elements::Reader::default()
            .read(&[window], &|| false)
            .unwrap();
        let at = |name: &str| {
            let all = read["elements"].as_array().unwrap();
            let each = all.iter().find(|each| each["name"] == name).unwrap();
            let middle = |low: &str, high: &str| {
                (each[low].as_i64().unwrap() + each[high].as_i64().unwrap()) / 2
            };
            let point = json!({"x": middle("left", "right"), "y": middle("top", "bottom")});
            screen.at(point, &|| false).unwrap()
        };
        let own = json!({"id": window as usize, "title": "WT form", "process": "powershell.exe"});

        let button = at("Send it");
        let element = &button["element"];
        assert_eq!(
            (&element["role"], &element["name"], &element["value"]),
            (&json!("button"), &json!("Send it"), &Value::Null),
            "{button}"
        );
        assert!(
            element.get("depth").is_none() && element["right"].as_i64() > element["left"].as_i64()
        );
        assert_eq!(
            button["inside"][0],
            json!({"role": "window", "name": "WT form"})
        );
        assert_eq!((&button["window"], &button["lands"]), (&own, &own));
        assert_eq!(
            (&button["screen"], &button["cut"]),
            (&read["screen"], &Value::Null)
        );

        // A password's text is left out here too.
        let secret = at("Secret");
        assert!(states(&secret["element"]).contains(&"password"), "{secret}");
        assert_eq!(secret["element"]["value"], Value::Null);
        assert!(!secret.to_string().contains("hunter2"));

        // Without a point: the element that has the keyboard.
        let typed = once(
            || screen.at(json!({}), &|| false).unwrap(),
            |told| told["element"]["name"] == "File name",
        );
        assert_eq!(
            (&typed["element"]["role"], &typed["element"]["value"]),
            (&json!("edit"), &json!("report.txt"))
        );
        assert!(states(&typed["element"]).contains(&"focused"), "{typed}");
        assert_eq!((&typed["window"], &typed["cut"]), (&own, &Value::Null));
        // The window in front, which takes the keys.
        assert_eq!(typed["lands"], own);

        for half in [
            json!({"x": 5}),
            json!({"y": 5}),
            json!({"x": 1.5, "y": 2}),
            json!({"at": 1}),
        ] {
            let refused = screen.at(half.clone(), &|| false).unwrap_err();
            assert_eq!(refused.code, "invalid_arguments", "{half}");
        }
    }

    #[test]
    fn the_element_at_a_point_of_a_program_that_hangs_is_given_up_within_about_a_second() {
        let _alone = alone();
        let hangs = "$n=New-Object Windows.Forms.Timer;$n.Interval=500;\
$n.Add_Tick({[Threading.Thread]::Sleep(60000)});$f.Add_Shown({$n.Start()});";
        let (_program, window) = form_that(&format!("{APART}{hangs}"));
        let point = {
            let _pixels = Pixels::new();
            let at = place(window).unwrap();
            json!({"x": (at.left + at.right) / 2, "y": (at.top + at.bottom) / 2})
        };
        let screen = WindowsScreen::default();
        // The first call of a host also starts UI Automation.
        for _ in 0..2 {
            let begun = Instant::now();
            let told = screen.at(point.clone(), &|| false).unwrap();
            let took = begun.elapsed();
            assert!(took < Duration::from_millis(2500), "{took:?}: {told}");
            assert_eq!(
                (&told["cut"], &told["element"], &told["window"]["id"]),
                (&json!("unanswered"), &Value::Null, &json!(window as usize)),
                "{told}"
            );
        }
        // A caller that stops waiting is told so at once.
        let begun = Instant::now();
        let stopped = screen.at(point, &|| true).unwrap();
        assert!(begun.elapsed() < Duration::from_millis(500));
        assert_eq!(stopped["cut"], "stopped");
    }

    #[test]
    fn what_is_selected_where_the_keyboard_is_is_told_by_name() {
        let _alone = alone();
        let list = "$c=New-Object Windows.Forms.ListBox;$c.SelectionMode='MultiExtended';$c.Top=120;$c.Height=90;\
[void]$c.Items.AddRange(@('a.txt','b.txt','c.txt'));$f.Controls.Add($c);\
$f.Add_Shown({$c.SetSelected(0,$true);$c.SetSelected(2,$true)});";
        let (_program, window) = form_that(&format!("{APART}{list}{IN_FRONT}"));
        let screen = WindowsScreen::default();
        let names = json!([{"name": "a.txt", "path": null}, {"name": "c.txt", "path": null}]);
        let told = once(
            || screen.selection(&|| false).unwrap(),
            |told| told["items"] == names && told["window"]["id"] == window as usize,
        );
        // No program but the shell is asked for paths.
        assert_eq!(
            (&told["files"], &told["cut"]),
            (&json!(false), &Value::Null)
        );
        assert_eq!(told["window"]["title"], "WT form");
    }

    /// A File Explorer window of the test's own, closed when the test ends.
    struct Explorer(HWND);
    impl Drop for Explorer {
        fn drop(&mut self) {
            unsafe { PostMessageW(self.0, WM_CLOSE, 0, 0) };
        }
    }
    /// Selects files in a File Explorer window as a person's click would, through the shell:
    /// `how` is 29 for this one alone, with the keyboard on it, and 1 for this one too.
    fn select(window: HWND, name: &str, how: u32) {
        let script = "$shell = New-Object -ComObject Shell.Application; \
            foreach ($view in $shell.Windows()) { if ([long]$view.HWND -eq [long]$env:WT_WINDOW) { \
            $view.Document.SelectItem($view.Document.Folder.ParseName($env:WT_NAME), [int]$env:WT_HOW) } }";
        let ran = Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                script,
            ])
            .env("WT_WINDOW", (window as usize).to_string())
            .env("WT_NAME", name)
            .env("WT_HOW", how.to_string())
            .output()
            .unwrap();
        assert!(ran.status.success(), "{ran:?}");
    }

    #[test]
    fn the_files_selected_in_file_explorer_are_told_with_their_paths() {
        let _alone = alone();
        let name = format!("wt-explorer-{}", std::process::id());
        let folder = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&folder).unwrap();
        for file in ["chosen.txt", "other.txt"] {
            std::fs::write(folder.join(file), "").unwrap();
        }
        // File Explorer hands the folder to the shell that is running and ends.
        let _ = Command::new("explorer.exe").arg(&folder).status();
        let found = once(
            || {
                let all = listed().unwrap();
                let own = |window: &&HWND| {
                    class(**window) == "CabinetWClass" && title(**window).contains(&name)
                };
                json!(all.iter().find(own).map(|window| *window as usize))
            },
            |found| found.is_u64(),
        );
        let window = found.as_u64().unwrap() as usize as HWND;
        let _closed = Explorer(window);
        let screen = WindowsScreen::default();
        // In front, as a window just opened is; asked for again when another test's window opened.
        let selection = || {
            if unsafe { GetForegroundWindow() } != window {
                unsafe { SetForegroundWindow(window) };
            }
            screen.selection(&|| false).unwrap_or_default()
        };
        let shown = |told: &Value| told["window"]["id"] == window as usize && told["files"] == true;

        // Nothing selected yet: a view of files, and none of them.
        let none = once(selection, shown);
        assert_eq!((&none["items"], &none["cut"]), (&json!([]), &Value::Null));
        assert_eq!(none["window"]["process"], "explorer.exe");

        select(window, "chosen.txt", 29);
        let one = once(selection, |told| {
            shown(told) && told["items"].as_array().unwrap().len() == 1
        });
        let item = &one["items"][0];
        let path = item["path"].as_str().unwrap().to_lowercase();
        assert!(path.ends_with(&format!("{name}\\chosen.txt")), "{one}");
        // As the window shows it, with or without its ending.
        assert!(
            item["name"].as_str().unwrap().starts_with("chosen"),
            "{one}"
        );
        assert_eq!(one["cut"], Value::Null);

        select(window, "other.txt", 1);
        let two = once(selection, |told| {
            shown(told) && told["items"].as_array().unwrap().len() == 2
        });
        let paths: Vec<_> = two["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["path"].as_str().unwrap().to_lowercase())
            .collect();
        assert!(
            paths.iter().any(|path| path.ends_with("\\other.txt")),
            "{two}"
        );
        drop(_closed);
        thread::sleep(Duration::from_millis(500));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_shells_answer_gives_the_selection_of_one_view_only() {
        let one = r#"{"views":1,"items":[{"name":"a.txt","path":"C:\\r\\a.txt"},{"name":"This PC","path":null}],"more":true}"#;
        let (items, more) = shell_items(one).unwrap();
        assert_eq!((items.len(), more), (2, true));
        assert_eq!(items[0], json!({"name": "a.txt", "path": "C:\\r\\a.txt"}));
        // A window with several tabs, a window that is not the shell's, and no answer.
        for none in [
            r#"{"views":2,"items":[],"more":false}"#,
            r#"{"views":0,"items":[],"more":false}"#,
            r#"{"failed":"no shell"}"#,
            "",
        ] {
            assert!(shell_items(none).is_none(), "{none}");
        }
        // The script that asks runs in Windows PowerShell, and answers for a window that is none.
        let given = HashMap::from([
            ("WT_WINDOW".to_owned(), "0".to_owned()),
            ("WT_DESKTOP".to_owned(), "0".to_owned()),
        ]);
        let answer = Jobs.ask(SELECTION, given, &|| false);
        let answer = answer.unwrap_or_else(|_| panic!("the script gave no answer"));
        let said: Value = serde_json::from_str(&answer).unwrap();
        assert_eq!(said, json!({"views": 0, "items": [], "more": false}));
        assert!(shell_items(&answer).is_none());
    }
}
