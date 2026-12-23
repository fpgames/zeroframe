//! On-demand Windows UI Automation (`IUIAutomation`) inspection.
//! Strictly opt-in (never invoked on the hot capture/input path so GPU games incur 0 ms UIA overhead).

use std::collections::VecDeque;

use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement, IUIAutomationValuePattern,
    UIA_CONTROLTYPE_ID, UIA_ValuePatternId,
};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
use zeroframe_core::{Point, Rect, UiElement};

use crate::{PlatformError, Result};

/// Inspect UI elements for a target window (or foreground window / specific screen point)
/// using a bounded BFS over the UI Automation Control View tree.
pub fn inspect_window_or_point(
    hwnd_raw: Option<isize>,
    at: Option<Point>,
    max_elements: usize,
) -> Result<Vec<UiElement>> {
    let max_elements = max_elements.clamp(1, 256);
    unsafe {
        // Ignore RPC_E_CHANGED_MODE if COM is already initialized on this thread.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);

        let uia: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).map_err(|e| {
                PlatformError::CaptureFailed(format!("CoCreateInstance(CUIAutomation) failed: {e}"))
            })?;

        let root: IUIAutomationElement = if let Some(pt) = at {
            uia.ElementFromPoint(POINT {
                x: pt.x.round() as i32,
                y: pt.y.round() as i32,
            })
            .map_err(|e| PlatformError::CaptureFailed(format!("ElementFromPoint failed: {e}")))?
        } else {
            let hwnd = match hwnd_raw {
                Some(raw) if raw != 0 => HWND(raw as *mut _),
                _ => GetForegroundWindow(),
            };
            if hwnd.0.is_null() {
                return Ok(Vec::new());
            }
            uia.ElementFromHandle(hwnd).map_err(|e| {
                PlatformError::CaptureFailed(format!("ElementFromHandle failed: {e}"))
            })?
        };

        let walker = uia.ControlViewWalker().map_err(|e| {
            PlatformError::CaptureFailed(format!("ControlViewWalker failed: {e}"))
        })?;

        let max_depth: u32 = if at.is_some() { 3 } else { 6 };
        let mut queue: VecDeque<(IUIAutomationElement, u32)> = VecDeque::with_capacity(64);
        queue.push_back((root, 0));

        let mut out: Vec<UiElement> = Vec::new();
        while let Some((el, depth)) = queue.pop_front() {
            if out.len() >= max_elements {
                break;
            }

            if let Some(ui) = extract_element(&el, out.len() + 1) {
                out.push(ui);
            }

            if depth < max_depth && queue.len() < 512 {
                if let Ok(mut child) = walker.GetFirstChildElement(&el) {
                    loop {
                        let next_sibling = walker.GetNextSiblingElement(&child);
                        queue.push_back((child, depth + 1));
                        if queue.len() >= 512 {
                            break;
                        }
                        match next_sibling {
                            Ok(sib) => child = sib,
                            Err(_) => break,
                        }
                    }
                }
            }
        }

        Ok(out)
    }
}

unsafe fn extract_element(el: &IUIAutomationElement, id: usize) -> Option<UiElement> {
    let rect = unsafe { el.CurrentBoundingRectangle() }.ok()?;
    let w = (rect.right - rect.left) as f64;
    let h = (rect.bottom - rect.top) as f64;
    if w < 2.0 || h < 2.0 {
        return None;
    }

    let ctrl_type = unsafe { el.CurrentControlType() }
        .map(control_type_name)
        .unwrap_or("Unknown")
        .to_string();
    let label = unsafe { el.CurrentName() }
        .map(|b| b.to_string())
        .unwrap_or_default();
    let enabled = unsafe { el.CurrentIsEnabled() }
        .map(|b| b.as_bool())
        .unwrap_or(true);
    let focused = unsafe { el.CurrentHasKeyboardFocus() }
        .map(|b| b.as_bool())
        .unwrap_or(false);

    let value = unsafe { el.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }
        .ok()
        .and_then(|pat| unsafe { pat.CurrentValue() }.ok())
        .map(|b| {
            let s = b.to_string();
            if s.chars().count() > 200 {
                s.chars().take(200).collect()
            } else {
                s
            }
        })
        .filter(|s| !s.is_empty());

    Some(UiElement {
        id,
        role: ctrl_type,
        label,
        value,
        bounds: Rect::new(rect.left as f64, rect.top as f64, w, h),
        enabled,
        focused,
    })
}

fn control_type_name(id: UIA_CONTROLTYPE_ID) -> &'static str {
    match id.0 {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        _ => "Control",
    }
}
