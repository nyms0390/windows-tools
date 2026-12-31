//! The elements of the front window, as programs tell assistive tools of them (UI Automation).
use super::{HWND, Pixels, failed, size};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::HashSet,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HWND as Handle,
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::Accessibility::*,
    },
    core::Interface,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_GETTEXT,
};
use windows_tools_core::RpcResult;

/// A window of more elements, or one slower to tell of them, is read this far.
const MAX_ELEMENTS: usize = 5000;
const MAX_TIME: Duration = Duration::from_secs(10);
/// How long one question to a program may take.
const ANSWER_MS: u32 = 2000;
/// The most of one name or value, and of all of them together, in characters.
const MAX_TEXT: usize = 200_000;
const MAX_ALL_TEXT: usize = 1_000_000;
/// Windows gives only this much of a plain text box's value, and does not say so.
const CUT_VALUE: usize = 4096;

#[derive(Serialize)]
pub(super) struct Element {
    /// How far inside its window it is: the window itself is 0. Left out of one told of by itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    depth: Option<usize>,
    role: &'static str,
    name: String,
    value: Option<String>,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    states: Vec<&'static str>,
}

/// What a reading has found so far, and why it ended short of all, if so.
#[derive(Default)]
struct Found {
    elements: Vec<Element>,
    text: usize,
    cut: Option<&'static str>,
}

pub(super) fn lock<T>(shared: &Mutex<T>) -> MutexGuard<'_, T> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reads one window at a time. A program that hangs can hold a question for seconds, so each reading
/// has a thread of its own, which is left to end by itself once the time is up or the caller stops.
#[derive(Default)]
pub struct Reader {
    busy: Arc<AtomicBool>,
}

/// Until it is dropped, the reader is busy.
struct Busy(Arc<AtomicBool>);
impl Drop for Busy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

impl Reader {
    /// The elements of these windows, each window's before the next's.
    pub fn read(&self, windows: &[HWND], stop: &dyn Fn() -> bool) -> RpcResult {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err(failed("The program read last still does not answer."));
        }
        let busy = Busy(self.busy.clone());
        let windows: Vec<usize> = windows.iter().map(|window| *window as usize).collect();
        let found = Arc::new(Mutex::new(Found::default()));
        let ended = Arc::new(AtomicBool::new(false));
        let (told, answer) = mpsc::channel();
        let (sharing, ending) = (found.clone(), ended.clone());
        thread::spawn(move || {
            let read = walk(&windows, &sharing, &ending);
            drop(busy); // before the answer, after which the next reading may begin
            let _ = told.send(read);
        });
        let until = Instant::now() + MAX_TIME;
        let cut = loop {
            if stop() {
                break Some("stopped");
            }
            if Instant::now() >= until {
                break Some("time");
            }
            match answer.recv_timeout(Duration::from_millis(50)) {
                Ok(read) => {
                    read.map_err(failed)?;
                    break lock(&found).cut;
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(failed("Reading the window failed."));
                }
            }
        };
        ended.store(true, Ordering::SeqCst);
        let _pixels = Pixels::new();
        Ok(json!({"screen": size(), "elements": lock(&found).elements, "cut": cut}))
    }
}

pub(super) struct Com;
impl Com {
    pub(super) fn new() -> windows::core::Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.ok()?;
        Ok(Self)
    }
}
impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

/// Whether an error says only that the element or window is gone, not that its program did not answer.
pub(super) fn gone(error: &windows::core::Error) -> bool {
    error.code().0 as u32 == UIA_E_ELEMENTNOTAVAILABLE
}

/// UI Automation, giving a program `answer_ms` for each question.
pub(super) unsafe fn automation(answer_ms: u32) -> windows::core::Result<IUIAutomation> {
    unsafe {
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        if let Ok(patient) = automation.cast::<IUIAutomation2>() {
            patient.SetConnectionTimeout(answer_ms)?;
            patient.SetTransactionTimeout(answer_ms)?;
        }
        Ok(automation)
    }
}

/// What is asked of each element in one question: all that `told` tells of it.
pub(super) unsafe fn wanted(
    automation: &IUIAutomation,
) -> windows::core::Result<IUIAutomationCacheRequest> {
    unsafe {
        let wanted = automation.CreateCacheRequest()?;
        for property in [
            UIA_ControlTypePropertyId,
            UIA_NamePropertyId,
            UIA_BoundingRectanglePropertyId,
            UIA_IsEnabledPropertyId,
            UIA_HasKeyboardFocusPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_NativeWindowHandlePropertyId,
        ] {
            wanted.AddProperty(property)?;
        }
        for pattern in [
            UIA_ValuePatternId,
            UIA_TextPatternId,
            UIA_TogglePatternId,
            UIA_SelectionItemPatternId,
            UIA_ExpandCollapsePatternId,
        ] {
            wanted.AddPattern(pattern)?;
        }
        for property in [
            UIA_ValueValuePropertyId,
            UIA_ToggleToggleStatePropertyId,
            UIA_SelectionItemIsSelectedPropertyId,
            UIA_ExpandCollapseExpandCollapseStatePropertyId,
        ] {
            wanted.AddProperty(property)?;
        }
        Ok(wanted)
    }
}

