//! Bounded UI Automation walker for the foreground window.
//!
//! Runs on a dedicated MTA thread (UIA COM objects are not `Send`), fetches properties in bulk
//! via a cache request (one cross-process call per tree level), and stops at depth 6, 80
//! interactive controls, 400 visited nodes, or a 45 ms traversal budget (checked on every node;
//! individual COM calls remain bounded by the 250 ms UIA transaction timeout).

use crate::util::hwnd_from;
use anyhow::{anyhow, Result};
use skysurf_core::{CoordMapper, Rect, UiElement};
use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::core::BSTR;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::Accessibility::{
    CUIAutomation, CUIAutomation8, IUIAutomation, IUIAutomation2, IUIAutomationCacheRequest,
    IUIAutomationCondition, IUIAutomationElement, TreeScope_Children,
    UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId, UIA_HasKeyboardFocusPropertyId,
    UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId, UIA_NamePropertyId,
    UIA_ValueValuePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

const MAX_DEPTH: u32 = 6;
const MAX_ELEMENTS: usize = 80;
const MAX_VISITED: usize = 400;
const BUDGET: Duration = Duration::from_millis(45);

/// Maps an interactive UIA control type id to a compact role name (`None` = not interactive).
fn role_name(control_type: i32) -> Option<&'static str> {
    Some(match control_type {
        50000 => "Button",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50007 => "ListItem",
        50011 => "MenuItem",
        50013 => "RadioButton",
        50015 => "Slider",
        50019 => "TabItem",
        50024 => "TreeItem",
        50030 => "Document",
        50031 => "ToggleButton", // SplitButton (UIA has no dedicated toggle-button type)
        _ => return None,
    })
}

struct Walker {
    automation: IUIAutomation,
    cache: IUIAutomationCacheRequest,
    condition: IUIAutomationCondition,
}

impl Walker {
    fn new() -> windows::core::Result<Self> {
        unsafe {
            let automation: IUIAutomation =
                CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
                    .or_else(|_| CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER))?;
            if let Ok(a2) = windows::core::Interface::cast::<IUIAutomation2>(&automation) {
                // Never let a hung target app stall us for the default 20 s.
                let _ = a2.SetConnectionTimeout(250);
                let _ = a2.SetTransactionTimeout(250);
            }
            let cache = automation.CreateCacheRequest()?;
            for prop in [
                UIA_NamePropertyId,
                UIA_ControlTypePropertyId,
                UIA_BoundingRectanglePropertyId,
                UIA_IsEnabledPropertyId,
                UIA_HasKeyboardFocusPropertyId,
                UIA_IsOffscreenPropertyId,
                UIA_ValueValuePropertyId,
            ] {
                cache.AddProperty(prop)?;
            }
            let condition = automation.ControlViewCondition()?;
            Ok(Self {
                automation,
                cache,
                condition,
            })
        }
    }

    fn walk(&self, capture_bounds: Rect, expected_hwnd: Option<u64>) -> Vec<UiElement> {
        let started = Instant::now();
        let mut out = Vec::new();
        let (target_hwnd, root) = unsafe {
            let fg = GetForegroundWindow();
            if fg.is_invalid() {
                return out;
            }
            let target = match expected_hwnd {
                Some(exp) if exp != 0 => {
                    let expected = hwnd_from(exp as isize);
                    if fg != expected {
                        tracing::debug!(
                            "UIA skipped: foreground window changed since screenshot capture"
                        );
                        return out;
                    }
                    expected
                }
                _ => fg,
            };
            let mut pid = 0u32;
            GetWindowThreadProcessId(target, Some(&mut pid));
            if pid == GetCurrentProcessId() {
                return out; // never walk Skysurf's own HUD/settings window
            }
            match self.automation.ElementFromHandle(target) {
                Ok(e) => (target, e),
                Err(e) => {
                    tracing::debug!("UIA ElementFromHandle failed: {e}");
                    return out;
                }
            }
        };
        let mapper = CoordMapper::single_monitor(capture_bounds);
        let mut queue: VecDeque<(IUIAutomationElement, u32)> = VecDeque::new();
        queue.push_back((root, 0));
        let mut visited = 0usize;
        while let Some((node, depth)) = queue.pop_front() {
            if out.len() >= MAX_ELEMENTS || visited >= MAX_VISITED || started.elapsed() >= BUDGET {
                break;
            }
            let children = match unsafe {
                node.FindAllBuildCache(TreeScope_Children, &self.condition, &self.cache)
            } {
                Ok(c) => c,
                Err(_) => continue,
            };
            let len = unsafe { children.Length() }.unwrap_or(0);
            for i in 0..len {
                if out.len() >= MAX_ELEMENTS
                    || visited >= MAX_VISITED
                    || started.elapsed() >= BUDGET
                {
                    break;
                }
                visited += 1;
                let Ok(child) = (unsafe { children.GetElement(i) }) else {
                    continue;
                };
                if let Some(el) = self.describe(&child, &mapper, capture_bounds, out.len() + 1) {
                    out.push(el);
                }
                if depth + 1 < MAX_DEPTH && queue.len() < MAX_VISITED {
                    queue.push_back((child, depth + 1));
                }
            }
        }
        if expected_hwnd.is_some() && unsafe { GetForegroundWindow() } != target_hwnd {
            tracing::debug!("UIA discarded: foreground window changed during traversal");
            return Vec::new();
        }
        tracing::trace!(
            "UIA walk: {} elements ({visited} visited) in {} ms",
            out.len(),
            started.elapsed().as_millis()
        );
        out
    }

    fn describe(
        &self,
        el: &IUIAutomationElement,
        mapper: &CoordMapper,
        bounds: Rect,
        next_id: usize,
    ) -> Option<UiElement> {
        unsafe {
            let ct = el.CachedControlType().ok()?.0;
            let role = role_name(ct)?;
            if el.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false) {
                return None;
            }
            let r = el.CachedBoundingRectangle().ok()?;
            let rect = Rect::new(r.left, r.top, r.right - r.left, r.bottom - r.top);
            if rect.width < 2 || rect.height < 2 {
                return None;
            }
            // Must intersect the captured monitor.
            if rect.x >= bounds.x + bounds.width
                || rect.y >= bounds.y + bounds.height
                || rect.x + rect.width <= bounds.x
                || rect.y + rect.height <= bounds.y
            {
                return None;
            }
            let name = el.CachedName().map(|b| b.to_string()).unwrap_or_default();
            let name = name.trim().chars().take(96).collect::<String>();
            let value = if matches!(role, "Edit" | "ComboBox" | "Document" | "Slider") {
                el.GetCachedPropertyValue(UIA_ValueValuePropertyId)
                    .ok()
                    .and_then(|v| BSTR::try_from(&v).ok())
                    .map(|b| b.to_string().chars().take(120).collect::<String>())
                    .filter(|s| !s.is_empty())
            } else {
                None
            };
            if name.is_empty() && value.is_none() && role != "Edit" && role != "Document" {
                return None; // unnamed buttons/items are useless to the planner
            }
            let (nx, ny, nw, nh, cx, cy) = mapper.rect_to_norm(rect);
            Some(UiElement {
                id: format!("e{next_id}"),
                name,
                role: role.to_string(),
                norm_x: nx,
                norm_y: ny,
                norm_w: nw,
                norm_h: nh,
                center_x: cx,
                center_y: cy,
                enabled: el.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(true),
                focused: el
                    .CachedHasKeyboardFocus()
                    .map(|b| b.as_bool())
                    .unwrap_or(false),
                value,
            })
        }
    }
}

