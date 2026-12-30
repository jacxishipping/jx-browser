//! Input actions executed through CDP: click, type, keys, scroll, select.
//!
//! Every action first verifies the element exists, is visible and (where
//! applicable) enabled. Mouse clicks scroll the element into view, hit-test
//! the center point, and dispatch real input events, so pages react exactly
//! as they do for a human.

use jx_cdp::CdpConnection;
use jx_core::{ErrorKind, JxError, JxResult};
use jx_dom::dom::DEEP_JS;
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

/// The (down, up) CDP events for one key press. Chords
/// ("Control+C", "Shift+Tab", "Meta+V") set the CDP modifiers
/// bitmask (Alt=1, Control=2, Meta=4, Shift=8); text is only sent
/// for unmodified/shifted printable keys, never for ctrl/meta/alt
/// chords (Chromium rejects multi-char `text` and would type the
/// letter instead of invoking the shortcut).
fn key_events(key: &str) -> Vec<Value> {
    let mut modifiers = 0i64;
    let mut main = key;
    if key.contains('+') {
        let parts: Vec<&str> = key.split('+').collect();
        if let Some((last, mods)) = parts.split_last() {
            let mut ok = !last.is_empty();
            for m in mods {
                match *m {
                    "Alt" => modifiers |= 1,
                    "Control" | "Ctrl" => modifiers |= 2,
                    "Meta" | "Command" | "Cmd" => modifiers |= 4,
                    "Shift" => modifiers |= 8,
                    _ => ok = false,
                }
            }
            if ok && modifiers != 0 {
                main = last;
            } else {
                modifiers = 0;
            }
        }
    }
    let (k, code, vk, text) = key_info(main);
    let text = if modifiers & 0b0111 != 0 {
        None
    } else if modifiers & 8 != 0 && main.chars().count() == 1 {
        Some(main.to_uppercase())
    } else {
        text
    };
    let mut down = json!({
        "type": "keyDown", "key": k, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk
    });
    if modifiers != 0 {
        down["modifiers"] = json!(modifiers);
    }
    if let Some(t) = &text {
        down["text"] = json!(t);
        // Enter in a form needs the keypress event Chromium synthesizes from text.
        down["unmodifiedText"] = json!(t);
    }
    let mut up = json!({
        "type": "keyUp", "key": k, "code": code, "windowsVirtualKeyCode": vk, "nativeVirtualKeyCode": vk
    });
    if modifiers != 0 {
        up["modifiers"] = json!(modifiers);
    }
    if modifiers & 4 != 0 {
        // macOS Cmd shortcuts need the Meta key itself held, not just
        // the modifiers bitmask (verified by clipboard fallback
        // silently no-oping on macOS CI with bitmask alone).
        let meta_down = json!({
            "type": "keyDown", "key": "Meta", "code": "MetaLeft",
            "windowsVirtualKeyCode": 91, "nativeVirtualKeyCode": 91,
            "modifiers": modifiers
        });
        let meta_up = json!({
            "type": "keyUp", "key": "Meta", "code": "MetaLeft",
            "windowsVirtualKeyCode": 91, "nativeVirtualKeyCode": 91
        });
        return vec![meta_down, down, up, meta_up];
    }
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
    fill_focused(conn, text, clear_first)
}

/// Edit sequence for an already-focused element (main frame or an
/// iframe focused via `focus_element_in`): optional select-all +
/// delete, then insert text. Keyboard input goes to the focused frame.
pub fn fill_focused(conn: &mut CdpConnection, text: &str, clear_first: bool) -> JxResult<()> {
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
        "(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el || el.tagName !== 'SELECT') return {{ ok: false, why: 'not a select' }}; const opt = Array.from(el.options).find(o => o.value === {val} || (o.label || o.text) === {val}); if (!opt) return {{ ok: false, why: 'no such option' }}; el.value = opt.value; el.dispatchEvent(new Event('input', {{ bubbles: true }})); el.dispatchEvent(new Event('change', {{ bubbles: true }})); return {{ ok: true, value: opt.value }}; }})()"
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
        "(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el) return 'missing'; if (el.checked === {checked}) return 'ok'; el.click(); return el.checked === {checked} ? 'ok' : 'unchanged'; }})()"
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

/// Bounds for one upload: an agent must not be able to point the browser
/// at an unbounded set of local files in a single call.
pub const MAX_UPLOAD_FILES: usize = 32;
pub const MAX_UPLOAD_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_UPLOAD_PATH_CHARS: usize = 4096;

/// Validate upload paths and return canonical absolute paths for CDP.
/// Every path must exist and be a regular file (symlinks are resolved by
/// canonicalization, so the browser gets the real target). Contents are
/// never read here.
pub fn validate_upload_files(paths: &[String]) -> JxResult<Vec<String>> {
    if paths.is_empty() {
        return Err(JxError::invalid_argument(
            "upload requires at least one file path",
        ));
    }
    if paths.len() > MAX_UPLOAD_FILES {
        return Err(JxError::invalid_argument(format!(
            "upload accepts at most {MAX_UPLOAD_FILES} files, got {}",
            paths.len()
        )));
    }
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if path.is_empty() || path.chars().count() > MAX_UPLOAD_PATH_CHARS {
            return Err(JxError::invalid_argument(
                "upload file path is empty or too long",
            ));
        }
        let canonical = std::fs::canonicalize(path).map_err(|e| {
            JxError::invalid_argument(format!("upload file {path:?} cannot be resolved: {e}"))
        })?;
        let meta = std::fs::metadata(&canonical).map_err(|e| {
            JxError::invalid_argument(format!("upload file {path:?} cannot be stat'ed: {e}"))
        })?;
        if !meta.is_file() {
            return Err(JxError::invalid_argument(format!(
                "upload path {path:?} is not a regular file"
            )));
        }
        if meta.len() > MAX_UPLOAD_FILE_BYTES {
            return Err(JxError::invalid_argument(format!(
                "upload file {path:?} is {} bytes, over the {MAX_UPLOAD_FILE_BYTES} byte cap",
                meta.len()
            )));
        }
        out.push(canonical.to_string_lossy().into_owned());
    }
    Ok(out)
}

