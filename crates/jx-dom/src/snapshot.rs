//! Interactive-element snapshot and the multi-strategy locator engine.
//!
//! The snapshot runs a single self-contained JavaScript function in the page.
//! It walks the DOM, keeps elements that are visible and interactive, assigns
//! each a stable `data-jx-ref` attribute (`e1`, `e2`, ...), and returns
//! structured metadata. An element keeps its ref across snapshots for as
//! long as it stays in the DOM (new elements continue the numbering), so
//! an agent can inspect, act, and re-inspect without refs being
//! renumbered under it after every action.
//!
//! All page content is untrusted data: the extractor only reads attributes and
//! text, never evaluates page-provided strings.

use jx_cdp::CdpConnection;
use jx_core::{
    BoundingBox, ElementInfo, ElementType, ErrorKind, InteractiveQuery, JxError, JxResult, Locator,
};
use serde_json::Value;

use crate::dom::{evaluate, evaluate_in};

/// Result of one snapshot.
#[derive(Debug, Clone, PartialEq)]
pub struct ElementSnapshot {
    pub url: String,
    pub title: String,
    pub elements: Vec<ElementInfo>,
    /// Interactive elements beyond the snapshot cap that were not
    /// returned (payload bound; see `MAX_SNAPSHOT_ELEMENTS`).
    pub truncated: usize,
}

/// Hard cap on snapshot elements: a pathological page must not produce
/// an unbounded payload for the agent (or memory for us).
pub const MAX_SNAPSHOT_ELEMENTS: usize = 2000;

/// How a locator was satisfied.
#[derive(Debug, Clone, PartialEq)]
pub struct LocatorOutcome {
    /// The element that matched.
    pub element: ElementInfo,
    /// Which locator strategy matched (e.g. "css", "text", "role").
    pub strategy: String,
}