struct UiaRequest {
    bounds: Rect,
    expected_hwnd: Option<u64>,
    reply: tokio::sync::oneshot::Sender<Vec<UiElement>>,
}

/// Lazily started UIA worker thread; idle it just blocks on its queue.
pub struct UiaWorker {
    tx: parking_lot::Mutex<Option<mpsc::Sender<UiaRequest>>>,
}

impl UiaWorker {
    pub fn new() -> Self {
        Self {
            tx: parking_lot::Mutex::new(None),
        }
    }

    fn sender(&self) -> Result<mpsc::Sender<UiaRequest>> {
        let mut g = self.tx.lock();
        if let Some(tx) = g.as_ref() {
            return Ok(tx.clone());
        }
        let (tx, rx) = mpsc::channel::<UiaRequest>();
        std::thread::Builder::new()
            .name("skysurf-uia".into())
            .spawn(move || uia_thread(rx))
            .map_err(|e| anyhow!("failed to spawn UIA thread: {e}"))?;
        *g = Some(tx.clone());
        Ok(tx)
    }

    /// Returns interactive elements of the foreground window (empty on any failure/timeout).
    pub async fn capture(&self, bounds: Rect, expected_hwnd: Option<u64>) -> Vec<UiElement> {
        let (reply, rx) = tokio::sync::oneshot::channel();
        let Ok(tx) = self.sender() else {
            return Vec::new();
        };
        if tx
            .send(UiaRequest {
                bounds,
                expected_hwnd,
                reply,
            })
            .is_err()
        {
            *self.tx.lock() = None;
            return Vec::new();
        }
        // The walker enforces a 45 ms traversal budget; this outer bound guards against hung COM calls.
        match tokio::time::timeout(Duration::from_millis(600), rx).await {
            Ok(Ok(v)) => v,
            _ => Vec::new(),
        }
    }
}

fn uia_thread(rx: mpsc::Receiver<UiaRequest>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let mut walker: Option<Walker> = None;
    while let Ok(req) = rx.recv() {
        if req.reply.is_closed() {
            continue;
        }
        if walker.is_none() {
            match Walker::new() {
                Ok(w) => walker = Some(w),
                Err(e) => tracing::warn!("UI Automation unavailable: {e}"),
            }
        }
        let elements = walker
            .as_ref()
            .map(|w| w.walk(req.bounds, req.expected_hwnd))
            .unwrap_or_default();
        let _ = req.reply.send(elements);
    }
}
