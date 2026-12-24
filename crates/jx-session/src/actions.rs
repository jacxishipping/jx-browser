//! Input actions executed through CDP: click, type, keys, scroll, select.
//!
//! Every action first verifies the element exists, is visible and (where
//! applicable) enabled. Mouse clicks scroll the element into view, hit-test
//! the center point, and dispatch real input events, so pages react exactly
//! as they do for a human.

use jx_cdp::CdpConnection;
use jx_core::{ErrorKind, JxError, JxResult};
use jx_dom::snapshot::{focus_element, scroll_into_view_center};
use serde_json::{json, Value};

/// Map a key name ("Enter", "Tab", "a") to (key, code, vk, text).
fn key_info(key: &str) -> (String, String, i64, Option<String>) {
    let named: &[(&str, &str, i64)] = &[
        ("Enter", "Enter", 13),
        ("Tab", "Tab", 9),
        ("Escape", "Escape", 27),
        ("Backspace", "Backspace", 8),
        ("Delete", "Delete", 46),
        ("ArrowUp", "ArrowUp", 38),
        ("ArrowDown", "ArrowDown", 40),
        ("ArrowLeft", "ArrowLeft", 37),
        ("ArrowRight", "ArrowRight", 39),
        ("Home", "Home", 36),
        ("End", "End", 35),
        ("PageUp", "PageUp", 33),
        ("PageDown", "PageDown", 34),
        ("Space", " ", 32),
    ];
    if let Some((k, code, vk)) = named.iter().find(|(k, _, _)| *k == key) {
        let text = match *k {
            "Enter" => Some("\r".to_string()),
            "Tab" => None,
            "Space" => Some(" ".to_string()),
            _ => None,
        };
        return (k.to_string(), code.to_string(), *vk, text);
    }
    let upper = key.to_uppercase();
    let vk = upper.chars().next().map(|c| c as i64).unwrap_or(0);
    (
        key.to_string(),
        format!("Key{upper}"),
        vk,
        Some(key.to_string()),
    )
}

/// The (down, up) CDP events for one key press.
fn key_events(key: &str) -> Vec<Value> {
    let (k, code, vk, text) = key_info(key);
    let mut down = json!({
        "type": "keyDown", "key": k, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk
    });
    if let Some(t) = &text {
        down["text"] = json!(t);
        // Enter in a form needs the keypress event Chromium synthesizes from text.
        down["unmodifiedText"] = json!(t);
    }
    let up = json!({
        "type": "keyUp", "key": k, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk
    });
    vec![down, up]
}

/// Press one key (down + up) outside of text input.
pub fn press_key(conn: &mut CdpConnection, key: &str) -> JxResult<()> {
    let events = key_events(key);
    let commands: Vec<(&str, Value)> = events
        .into_iter()
        .map(|params| ("Input.dispatchKeyEvent", params))
        .collect();
    conn.call_many(&commands)?;
    Ok(())
}

/// Insert text into the focused element as an agent would (fast, no per-char keys).
pub fn type_text(conn: &mut CdpConnection, text: &str) -> JxResult<()> {
    conn.call("Input.insertText", json!({ "text": text }))?;
    Ok(())
}

/// Type into an element: focus it, optionally clear it, then insert text.
pub fn fill(
    conn: &mut CdpConnection,
    selector: &str,
    text: &str,
    clear_first: bool,
) -> JxResult<()> {
    focus_element(conn, selector)?;
    // The whole edit sequence is pipelined: Chromium applies the commands in
    // order, so select-all, delete and insert need one wait, not five.
    let mut commands: Vec<(&str, Value)> = Vec::new();
    if clear_first {
        // Select all + delete works for inputs, textareas and contenteditable.
        // CDP modifiers: Alt=1, Ctrl=2, Meta=4, Shift=8. macOS uses Cmd (Meta).
        // `commands` performs the editing action natively, so this does not
        // depend on the platform's select-all shortcut (Ctrl+A vs Cmd+A).
        let select_all = if cfg!(target_os = "macos") { 4 } else { 2 };
        commands.push(("Input.dispatchKeyEvent", json!({ "type": "keyDown", "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": select_all, "commands": ["selectAll"] })));
        commands.push(("Input.dispatchKeyEvent", json!({ "type": "keyUp", "key": "a", "code": "KeyA", "windowsVirtualKeyCode": 65, "modifiers": select_all })));
        for params in key_events("Backspace") {
            commands.push(("Input.dispatchKeyEvent", params));
        }
    }
    commands.push(("Input.insertText", json!({ "text": text })));
    conn.call_many(&commands)?;
    Ok(())
}

