//! Windows UI Automation: lists interactive elements of the focused window with exact centers,
//! converted to screenshot pixels. This makes clicks reliable even for models that are imprecise
//! at estimating coordinates from pixels.

use crate::computer::Computer;

#[cfg(windows)]
pub fn describe_elements(computer: &Computer) -> String {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;
    // UIA can hang on unresponsive apps; never let it stall the agent. A timed-out collection
    // keeps its thread, so only one may be in flight: while it's stuck, skip the element list.
    static IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return String::new();
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("skysurf-uia".into())
        .spawn(move || {
            let items = collect();
            IN_FLIGHT.store(false, Ordering::SeqCst);
            let _ = tx.send(items);
        });
    if spawned.is_err() {
        IN_FLIGHT.store(false, Ordering::SeqCst);
        return String::new();
    }
    let Ok(Ok(items)) = rx.recv_timeout(Duration::from_millis(1500)) else {
        return String::new();
    };
    format_items(computer, items)
}

#[cfg(not(windows))]
pub fn describe_elements(_computer: &Computer) -> String {
    String::new()
}

#[allow(dead_code)]
struct Item {
    kind: &'static str,
    name: String,
    rect: (i32, i32, i32, i32),
}

#[allow(dead_code)]
fn format_items(computer: &Computer, mut items: Vec<Item>) -> String {
    let (sw, sh) = computer.screen_size();
    let mut lines = Vec::new();
    items.sort_by_key(|i| (i.rect.1 / 8, i.rect.0));
    let mut seen = std::collections::HashSet::new();
    for it in items {
        let (l, t, r, b) = it.rect;
        if r - l < 4 || b - t < 4 {
            continue;
        }
        let cx = (l + r) / 2;
        let cy = (t + b) / 2;
        let Some((x, y)) = computer.screen_to_shot(cx, cy) else {
            continue;
        };
        if x < 0 || y < 0 || x >= sw as i32 || y >= sh as i32 {
            continue;
        }
        let name: String = it
            .name
            .trim()
            .replace(['\n', '\r'], " ")
            .chars()
            .take(60)
            .collect();
        if name.is_empty() && it.kind != "Edit" && it.kind != "ComboBox" {
            continue;
        }
        if !seen.insert((it.kind, name.clone(), x / 4, y / 4)) {
            continue;
        }
        let label = if name.is_empty() {
            String::new()
        } else {
            format!(" \"{name}\"")
        };
        lines.push(format!("- {}{} ({x},{y})", it.kind, label));
        if lines.len() >= 90 {
            break;
        }
    }
    lines.join("\n")
}

#[cfg(windows)]
fn collect() -> uiautomation::Result<Vec<Item>> {
    use uiautomation::types::{ControlType, Handle, TreeScope, UIProperty};
    use uiautomation::variants::Variant;
    use uiautomation::UIAutomation;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    let fg = unsafe { GetForegroundWindow() };
    if fg.0.is_null() {
        return Ok(Vec::new());
    }
    let uia = UIAutomation::new()?;
    let root = uia.element_from_handle(Handle::from(fg.0 as isize))?;
    let cache = uia.create_cache_request()?;
    for p in [
        UIProperty::Name,
        UIProperty::ControlType,
        UIProperty::BoundingRectangle,
        UIProperty::IsEnabled,
    ] {
        cache.add_property(p)?;
    }
    let on_screen =
        uia.create_property_condition(UIProperty::IsOffscreen, Variant::from(false), None)?;
    let cond = uia.create_and_condition(uia.get_control_view_condition()?, on_screen)?;
    let elements = root.find_all_build_cache(TreeScope::Descendants, &cond, &cache)?;
    let mut out = Vec::new();
    for el in elements.iter().take(4000) {
        let kind = match el.get_cached_control_type() {
            Ok(ControlType::Button) => "Button",
            Ok(ControlType::SplitButton) => "Button",
            Ok(ControlType::CheckBox) => "CheckBox",
            Ok(ControlType::RadioButton) => "Radio",
            Ok(ControlType::ComboBox) => "ComboBox",
            Ok(ControlType::Edit) => "Edit",
            Ok(ControlType::Hyperlink) => "Link",
            Ok(ControlType::ListItem) => "ListItem",
            Ok(ControlType::MenuItem) => "MenuItem",
            Ok(ControlType::TabItem) => "Tab",
            Ok(ControlType::TreeItem) => "TreeItem",
            Ok(ControlType::Slider) => "Slider",
            Ok(ControlType::DataItem) => "Item",
            Ok(ControlType::Spinner) => "Spinner",
            _ => continue,
        };
        let rect = match el.get_cached_bounding_rectangle() {
            Ok(r) => (r.get_left(), r.get_top(), r.get_right(), r.get_bottom()),
            Err(_) => continue,
        };
        let name = el.get_cached_name().unwrap_or_default();
        out.push(Item { kind, name, rect });
    }
    Ok(out)
}
