//! What is on the session's screen, as Windows itself tells it: the windows and which of them has
//! the keyboard here, the elements inside them in `elements`. Reading changes nothing.
mod elements;

use serde::Serialize;
use serde_json::json;
use std::{io, mem::size_of};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT},
    Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::*,
    },
};
use windows_sys::core::BOOL;
use windows_tools_core::{RpcError, RpcResult, Screen};

#[derive(Default)]
pub struct WindowsScreen {
    elements: elements::Reader,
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
    let mut class = [0u16; 16];
    let length = unsafe { GetClassNameW(window, class.as_mut_ptr(), 16) };
    let class = String::from_utf16_lossy(&class[..length as usize]);
    class == "Progman" || class == "WorkerW"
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
    use serde_json::Value;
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
    fn title(window: HWND) -> String {
        let mut text = [0u16; 64];
        let length = unsafe { GetWindowTextW(window, text.as_mut_ptr(), 64) };
        String::from_utf16_lossy(&text[..length as usize])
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
}
