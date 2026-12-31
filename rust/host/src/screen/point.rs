//! One element asked for by itself: the one at a point of the screen or the one that has the
//! keyboard, and what is selected around the latter. Each is a few questions to one program, put on
//! a thread that keeps its connection to UI Automation from call to call. A program that does not
//! answer holds that thread: the caller stops waiting, and the next call starts another.
use super::elements::{Com, Element, automation, gone, lock, role, short, told, wanted};
use super::{Pixels, failed};
use serde::Serialize;
use std::{
    cell::Cell,
    sync::{
        Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::POINT, UI::Accessibility::*};
use windows_sys::Win32::UI::WindowsAndMessaging::GetDesktopWindow;
use windows_tools_core::RpcError;

/// How long one question to a program may take.
const ANSWER_MS: u32 = 800;
/// The most of an element's ancestors that are told of: those nearest to it.
const MAX_INSIDE: usize = 12;
/// How far above an element its window is looked for.
const MAX_UP: usize = 64;
/// How far above the element with the keyboard the item it belongs to is looked for, as the text
/// inside a row is in it.
const MAX_TO_ITEM: usize = 3;
/// The most selected items told of.
pub const MAX_SELECTED: usize = 2000;

pub enum Question {
    /// The element at this point of the screen, or without one the element with the keyboard.
    At(Option<(i32, i32)>),
    /// What is selected where the keyboard is.
    Selection,
}

#[derive(Serialize)]
pub struct Named {
    role: &'static str,
    name: String,
}

pub enum Told {
    At {
        /// None when the program tells of nothing there.
        element: Option<Element>,
        /// Its ancestors, outermost first.
        inside: Vec<Named>,
        /// The nearest window it is in.
        window: Option<usize>,
        /// A question was not answered.
        unanswered: bool,
    },
    Selection {
        names: Vec<String>,
        /// More are selected than were told of.
        more: bool,
        unanswered: bool,
    },
}

pub enum Asked {
    Told(Told),
    /// The program did not answer in time.
    Unanswered,
    Stopped,
}

type Reply = windows::core::Result<Told>;
struct Worker {
    ask: Sender<Question>,
    replies: Receiver<Reply>,
}

#[derive(Default)]
pub struct Asker {
    /// The thread that asks, while the program it asked last has answered.
    worker: Mutex<Option<Worker>>,
}
impl Asker {
    /// Asks, and waits at most `time` for the answer, or until `stop` says to stop.
    pub fn ask(
        &self,
        question: Question,
        time: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Asked, RpcError> {
        let mut kept = lock(&self.worker);
        let worker = kept.take().unwrap_or_else(Worker::start);
        let lost = || failed("UI Automation could not be asked.");
        worker.ask.send(question).map_err(|_| lost())?;
        let until = Instant::now() + time;
        loop {
            match worker.replies.recv_timeout(Duration::from_millis(10)) {
                Ok(reply) => {
                    *kept = Some(worker);
                    return reply.map(Asked::Told).map_err(failed);
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Err(lost()),
            }
            // The thread is left to end by itself once its question returns.
            if stop() {
                return Ok(Asked::Stopped);
            }
            if Instant::now() >= until {
                return Ok(Asked::Unanswered);
            }
        }
    }
}

impl Worker {
    fn start() -> Self {
        let (ask, questions) = mpsc::channel::<Question>();
        let (answer, replies) = mpsc::channel::<Reply>();
        thread::spawn(move || {
            let _pixels = Pixels::new();
            let reader = Com::new().and_then(|com| Ok((unsafe { Reader::new() }?, com)));
            for question in questions {
                let reply = match &reader {
                    Ok((reader, _)) => unsafe {
                        match question {
                            Question::At(point) => reader.at(point),
                            Question::Selection => reader.selection(),
                        }
                    },
                    Err(error) => Err(error.clone()),
                };
                if answer.send(reply).is_err() {
                    return;
                }
            }
        });
        Self { ask, replies }
    }
}

/// Whether an error says only that there is no such element, not that its program did not answer.
fn none(error: &windows::core::Error) -> bool {
    gone(error) || error.code().is_ok()
}

struct Reader {
    automation: IUIAutomation,
    /// All that is told of the element itself.
    wanted: IUIAutomationCacheRequest,
    /// What is told of an ancestor.
    named: IUIAutomationCacheRequest,
    walker: IUIAutomationTreeWalker,
}
impl Reader {
    unsafe fn new() -> windows::core::Result<Self> {
        unsafe {
            let automation = automation(ANSWER_MS)?;
            let wanted = wanted(&automation)?;
            wanted.AddPattern(UIA_SelectionPatternId)?;
            let named = automation.CreateCacheRequest()?;
            for property in [
                UIA_ControlTypePropertyId,
                UIA_NamePropertyId,
                UIA_NativeWindowHandlePropertyId,
            ] {
                named.AddProperty(property)?;
            }
            let walker = automation.ControlViewWalker()?;
            Ok(Self {
                automation,
                wanted,
                named,
                walker,
            })
        }
    }

    unsafe fn at(&self, point: Option<(i32, i32)>) -> Reply {
        unsafe {
            let unanswered = Cell::new(false);
            let missed = |error: windows::core::Error| {
                if !none(&error) {
                    unanswered.set(true);
                }
            };
            let found = match point {
                Some((x, y)) => self
                    .automation
                    .ElementFromPointBuildCache(POINT { x, y }, &self.wanted),
                None => self.automation.GetFocusedElementBuildCache(&self.wanted),
            };
            let found = found.map_err(missed).ok();
            let mut element = None;
            let mut inside = Vec::new();
            let mut window = None;
            if let Some(found) = found {
                element = told(None, &found, false, &missed).map_err(missed).ok();
                window = native(&found);
                let desktop = GetDesktopWindow() as usize;
                let mut current = found;
                for _ in 0..MAX_UP {
                    let above = self
                        .walker
                        .GetParentElementBuildCache(&current, &self.named);
                    let Ok(parent) = above.map_err(missed) else {
                        break;
                    };
                    let own = native(&parent);
                    // The screen itself, which all windows are in.
                    if own == Some(desktop) {
                        break;
                    }
                    if inside.len() < MAX_INSIDE {
                        inside.push(Named {
                            role: parent.CachedControlType().map(role).unwrap_or("custom"),
                            name: parent
                                .CachedName()
                                .map(|name| short(&name))
                                .unwrap_or_default(),
                        });
                    }
                    window = window.or(own);
                    if inside.len() >= MAX_INSIDE && window.is_some() {
                        break;
                    }
                    current = parent;
                }
                inside.reverse();
            }
            Ok(Told::At {
                element,
                inside,
                window,
                unanswered: unanswered.get(),
            })
        }
    }

    /// The names of what is selected in the container the keyboard is in: the element that has the
    /// keyboard when it holds a selection itself, as a list does, else the one that the item it is,
    /// or is in, belongs to. None are told of when it is in no such container.
    unsafe fn selection(&self) -> Reply {
        unsafe {
            let unanswered = Cell::new(false);
            let missed = |error: windows::core::Error| {
                if !none(&error) {
                    unanswered.set(true);
                }
            };
            let mut names = Vec::new();
            let mut more = false;
            let holder = || -> Option<IUIAutomationSelectionPattern> {
                let focused = self.automation.GetFocusedElementBuildCache(&self.wanted);
                let mut current = focused.map_err(missed).ok()?;
                if let Ok(holder) = current.GetCachedPatternAs(UIA_SelectionPatternId) {
                    return Some(holder);
                }
                for _ in 0..MAX_TO_ITEM {
                    if let Ok(item) = current
                        .GetCachedPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                    {
                        let of = item.CurrentSelectionContainer().map_err(missed).ok()?;
                        let holder = of.GetCurrentPatternAs(UIA_SelectionPatternId);
                        return holder.map_err(missed).ok();
                    }
                    let above = self
                        .walker
                        .GetParentElementBuildCache(&current, &self.wanted);
                    current = above.map_err(missed).ok()?;
                }
                None
            };
            if let Some(holder) = holder()
                && let Ok(selected) = holder.GetCurrentSelection().map_err(missed)
            {
                let count = selected.Length().map_err(missed).unwrap_or(0).max(0) as usize;
                more = count > MAX_SELECTED;
                for number in 0..count.min(MAX_SELECTED) {
                    let name = selected
                        .GetElement(number as i32)
                        .and_then(|each| each.CurrentName());
                    if let Ok(name) = name.map_err(missed) {
                        names.push(short(&name));
                    }
                }
            }
            Ok(Told::Selection {
                names,
                more,
                unanswered: unanswered.get(),
            })
        }
    }
}

/// The element's own window, when it has one.
unsafe fn native(element: &IUIAutomationElement) -> Option<usize> {
    let window = unsafe { element.CachedNativeWindowHandle() }.ok()?.0 as usize;
    (window != 0).then_some(window)
}