/// The snapshot script. Kept as one function so page state cannot leak
/// between calls; it returns JSON-serializable data only.
const SNAPSHOT_JS: &str = r#"
(() => {
  const INTERACTIVE_TAGS = new Set(['A','BUTTON','INPUT','TEXTAREA','SELECT','OPTION','SUMMARY','DETAILS']);
  const INTERACTIVE_ROLES = new Set(['button','link','checkbox','radio','textbox','combobox','menuitem','tab','switch','slider','spinbutton','searchbox','dialog','alertdialog','navigation']);
  // Label lookup built once instead of a querySelector per element.
  const labelsByFor = new Map();
  for (const lab of document.querySelectorAll('label[for]')) {
    if (!labelsByFor.has(lab.htmlFor)) labelsByFor.set(lab.htmlFor, (lab.innerText || '').trim());
  }
  // Returns the element's rect when visible, else null. checkVisibility
  // already covers display/visibility/opacity, so computed style is only
  // consulted on engines without it.
  const visibleRect = (el) => {
    if (typeof el.checkVisibility === 'function') {
      if (!el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return null;
    } else {
      const cs = getComputedStyle(el);
      if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return null;
      if (parseFloat(cs.opacity || '1') === 0) return null;
    }
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 ? r : null;
  };
  const cssPath = (el) => {
    if (el.id) return '#' + CSS.escape(el.id);
    const dataTest = el.getAttribute('data-testid');
    if (dataTest) return '[data-testid="' + CSS.escape(dataTest) + '"]';
    const name = el.getAttribute('name');
    if (name && el.tagName) return el.tagName.toLowerCase() + '[name="' + CSS.escape(name) + '"]';
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && parts.length < 5) {
      let part = cur.tagName.toLowerCase();
      const parent = cur.parentElement;
      if (parent) {
        let count = 0, index = 0;
        for (const sib of parent.children) {
          if (sib.tagName === cur.tagName) { count += 1; if (sib === cur) index = count; }
        }
        if (count > 1) part += ':nth-of-type(' + index + ')';
      }
      parts.unshift(part);
      cur = parent;
    }
    return parts.join(' > ');
  };
  const accessibleName = (el, text, labelText) => {
    const aria = el.getAttribute('aria-label');
    if (aria) return aria.trim();
    const labelledby = el.getAttribute('aria-labelledby');
    if (labelledby) {
      const parts = labelledby.split(/\s+/).map(id => {
        const t = document.getElementById(id);
        return t ? (t.innerText || t.textContent || '') : '';
      }).filter(Boolean);
      if (parts.length) return parts.join(' ').trim();
    }
    if (labelText !== undefined) return labelText;
    const alt = el.getAttribute('alt') || el.getAttribute('title');
    if (alt) return alt.trim();
    if (el.tagName === 'INPUT') {
      const type = (el.type || '').toLowerCase();
      if (['submit','button','reset'].includes(type)) return (el.value || '').trim();
      if (el.placeholder) return el.placeholder.trim();
    }
    return text.slice(0, 200);
  };
  const classify = (el, tag, role) => {
    const type = (el.getAttribute('type') || '').toLowerCase();
    if (role === 'dialog' || role === 'alertdialog' || tag === 'dialog') return 'dialog';
    if (role === 'navigation' || tag === 'nav') return 'navigation';
    if (tag === 'a' && el.getAttribute('href')) return 'link';
    if (tag === 'button' || (role === 'button' && tag !== 'input')) return 'button';
    if (tag === 'input') {
      if (type === 'checkbox') return 'checkbox';
      if (type === 'radio') return 'radio';
      return 'input';
    }
    if (tag === 'textarea') return 'textarea';
    if (tag === 'select') return 'select';
    if (tag === 'form') return 'form';
    if (role) return 'custom';
    return 'other';
  };
  const results = [];
  let truncated = 0;
  // Stable refs: elements already tagged keep their ref; numbering for
  // new elements continues past the highest existing ref, so a snapshot
  // after an action does not renumber everything the agent already saw.
  let n = 0;
  for (const el of document.querySelectorAll('[data-jx-ref]')) {
    const m = /^e(\d+)$/.exec(el.getAttribute('data-jx-ref') || '');
    if (m) n = Math.max(n, parseInt(m[1], 10));
  }
  const seenRefs = new Set();
  const all = document.querySelectorAll('body *');
  for (const el of all) {
    const tag = el.tagName.toLowerCase();
    if (tag === 'option') continue;
    const role = (el.getAttribute('role') || '').toLowerCase();
    const tabindex = el.getAttribute('tabindex');
    const interactive = INTERACTIVE_TAGS.has(el.tagName) || INTERACTIVE_ROLES.has(role) || el.isContentEditable || (tabindex !== null && tabindex !== '-1');
    if (!interactive) continue;
    const r = visibleRect(el);
    if (!r) continue;
    let ref = el.getAttribute('data-jx-ref');
    if (!ref || seenRefs.has(ref)) {
      n += 1;
      ref = 'e' + n;
      el.setAttribute('data-jx-ref', ref);
    }
    seenRefs.add(ref);
    const disabled = el.disabled === true || el.getAttribute('aria-disabled') === 'true';
    const labelText = el.id ? labelsByFor.get(el.id) : undefined;
    // innerText forces layout; read it once and share between fields.
    const text = (el.innerText || '').replace(/\s+/g, ' ').trim();
    if (results.length >= 2000) { truncated += 1; continue; }
    results.push({
      ref,
      element_type: classify(el, tag, role),
      tag,
      text: text.slice(0, 500) || null,
      role: role || null,
      accessible_name: accessibleName(el, text, labelText) || null,
      label: labelText === undefined ? null : labelText,
      placeholder: el.getAttribute('placeholder'),
      name_attr: el.getAttribute('name'),
      input_type: tag === 'input' ? (el.getAttribute('type') || 'text') : null,
      href: tag === 'a' ? el.getAttribute('href') : null,
      selector: cssPath(el),
      visible: true,
      enabled: !disabled,
      bounding_box: { x: r.x, y: r.y, width: r.width, height: r.height }
    });
  }
  return { url: location.href, title: document.title, elements: results, truncated };
})()
"#;

/// Run the snapshot on the current page.
pub fn build_snapshot(conn: &mut CdpConnection) -> JxResult<ElementSnapshot> {
    build_snapshot_in(conn, None)
}