fn walk(windows: &[usize], shared: &Mutex<Found>, ended: &AtomicBool) -> windows::core::Result<()> {
    let _pixels = Pixels::new();
    let _com = Com::new()?;
    unsafe {
        let automation = automation(ANSWER_MS)?;
        let wanted = wanted(&automation)?;
        let shown = automation.ControlViewCondition()?;
        let over = || ended.load(Ordering::SeqCst);
        // The next to tell of is last.
        let mut waiting = Vec::new();
        for window in windows.iter().rev() {
            if over() {
                return Ok(());
            }
            match automation.ElementFromHandleBuildCache(Handle(*window as *mut _), &wanted) {
                Ok(root) => waiting.push((0, root)),
                Err(error) if gone(&error) => {}
                Err(_) => lock(shared).cut = Some("unanswered"),
            }
        }
        // A window may also be inside the one it belongs to: it is told of once, by itself.
        let apart: HashSet<usize> = windows.iter().copied().collect();
        while let Some((depth, element)) = waiting.pop() {
            if over() {
                return Ok(());
            }
            let of_its_own = element
                .CachedNativeWindowHandle()
                .is_ok_and(|window| apart.contains(&(window.0 as usize)));
            if depth > 0 && of_its_own {
                continue;
            }
            let missed = |error: windows::core::Error| {
                if !gone(&error) {
                    lock(shared).cut = Some("unanswered");
                }
            };
            let told = match told(Some(depth), &element, true, &missed) {
                Ok(told) => told,
                Err(error) => {
                    missed(error);
                    continue;
                }
            };
            {
                let mut found = lock(shared);
                let characters = |text: &str| text.chars().count();
                let text = characters(&told.name) + told.value.as_deref().map_or(0, characters);
                if found.elements.len() >= MAX_ELEMENTS {
                    found.cut = Some("count");
                    return Ok(());
                }
                if found.text + text > MAX_ALL_TEXT {
                    found.cut = Some("size");
                    return Ok(());
                }
                found.text += text;
                found.elements.push(told);
            }
            let children = element.FindAllBuildCache(TreeScope_Children, &shown, &wanted);
            let inside = children.and_then(|children| {
                (0..children.Length()?)
                    .map(|number| children.GetElement(number))
                    .collect::<windows::core::Result<Vec<_>>>()
            });
            match inside {
                Ok(inside) => {
                    waiting.extend(inside.into_iter().rev().map(|child| (depth + 1, child)));
                }
                Err(error) => missed(error),
            }
        }
        Ok(())
    }
}

/// The element as it was cached. With `whole`, the program is asked for the text of a document or
/// text box that its cached value does not hold all of. `missed` hears why its text could not be
/// read.
#[allow(non_upper_case_globals)]
pub(super) unsafe fn told(
    depth: Option<usize>,
    element: &IUIAutomationElement,
    whole: bool,
    missed: &dyn Fn(windows::core::Error),
) -> windows::core::Result<Element> {
    unsafe {
        let at = element.CachedBoundingRectangle()?;
        let role = role(element.CachedControlType()?);
        let mut states = Vec::new();
        let password = element.CachedIsPassword().is_ok_and(|is| is.as_bool());
        for (state, holds) in [
            (
                "focused",
                element
                    .CachedHasKeyboardFocus()
                    .is_ok_and(|is| is.as_bool()),
            ),
            (
                "disabled",
                element.CachedIsEnabled().is_ok_and(|is| !is.as_bool()),
            ),
            (
                "offscreen",
                element.CachedIsOffscreen().is_ok_and(|is| is.as_bool()),
            ),
            ("password", password),
        ] {
            if holds {
                states.push(state);
            }
        }
        if let Ok(toggle) =
            element.GetCachedPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
        {
            match toggle.CachedToggleState() {
                Ok(ToggleState_On) => states.push("checked"),
                Ok(ToggleState_Off) => states.push("unchecked"),
                Ok(_) => states.push("mixed"),
                Err(_) => {}
            }
        }
        if let Ok(item) = element
            .GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)
            && item.CachedIsSelected().is_ok_and(|is| is.as_bool())
        {
            states.push("selected");
        }
        if let Ok(opens) = element
            .GetCachedPatternAs::<IUIAutomationExpandCollapsePattern>(UIA_ExpandCollapsePatternId)
        {
            match opens.CachedExpandCollapseState() {
                Ok(ExpandCollapseState_Expanded) => states.push("expanded"),
                Ok(ExpandCollapseState_Collapsed) => states.push("collapsed"),
                _ => {}
            }
        }
        Ok(Element {
            depth,
            role,
            name: element
                .CachedName()
                .map(|name| short(&name))
                .unwrap_or_default(),
            value: if password {
                None
            } else {
                text(role, element, whole).unwrap_or_else(|error| {
                    missed(error);
                    None
                })
            },
            left: at.left,
            top: at.top,
            right: at.right,
            bottom: at.bottom,
            states,
        })
    }
}