/// Set `files` (already validated) on the `<input type=file>` matched by
/// `selector` via `DOM.setFileInputFiles`. The input may be hidden.
/// Errors when the element is not a file input, or when several files are
/// given for an input without `multiple`.
pub fn set_file_input_files(
    conn: &mut CdpConnection,
    selector: &str,
    files: &[String],
) -> JxResult<()> {
    set_file_input_files_in(conn, selector, files, None)
}

/// [`set_file_input_files`] inside a frame's isolated world
/// (`context_id`); the selector is resolved in that frame's document.
pub fn set_file_input_files_in(
    conn: &mut CdpConnection,
    selector: &str,
    files: &[String],
    context_id: Option<i64>,
) -> JxResult<()> {
    let sel = serde_json::to_string(selector)?;
    let v = jx_dom::dom::evaluate_in(
        conn,
        &format!(
            "(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el) return {{ ok: false, why: 'missing' }}; if (el.tagName !== 'INPUT' || el.type !== 'file') return {{ ok: false, why: 'not a file input' }}; return {{ ok: true, multiple: !!el.multiple, disabled: !!el.disabled }}; }})()"
        ),
        context_id,
    )?;
    if v.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err(JxError::new(
            ErrorKind::ElementNotFound,
            format!(
                "cannot upload to {selector}: {}",
                v.get("why").and_then(Value::as_str).unwrap_or("unknown")
            ),
        ));
    }
    if v.get("disabled").and_then(Value::as_bool) == Some(true) {
        return Err(JxError::invalid_argument(format!(
            "file input {selector} is disabled"
        )));
    }
    if files.len() > 1 && v.get("multiple").and_then(Value::as_bool) != Some(true) {
        return Err(JxError::invalid_argument(format!(
            "file input {selector} does not accept multiple files ({} given)",
            files.len()
        )));
    }
    // DOM.setFileInputFiles needs a node reference: take the element's
    // objectId from a by-reference evaluate.
    let mut eval_params = json!({
        "expression": format!("(() => {{ {DEEP_JS} return deepQuery({sel}); }})()"),
        "returnByValue": false,
    });
    if let Some(id) = context_id {
        eval_params["contextId"] = json!(id);
    }
    let result = conn.call("Runtime.evaluate", eval_params)?;
    let object_id = result
        .get("result")
        .and_then(|r| r.get("objectId"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            JxError::new(
                ErrorKind::Protocol,
                "file input evaluate returned no objectId",
            )
        })?
        .to_string();
    conn.call("DOM.enable", json!({}))?;
    conn.call(
        "DOM.setFileInputFiles",
        json!({ "files": files, "objectId": object_id }),
    )?;
    Ok(())
}