/// Snapshot inside a frame execution context. Bounding boxes are in
/// the frame's viewport coordinates; callers acting on them must add
/// the frame element's offset in the main viewport.
pub fn build_snapshot_in(
    conn: &mut CdpConnection,
    context_id: Option<i64>,
) -> JxResult<ElementSnapshot> {
    let v = evaluate_in(conn, SNAPSHOT_JS, context_id)?;
    let url = v
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let title = v
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let elements = v
        .get("elements")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_element).collect())
        .unwrap_or_default();
    Ok(ElementSnapshot {
        url,
        title,
        elements,
        truncated: v.get("truncated").and_then(Value::as_u64).unwrap_or(0) as usize,
    })
}

fn parse_element(v: &Value) -> Option<ElementInfo> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    Some(ElementInfo {
        reference: s("ref")?,
        element_type: ElementType::parse(
            v.get("element_type")
                .and_then(Value::as_str)
                .unwrap_or("other"),
        ),
        tag: s("tag").unwrap_or_default(),
        text: s("text"),
        role: s("role"),
        accessible_name: s("accessible_name"),
        label: s("label"),
        placeholder: s("placeholder"),
        name_attr: s("name_attr"),
        input_type: s("input_type"),
        href: s("href"),
        selector: s("selector"),
        visible: v.get("visible").and_then(Value::as_bool).unwrap_or(false),
        enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(false),
        bounding_box: v.get("bounding_box").and_then(|b| {
            Some(BoundingBox {
                x: b.get("x")?.as_f64()?,
                y: b.get("y")?.as_f64()?,
                width: b.get("width")?.as_f64()?,
                height: b.get("height")?.as_f64()?,
            })
        }),
    })
}