/// Mouse click at viewport coordinates.
pub fn click_at(
    conn: &mut CdpConnection,
    x: f64,
    y: f64,
    button: &str,
    click_count: u32,
) -> JxResult<()> {
    let button_mask = match button {
        "right" => 2,
        "middle" => 4,
        _ => 1,
    };
    // Move + press/release are pipelined in one wait; Chromium still
    // dispatches them to the page in order.
    let mut commands: Vec<(&str, Value)> = vec![(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y }),
    )];
    for i in 0..click_count {
        commands.push((
            "Input.dispatchMouseEvent",
            json!({ "type": "mousePressed", "x": x, "y": y, "button": button, "buttons": button_mask, "clickCount": i + 1 }),
        ));
        commands.push((
            "Input.dispatchMouseEvent",
            json!({ "type": "mouseReleased", "x": x, "y": y, "button": button, "buttons": 0, "clickCount": i + 1 }),
        ));
    }
    conn.call_many(&commands)?;
    Ok(())
}

/// Click an element by CSS selector, scrolling it into view first.
/// Errors when the selector matches nothing or the element is not visible.
pub fn click(
    conn: &mut CdpConnection,
    selector: &str,
    button: &str,
    click_count: u32,
) -> JxResult<()> {
    let (x, y) = scroll_into_view_center(conn, selector)?;
    click_at(conn, x, y, button, click_count)
}

/// Hover an element (mouse move to its center).
pub fn hover(conn: &mut CdpConnection, selector: &str) -> JxResult<()> {
    let (x, y) = scroll_into_view_center(conn, selector)?;
    conn.call(
        "Input.dispatchMouseEvent",
        json!({ "type": "mouseMoved", "x": x, "y": y }),
    )?;
    Ok(())
}

/// Scroll: with a selector, scrolls it into view; without, scrolls the
/// window by `dy` pixels (positive = down).
pub fn scroll(conn: &mut CdpConnection, selector: Option<&str>, dx: f64, dy: f64) -> JxResult<()> {
    match selector {
        Some(sel) => {
            scroll_into_view_center(conn, sel)?;
            Ok(())
        }
        None => {
            let v = jx_dom::dom::evaluate(
                conn,
                &format!("(() => {{ window.scrollBy({dx}, {dy}); return [window.scrollX, window.scrollY]; }})()"),
            )?;
            if v.as_array().map(|a| a.len()) != Some(2) {
                return Err(JxError::new(
                    ErrorKind::Protocol,
                    "scroll did not return coordinates",
                ));
            }
            Ok(())
        }
    }
}

/// Select an option of a `<select>` by value or label, dispatching change events.
pub fn select_option(conn: &mut CdpConnection, selector: &str, value: &str) -> JxResult<()> {
    let sel = serde_json::to_string(selector)?;
    let val = serde_json::to_string(value)?;
    let expr = format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el || el.tagName !== 'SELECT') return {{ ok: false, why: 'not a select' }}; const opt = Array.from(el.options).find(o => o.value === {val} || (o.label || o.text) === {val}); if (!opt) return {{ ok: false, why: 'no such option' }}; el.value = opt.value; el.dispatchEvent(new Event('input', {{ bubbles: true }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return {{ ok: true, value: opt.value }}; }})()"
    );
    let v = jx_dom::dom::evaluate(conn, &expr)?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(JxError::new(
            ErrorKind::ElementNotFound,
            format!(
                "could not select {value:?} in {selector}: {}",
                v.get("why").and_then(Value::as_str).unwrap_or("unknown")
            ),
        ));
    }
    Ok(())
}

/// Set a checkbox/radio's checked state, dispatching change events.
pub fn set_checked(conn: &mut CdpConnection, selector: &str, checked: bool) -> JxResult<()> {
    let sel = serde_json::to_string(selector)?;
    let expr = format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return 'missing'; if (el.checked === {checked}) return 'ok'; el.click(); return el.checked === {checked} ? 'ok' : 'unchanged'; }})()"
    );
    let v = jx_dom::dom::evaluate(conn, &expr)?;
    match v.as_str() {
        Some("ok") => Ok(()),
        Some(other) => Err(JxError::new(
            ErrorKind::ElementNotFound,
            format!("checkbox {selector}: {other}"),
        )),
        None => Err(JxError::new(
            ErrorKind::Protocol,
            "unexpected checkbox result",
        )),
    }
}