/// Drag with real mouse events from one viewport point to another:
/// move, press, stepped moves with the button held (so HTML5 drag and
/// pointer-based sortable lists both see a drag, not a teleport), release.
pub fn drag_at(conn: &mut CdpConnection, from: (f64, f64), to: (f64, f64)) -> JxResult<()> {
    const STEPS: u32 = 12;
    // Not pipelined: Chromium starts an HTML5 drag asynchronously after
    // press + first moves, and a single batch of events can outrun it
    // (verified: pipelined drag produced neither drop nor mouseup).
    let send = |conn: &mut CdpConnection, params: Value| {
        conn.call("Input.dispatchMouseEvent", params).map(|_| ())
    };
    send(
        conn,
        json!({ "type": "mouseMoved", "x": from.0, "y": from.1 }),
    )?;
    send(
        conn,
        json!({ "type": "mousePressed", "x": from.0, "y": from.1, "button": "left", "buttons": 1, "clickCount": 1 }),
    )?;
    std::thread::sleep(std::time::Duration::from_millis(50));
    for i in 1..=STEPS {
        let t = f64::from(i) / f64::from(STEPS);
        send(
            conn,
            json!({
                "type": "mouseMoved",
                "x": from.0 + (to.0 - from.0) * t,
                "y": from.1 + (to.1 - from.1) * t,
                "button": "left",
                "buttons": 1,
            }),
        )?;
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    send(
        conn,
        json!({ "type": "mouseReleased", "x": to.0, "y": to.1, "button": "left", "buttons": 0, "clickCount": 1 }),
    )
}

/// Drag between two elements by selector. Both centres are read in one
/// evaluate after scrolling the target into view, so the coordinates are
/// consistent; errors when either centre ends up outside the viewport
/// (the two elements cannot be on screen together).
pub fn drag_between(conn: &mut CdpConnection, from_sel: &str, to_sel: &str) -> JxResult<()> {
    let from = serde_json::to_string(from_sel)?;
    let to = serde_json::to_string(to_sel)?;
    let v = jx_dom::dom::evaluate(
        conn,
        &format!(
            "(() => {{ {DEEP_JS} const a = deepQuery({from}); const b = deepQuery({to}); if (!a || !b) return null; b.scrollIntoView({{ block: 'center', inline: 'center' }}); const ra = a.getBoundingClientRect(); const rb = b.getBoundingClientRect(); return {{ from: [ra.x + ra.width / 2, ra.y + ra.height / 2], to: [rb.x + rb.width / 2, rb.y + rb.height / 2], vw: window.innerWidth, vh: window.innerHeight }}; }})()"
        ),
    )?;
    let point = |key: &str| -> Option<(f64, f64)> {
        let a = v.get(key)?.as_array()?;
        Some((a.first()?.as_f64()?, a.get(1)?.as_f64()?))
    };
    let (Some(from_xy), Some(to_xy)) = (point("from"), point("to")) else {
        return Err(JxError::new(
            ErrorKind::ElementNotFound,
            "drag source or target no longer in the document",
        ));
    };
    let vw = v.get("vw").and_then(Value::as_f64).unwrap_or(0.0);
    let vh = v.get("vh").and_then(Value::as_f64).unwrap_or(0.0);
    for (label, (x, y)) in [("source", from_xy), ("target", to_xy)] {
        if x < 0.0 || y < 0.0 || x > vw || y > vh {
            return Err(JxError::invalid_argument(format!(
                "drag {label} centre ({x:.0}, {y:.0}) is outside the {vw:.0}x{vh:.0} viewport; source and target must be visible together"
            )));
        }
    }
    drag_at(conn, from_xy, to_xy)
}

#[cfg(test)]
mod upload_tests {
    use super::*;

    #[test]
    fn upload_validation_bounds_and_regular_files() {
        assert!(validate_upload_files(&[]).is_err());
        let many: Vec<String> = (0..=MAX_UPLOAD_FILES)
            .map(|i| format!("/tmp/{i}"))
            .collect();
        assert!(validate_upload_files(&many).is_err());
        assert!(validate_upload_files(&["/definitely/not/here.bin".to_string()]).is_err());
        assert!(
            validate_upload_files(&["/tmp".to_string()]).is_err(),
            "directory"
        );
        let f = std::env::temp_dir().join(format!("jx-upload-unit-{}", std::process::id()));
        std::fs::write(&f, b"hello").unwrap();
        let ok = validate_upload_files(&[f.to_string_lossy().into_owned()]).unwrap();
        assert_eq!(ok.len(), 1);
        assert!(std::path::Path::new(&ok[0]).is_absolute());
        let _ = std::fs::remove_file(&f);
    }
}

#[cfg(test)]
mod tests {
    use super::key_events;

    #[test]
    fn chords_set_modifiers_without_text() {
        let ev = key_events("Control+C");
        assert_eq!(ev[0]["key"], "C");
        assert_eq!(ev[0]["code"], "KeyC");
        assert_eq!(ev[0]["modifiers"], 2);
        assert!(ev[0].get("text").is_none());
        let ev = key_events("Shift+Tab");
        assert_eq!(ev[0]["key"], "Tab");
        assert_eq!(ev[0]["modifiers"], 8);
        let ev = key_events("a");
        assert_eq!(ev[0]["text"], "a");
        assert!(ev[0].get("modifiers").is_none());
        // Unknown modifier: treated as a literal key name, no chord.
        let ev = key_events("Hyper+C");
        assert!(ev[0].get("modifiers").is_none());
    }
}