pub(super) fn short(text: &windows::core::BSTR) -> String {
    char::decode_utf16(text.iter().copied())
        .take(MAX_TEXT)
        .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER))
        .collect()
}

/// What the element holds: its value, or with `asked` the text of a document or text box whose
/// value is empty or may be cut.
unsafe fn text(
    role: &str,
    element: &IUIAutomationElement,
    asked: bool,
) -> windows::core::Result<Option<String>> {
    unsafe {
        let value = element
            .GetCachedPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
            .and_then(|pattern| pattern.CachedValue())
            .map(|value| short(&value))
            .unwrap_or_default();
        let whole = !value.is_empty() && value.chars().count() < CUT_VALUE;
        let value = (!value.is_empty()).then_some(value);
        if whole || !asked || role != "document" && role != "edit" {
            return Ok(value);
        }
        if let Some(cut) = &value
            && let Some(whole) = window_text(element).filter(|whole| whole.starts_with(cut))
        {
            return Ok(Some(whole));
        }
        // One without the pattern has no more text to give.
        let Ok(pattern) = element.GetCachedPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId)
        else {
            return Ok(value);
        };
        // Not cached: the program is asked now.
        let text = short(&pattern.DocumentRange()?.GetText(MAX_TEXT as i32)?);
        Ok(if text.len() > value.as_ref().map_or(0, String::len) {
            Some(text)
        } else {
            value
        })
    }
}

/// The text of an element that is a window of its own, asked of that window; None without one, or
/// when it does not answer.
unsafe fn window_text(element: &IUIAutomationElement) -> Option<String> {
    let window = unsafe { element.CachedNativeWindowHandle() }.ok()?.0 as HWND;
    if window.is_null() {
        return None;
    }
    let mut text = vec![0u16; MAX_TEXT + 1]; // with the zero that ends it
    let mut length = 0;
    let answered = unsafe {
        SendMessageTimeoutW(
            window,
            WM_GETTEXT,
            text.len(),
            text.as_mut_ptr() as isize,
            SMTO_ABORTIFHUNG,
            ANSWER_MS,
            &mut length,
        )
    };
    text.truncate(length);
    (answered != 0).then(|| String::from_utf16_lossy(&text))
}

#[allow(non_upper_case_globals)]
pub(super) fn role(kind: UIA_CONTROLTYPE_ID) -> &'static str {
    match kind {
        UIA_ButtonControlTypeId => "button",
        UIA_CalendarControlTypeId => "calendar",
        UIA_CheckBoxControlTypeId => "checkbox",
        UIA_ComboBoxControlTypeId => "combobox",
        UIA_EditControlTypeId => "edit",
        UIA_HyperlinkControlTypeId => "link",
        UIA_ImageControlTypeId => "image",
        UIA_ListItemControlTypeId => "listitem",
        UIA_ListControlTypeId => "list",
        UIA_MenuControlTypeId => "menu",
        UIA_MenuBarControlTypeId => "menubar",
        UIA_MenuItemControlTypeId => "menuitem",
        UIA_ProgressBarControlTypeId => "progressbar",
        UIA_RadioButtonControlTypeId => "radio",
        UIA_ScrollBarControlTypeId => "scrollbar",
        UIA_SliderControlTypeId => "slider",
        UIA_SpinnerControlTypeId => "spinner",
        UIA_StatusBarControlTypeId => "statusbar",
        UIA_TabControlTypeId => "tablist",
        UIA_TabItemControlTypeId => "tab",
        UIA_TextControlTypeId => "text",
        UIA_ToolBarControlTypeId => "toolbar",
        UIA_ToolTipControlTypeId => "tooltip",
        UIA_TreeControlTypeId => "tree",
        UIA_TreeItemControlTypeId => "treeitem",
        UIA_GroupControlTypeId => "group",
        UIA_ThumbControlTypeId => "thumb",
        UIA_DataGridControlTypeId => "grid",
        UIA_DataItemControlTypeId => "row",
        UIA_DocumentControlTypeId => "document",
        UIA_SplitButtonControlTypeId => "splitbutton",
        UIA_WindowControlTypeId => "window",
        UIA_PaneControlTypeId => "pane",
        UIA_HeaderControlTypeId => "header",
        UIA_HeaderItemControlTypeId => "headeritem",
        UIA_TableControlTypeId => "table",
        UIA_TitleBarControlTypeId => "titlebar",
        UIA_SeparatorControlTypeId => "separator",
        _ => "custom",
    }
}