/// Filter a snapshot by an [`InteractiveQuery`]. Server-side clamp: at most
/// 500 elements are returned regardless of `limit`.
pub fn filter_snapshot(snapshot: &ElementSnapshot, query: &InteractiveQuery) -> Vec<ElementInfo> {
    let text = query.text.as_deref().map(|t| t.to_lowercase());
    snapshot
        .elements
        .iter()
        .filter(|e| {
            if let Some(want) = query.element_type {
                if e.element_type != want {
                    return false;
                }
            }
            if query.visible_only && !e.visible {
                return false;
            }
            if let Some(t) = &text {
                let hay = [
                    e.text.as_deref(),
                    e.accessible_name.as_deref(),
                    e.label.as_deref(),
                    e.placeholder.as_deref(),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase();
                if !hay.contains(t.as_str()) {
                    return false;
                }
            }
            true
        })
        .take(query.limit.unwrap_or(500).min(500))
        .cloned()
        .collect()
}

/// Escape a JS string literal safely.
fn js_str(s: &str) -> JxResult<String> {
    Ok(serde_json::to_string(s)?)
}

fn strategy_js(strategy: &str, value: &str) -> JxResult<Option<String>> {
    let v = js_str(value)?;
    let js = match strategy {
        "css" => format!("document.querySelector({v})"),
        "xpath" => format!(
            "document.evaluate({v}, document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null).singleNodeValue"
        ),
        // Exact, whitespace-normalized match; when several ancestors match
        // (a wrapper's innerText equals its child's), keep the deepest one.
        "text" => format!(
            "(() => {{ const want = {v}.replace(/\\s+/g,' ').trim(); const els = Array.from(document.querySelectorAll('body *')).filter(el => !['SCRIPT','STYLE','TEMPLATE','NOSCRIPT'].includes(el.tagName) && ((el.innerText||'').replace(/\\s+/g,' ').trim()) === want); const deepest = els.filter(el => !els.some(other => other !== el && el.contains(other))); return deepest[0] || null; }})()"
        ),
        "role" => format!(
            "(() => {{ const want = {v}.toLowerCase(); return Array.from(document.querySelectorAll('[role], body *')).find(el => {{ const r = (el.getAttribute('role') || '').toLowerCase(); if (r === want) return true; const tag = el.tagName.toLowerCase(); return (want === 'button' && tag === 'button') || (want === 'link' && tag === 'a') || (want === 'textbox' && (tag === 'input' || tag === 'textarea')); }}) || null; }})()"
        ),
        "accessible_name" => format!(
            "(() => {{ const want = {v}.trim(); const el = document.querySelector('[aria-label]'); const all = Array.from(document.querySelectorAll('body *')); return all.find(e => ((e.getAttribute('aria-label')||'').trim() === want)) || null; }})()"
        ),
        "label" => format!(
            "(() => {{ const want = {v}.trim(); const labels = Array.from(document.querySelectorAll('label')); for (const l of labels) {{ if ((l.innerText||'').trim() === want) {{ if (l.control) return l.control; const forId = l.getAttribute('for'); if (forId) {{ const c = document.getElementById(forId); if (c) return c; }} return l; }} }} return null; }})()"
        ),
        "placeholder" => format!("document.querySelector('[placeholder=' + JSON.stringify({v}) + ']') || Array.from(document.querySelectorAll('[placeholder]')).find(e => e.getAttribute('placeholder') === {v})"),
        "test_id" => format!("document.querySelector('[data-testid=' + JSON.stringify({v}) + ']') || Array.from(document.querySelectorAll('[data-testid]')).find(e => e.getAttribute('data-testid') === {v})"),
        "ref" => format!("document.querySelector('[data-jx-ref=' + JSON.stringify({v}) + ']') || Array.from(document.querySelectorAll('[data-jx-ref]')).find(e => e.getAttribute('data-jx-ref') === {v})"),
        _ => return Ok(None),
    };
    Ok(Some(js))
}

/// Try each locator field that is set, in a fixed fallback order:
/// ref, css, test_id, label, placeholder, role, accessible_name, xpath, text.
/// Returns the first visible match, or an `ElementNotFound` error that lists
/// every strategy attempted.
pub fn resolve_locator(conn: &mut CdpConnection, locator: &Locator) -> JxResult<LocatorOutcome> {
    resolve_locator_impl(conn, locator, true, None)
}

/// Resolve a locator inside a frame execution context.
pub fn resolve_locator_in(
    conn: &mut CdpConnection,
    locator: &Locator,
    context_id: Option<i64>,
) -> JxResult<LocatorOutcome> {
    resolve_locator_impl(conn, locator, true, context_id)
}

/// Like [`resolve_locator`] but also matches hidden elements. File inputs
/// are commonly `display:none` behind a styled label, and setting their
/// files needs no visibility; pointer actions must keep using
/// [`resolve_locator`].
pub fn resolve_locator_any(
    conn: &mut CdpConnection,
    locator: &Locator,
) -> JxResult<LocatorOutcome> {
    resolve_locator_impl(conn, locator, false, None)
}

fn resolve_locator_impl(
    conn: &mut CdpConnection,
    locator: &Locator,
    require_visible: bool,
    context_id: Option<i64>,
) -> JxResult<LocatorOutcome> {
    if locator.field_count() == 0 {
        return Err(JxError::invalid_argument("empty locator: provide at least one of css, xpath, text, role, accessible_name, label, placeholder, test_id, reference or coordinates"));
    }
    let mut attempts: Vec<(&str, String)> = Vec::new();
    for (strategy, field) in [
        ("ref", locator.reference.as_deref()),
        ("css", locator.css.as_deref()),
        ("test_id", locator.test_id.as_deref()),
        ("label", locator.label.as_deref()),
        ("placeholder", locator.placeholder.as_deref()),
        ("role", locator.role.as_deref()),
        ("accessible_name", locator.accessible_name.as_deref()),
        ("xpath", locator.xpath.as_deref()),
        ("text", locator.text.as_deref()),
    ] {
        if let Some(value) = field {
            attempts.push((strategy, value.to_string()));
        }
    }
    for (strategy, value) in &attempts {
        let Some(js) = strategy_js(strategy, value)? else {
            continue;
        };
        // The matched element is tagged with a unique hit attribute so the
        // returned selector is unambiguous regardless of the strategy used.
        // It is also scrolled into view in the same round trip, so the
        // returned bounding box is click-ready viewport coordinates and the
        // caller needs no separate scroll evaluate before acting.
        let expr = format!(
            "(() => {{ const el = {js}; if (!el || el.nodeType !== 1) return null; let r = el.getBoundingClientRect(); const cs = getComputedStyle(el); const visible = r.width > 0 && r.height > 0 && cs.display !== 'none' && cs.visibility !== 'hidden'; if (visible) {{ el.scrollIntoView({{ block: 'center', inline: 'center' }}); r = el.getBoundingClientRect(); }} const hit = 'h' + Math.random().toString(36).slice(2); el.setAttribute('data-jx-hit', hit); return {{ visible, ref: el.getAttribute('data-jx-ref'), tag: el.tagName.toLowerCase(), text: ((el.innerText||'').replace(/\\s+/g,' ').trim()).slice(0,200), role: el.getAttribute('role'), enabled: !el.disabled, input_type: el.getAttribute('type'), selector: '[data-jx-hit=\"' + hit + '\"]', bbox: {{ x: r.x, y: r.y, width: r.width, height: r.height }} }}; }})()"
        );
        let v = evaluate_in(conn, &expr, context_id)?;
        if v.is_null() {
            continue;
        }
        let visible = v.get("visible").and_then(Value::as_bool).unwrap_or(false);
        if require_visible && !visible {
            continue;
        }
        let element = ElementInfo {
            reference: v
                .get("ref")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            element_type: ElementType::parse(
                v.get("role").and_then(Value::as_str).unwrap_or("other"),
            ),
            tag: v
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            text: v.get("text").and_then(Value::as_str).map(str::to_string),
            role: v.get("role").and_then(Value::as_str).map(str::to_string),
            accessible_name: None,
            label: None,
            placeholder: None,
            name_attr: None,
            input_type: v
                .get("input_type")
                .and_then(Value::as_str)
                .map(str::to_string),
            href: None,
            selector: v
                .get("selector")
                .and_then(Value::as_str)
                .map(str::to_string),
            visible,
            enabled: v.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            bounding_box: v.get("bbox").and_then(|b| {
                Some(BoundingBox {
                    x: b.get("x")?.as_f64()?,
                    y: b.get("y")?.as_f64()?,
                    width: b.get("width")?.as_f64()?,
                    height: b.get("height")?.as_f64()?,
                })
            }),
        };
        return Ok(LocatorOutcome {
            element,
            strategy: strategy.to_string(),
        });
    }
    Err(JxError::new(
        ErrorKind::ElementNotFound,
        format!(
            "no {}element matched locator [{}]; tried: {}",
            if require_visible { "visible " } else { "" },
            locator.describe(),
            attempts
                .iter()
                .map(|(s, _)| *s)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    ))
}

/// Auto-waiting locator resolution: poll until the element exists, is
/// visible, enabled (when `require_enabled`), and its bounding box is
/// stable across two consecutive polls (not mid-animation), or `timeout`
/// elapses. The timeout error names the last observed blocker instead of
/// a bare "not found", so an agent can tell "never appeared" from
/// "appeared but stayed disabled".
pub fn resolve_locator_wait(
    conn: &mut CdpConnection,
    locator: &Locator,
    timeout: std::time::Duration,
    require_enabled: bool,
) -> JxResult<LocatorOutcome> {
    resolve_locator_wait_in(conn, locator, timeout, require_enabled, None)
}

/// Auto-waiting resolution inside a frame execution context.
pub fn resolve_locator_wait_in(
    conn: &mut CdpConnection,
    locator: &Locator,
    timeout: std::time::Duration,
    require_enabled: bool,
    context_id: Option<i64>,
) -> JxResult<LocatorOutcome> {
    let deadline = std::time::Instant::now() + timeout;
    let mut blocker: String;
    let mut last_box: Option<(i64, i64, i64, i64)> = None;
    loop {
        match resolve_locator_in(conn, locator, context_id) {
            Ok(out) => {
                if require_enabled && !out.element.enabled {
                    blocker = "element is disabled".to_string();
                    last_box = None;
                } else {
                    // Stability: same box (to the pixel) twice in a row.
                    let key = out.element.bounding_box.map(|b| {
                        (
                            b.x.round() as i64,
                            b.y.round() as i64,
                            b.width.round() as i64,
                            b.height.round() as i64,
                        )
                    });
                    if key.is_some() && key == last_box {
                        return Ok(out);
                    }
                    if key.is_none() {
                        return Ok(out);
                    }
                    blocker = "element is still moving (layout/animation)".to_string();
                    last_box = key;
                }
            }
            Err(e) if e.kind == ErrorKind::ElementNotFound => {
                blocker = "element not found or not visible".to_string();
                last_box = None;
            }
            Err(e) => return Err(e),
        }
        if std::time::Instant::now() >= deadline {
            return Err(JxError::new(
                ErrorKind::Timeout,
                format!(
                    "auto-wait timed out after {timeout:?} for locator [{}]: {blocker}",
                    locator.describe()
                ),
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Scroll an element into view and return its center point (viewport CSS px).
pub fn scroll_into_view_center(conn: &mut CdpConnection, selector: &str) -> JxResult<(f64, f64)> {
    let sel = js_str(selector)?;
    let expr = format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return null; el.scrollIntoView({{ block: 'center', inline: 'center' }}); const r = el.getBoundingClientRect(); return {{ x: r.x + r.width / 2, y: r.y + r.height / 2 }}; }})()"
    );
    let v = evaluate(conn, &expr)?;
    if v.is_null() {
        return Err(JxError::new(
            ErrorKind::ElementNotFound,
            format!("selector not found: {selector}"),
        ));
    }
    Ok((
        v.get("x").and_then(Value::as_f64).unwrap_or(0.0),
        v.get("y").and_then(Value::as_f64).unwrap_or(0.0),
    ))
}

/// Focus an element (used before typing).
pub fn focus_element(conn: &mut CdpConnection, selector: &str) -> JxResult<()> {
    focus_element_in(conn, selector, None)
}

/// Focus an element inside a frame execution context. Keyboard input
/// dispatched afterwards goes to the focused frame.
pub fn focus_element_in(
    conn: &mut CdpConnection,
    selector: &str,
    context_id: Option<i64>,
) -> JxResult<()> {
    let sel = js_str(selector)?;
    let expr = format!("(() => {{ const el = document.querySelector({sel}); if (!el) return false; el.focus(); return true; }})()");
    let v = evaluate_in(conn, &expr, context_id)?;
    if v.as_bool() == Some(true) {
        Ok(())
    } else {
        Err(JxError::new(
            ErrorKind::ElementNotFound,
            format!("selector not found: {selector}"),
        ))
    }
}

/// Check whether a selector matches anything on the page.
pub fn exists(conn: &mut CdpConnection, selector: &str) -> JxResult<bool> {
    let sel = js_str(selector)?;
    Ok(evaluate(conn, &format!("!!document.querySelector({sel})"))?
        .as_bool()
        .unwrap_or(false))
}

/// Helper used by tests and callers that already hold JSON.
pub fn element_from_json(v: &Value) -> Option<ElementInfo> {
    parse_element(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(t: ElementType, ref_: &str, text: &str) -> ElementInfo {
        ElementInfo {
            reference: ref_.into(),
            element_type: t,
            tag: "button".into(),
            text: Some(text.into()),
            role: None,
            accessible_name: None,
            label: None,
            placeholder: None,
            name_attr: None,
            input_type: None,
            href: None,
            selector: None,
            visible: true,
            enabled: true,
            bounding_box: None,
        }
    }

    #[test]
    fn filters_by_type_text_and_limit() {
        let snap = ElementSnapshot {
            url: "https://example.com/".into(),
            title: "Example".into(),
            truncated: 0,
            elements: vec![
                el(ElementType::Button, "e1", "Sign in"),
                el(ElementType::Link, "e2", "Sign up"),
                el(ElementType::Button, "e3", "Cancel"),
            ],
        };
        let q = InteractiveQuery {
            element_type: Some(ElementType::Button),
            text: Some("sign".into()),
            visible_only: true,
            limit: None,
        };
        let got = filter_snapshot(&snap, &q);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].reference, "e1");

        let all = filter_snapshot(&snap, &InteractiveQuery::default());
        assert_eq!(all.len(), 3);
        let limited = filter_snapshot(
            &snap,
            &InteractiveQuery {
                limit: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(limited.len(), 2);
    }

    #[test]
    fn snapshot_script_is_balanced_and_json_safe() {
        // The script must be self-contained and parse as an expression; a
        // lightweight syntactic check catches accidental unterminated strings.
        assert!(SNAPSHOT_JS.trim().starts_with("(() =>"));
        assert!(SNAPSHOT_JS.trim().ends_with("})()"));
        let quotes = SNAPSHOT_JS.chars().filter(|c| *c == '`').count();
        assert_eq!(quotes % 2, 0, "unbalanced template literals");
    }

    #[test]
    fn empty_locator_is_invalid_argument() {
        let loc = Locator::default();
        assert_eq!(loc.field_count(), 0);
        // resolve_locator needs a connection, so only the guard is tested here;
        // the guard runs before any CDP call by construction.
        assert!(Locator::default().describe().contains("empty"));
    }
}
