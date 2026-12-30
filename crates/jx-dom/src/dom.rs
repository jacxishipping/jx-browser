//! Low-level DOM reads through `Runtime.evaluate`.

use jx_cdp::CdpConnection;
use jx_core::{ErrorKind, JxError, JxResult};
use serde_json::{json, Value};

/// Shared in-page helpers for composed-tree (shadow DOM) traversal.
///
/// Open shadow roots are pierced recursively (nested included); closed
/// shadow roots are inaccessible by platform design (`el.shadowRoot` is
/// null) and stay invisible to every surface built on these helpers —
/// that is documented behavior, not a silent gap. Every walk is bounded:
/// shadow depth at most 10, element count by the caller's `limit`, so a
/// pathological component tree cannot make a snapshot or locator scan
/// unbounded. Embed inside an IIFE; defines `deepAll`, `deepQueryAll`,
/// `deepQuery`, `deepText`, `composedContains`, `closestComposed`, and
/// `byIdInRoot`.
pub const DEEP_JS: &str = r#"
  const __jxMaxShadowDepth = 10;
  const deepAll = (limit) => {
    const out = [];
    const walk = (node, depth) => {
      for (const child of node.children || []) {
        if (out.length >= limit) return;
        out.push(child);
        if (child.shadowRoot && depth < __jxMaxShadowDepth) walk(child.shadowRoot, depth + 1);
        walk(child, depth);
      }
    };
    if (document.body) walk(document.body, 0);
    return out;
  };
  const deepQueryAll = (sel) => {
    // One traversal: shadow roots to query and, if needed, the
    // composed-order index (this used to walk the tree twice).
    const all = deepAll(20000);
    const roots = [document];
    for (const el of all) if (el.shadowRoot) roots.push(el.shadowRoot);
    const found = [];
    for (const root of roots) {
      for (const el of root.querySelectorAll(sel)) {
        found.push(el);
        if (found.length >= 1000) break;
      }
      if (found.length >= 1000) break;
    }
    if (found.length > 1 && roots.length > 1) {
      const order = new Map(all.map((el, i) => [el, i]));
      found.sort((a, b) => (order.has(a) ? order.get(a) : 1e9) - (order.has(b) ? order.get(b) : 1e9));
    }
    return found;
  };
  const deepQuery = (sel) => deepQueryAll(sel)[0] || null;
  const deepText = (rootEl, maxChars) => {
    const cap = maxChars || 4000000;
    let out = '';
    let visited = 0;
    const walk = (node, depth) => {
      if (out.length >= cap || visited >= 50000) return;
      visited += 1;
      if (node.nodeType === 3) { out += node.nodeValue + ' '; return; }
      if (node.nodeType !== 1 && node.nodeType !== 11) return;
      const tag = node.tagName || '';
      if (['SCRIPT','STYLE','TEMPLATE','NOSCRIPT','HEAD','TITLE','META','LINK'].includes(tag)) return;
      if (node.nodeType === 1 && typeof node.checkVisibility === 'function' &&
          !node.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) {
        // display:contents wrappers (incl. <slot>) report invisible but
        // their children render; only prune real hidden subtrees.
        if (getComputedStyle(node).display !== 'contents') return;
      }
      if (tag === 'SLOT' && node.assignedNodes) {
        const assigned = node.assignedNodes({ flatten: true });
        if (assigned.length) { for (const n of assigned) walk(n, depth); return; }
      }
      if (node.shadowRoot && depth < __jxMaxShadowDepth) {
        for (const n of node.shadowRoot.childNodes) walk(n, depth + 1);
        return;
      }
      for (const n of node.childNodes) walk(n, depth);
    };
    // Leaf fast path: no element children and no shadow root means
    // the composed text is the element's own text (visibility of
    // the root itself still checked, as in the walk).
    if (rootEl.nodeType === 1 && !rootEl.shadowRoot &&
        rootEl.childElementCount === 0 && rootEl.tagName !== 'SLOT' &&
        !['SCRIPT','STYLE','TEMPLATE','NOSCRIPT','HEAD','TITLE','META','LINK'].includes(rootEl.tagName || '')) {
      if (typeof rootEl.checkVisibility === 'function' &&
          !rootEl.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true }) &&
          getComputedStyle(rootEl).display !== 'contents') return '';
      return (rootEl.textContent || '').replace(/\s+/g, ' ').trim().slice(0, cap);
    }
    walk(rootEl, 0);
    return out.replace(/\s+/g, ' ').trim().slice(0, cap);
  };
  const composedContains = (ancestor, el) => {
    let cur = el;
    while (cur) {
      if (cur === ancestor) return true;
      cur = cur.parentNode || (cur.host || null);
      if (cur && cur.nodeType === 11) cur = cur.host;
    }
    return false;
  };
  const closestComposed = (el, sel) => {
    // Manual composed-ancestor walk: closest() per shadow level
    // rescans the ancestor chain each time.
    let cur = el;
    while (cur && cur.nodeType === 1) {
      if (cur.matches && cur.matches(sel)) return cur;
      if (cur.parentElement) { cur = cur.parentElement; continue; }
      const root = cur.getRootNode ? cur.getRootNode() : null;
      cur = root && root.host ? root.host : null;
    }
    return null;
  };
  const byIdInRoot = (el, id) => {
    const root = el.getRootNode ? el.getRootNode() : document;
    try { return root.querySelector('#' + CSS.escape(id)); } catch (e) { return null; }
  };
"#;

/// Result of a query: the ref attribute if the element carries one, plus a
/// short description.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryResult {
    pub found: bool,
    pub reference: Option<String>,
    pub description: Option<String>,
}

/// Evaluate `expression` in the page and return its value by value.
/// Throws when the page threw or the expression returned a promise-less error.
pub fn evaluate(conn: &mut CdpConnection, expression: &str) -> JxResult<Value> {
    evaluate_in(conn, expression, None)
}

/// Evaluate in a specific execution context (an iframe's isolated
/// world, see `Page::frame_context` in jx-session). `None` is the
/// main frame's default context.
pub fn evaluate_in(
    conn: &mut CdpConnection,
    expression: &str,
    context_id: Option<i64>,
) -> JxResult<Value> {
    let mut params =
        json!({ "expression": expression, "returnByValue": true, "awaitPromise": true });
    if let Some(id) = context_id {
        params["contextId"] = json!(id);
    }
    let result = conn.call("Runtime.evaluate", params)?;
    if let Some(exc) = result.get("exceptionDetails") {
        return Err(JxError::new(
            ErrorKind::Protocol,
            format!(
                "page evaluation failed: {}",
                exc.get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("exception")
            ),
        )
        .with_details(exc.clone()));
    }
    Ok(result
        .get("result")
        .and_then(|r| r.get("value"))
        .cloned()
        .unwrap_or(Value::Null))
}

/// Full serialized HTML of the document (or of `selector`).
pub fn get_html(conn: &mut CdpConnection, selector: Option<&str>) -> JxResult<String> {
    let expr = match selector {
        Some(sel) => format!(
            "(() => {{ {DEEP_JS} const el = deepQuery({sel}); return el ? el.outerHTML : null; }})()",
            sel = serde_json::to_string(sel)?
        ),
        None => "document.documentElement ? document.documentElement.outerHTML : ''".to_string(),
    };
    let v = evaluate(conn, &expr)?;
    match v {
        Value::String(s) => Ok(s),
        Value::Null if selector.is_some() => Err(JxError::new(
            ErrorKind::ElementNotFound,
            "selector did not match an element",
        )),
        other => Ok(other.to_string()),
    }
}

/// Visible text of the document body (or of `selector`), composed
/// across open shadow roots (closed roots are inaccessible) with
/// hidden elements excluded. `selector` itself pierces open shadow
/// roots: the first composed-order match is used.
pub fn get_text(conn: &mut CdpConnection, selector: Option<&str>) -> JxResult<String> {
    get_text_in(conn, selector, None)
}

/// Visible text inside a frame execution context.
pub fn get_text_in(
    conn: &mut CdpConnection,
    selector: Option<&str>,
    context_id: Option<i64>,
) -> JxResult<String> {
    let expr = match selector {
        Some(sel) => format!(
            "(() => {{ {DEEP_JS} const el = deepQuery({sel}); return el ? deepText(el) : null; }})()",
            sel = serde_json::to_string(sel)?
        ),
        None => format!("(() => {{ {DEEP_JS} return document.body ? deepText(document.body) : ''; }})()"),
    };
    let v = evaluate_in(conn, &expr, context_id)?;
    match v {
        Value::String(s) => Ok(s),
        Value::Null => Err(JxError::new(
            ErrorKind::ElementNotFound,
            "selector did not match an element",
        )),
        other => Ok(other.to_string()),
    }
}

fn to_query_result(v: &Value) -> QueryResult {
    if v.is_null() {
        return QueryResult {
            found: false,
            reference: None,
            description: None,
        };
    }
    QueryResult {
        found: true,
        reference: v.get("ref").and_then(Value::as_str).map(str::to_string),
        description: v.get("desc").and_then(Value::as_str).map(str::to_string),
    }
}

/// Query a single element by CSS selector (first composed-order match,
/// piercing open shadow roots).
pub fn query_one(conn: &mut CdpConnection, selector: &str) -> JxResult<QueryResult> {
    let expr = format!(
        "(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el) return null; return {{ ref: el.getAttribute('data-jx-ref'), desc: el.tagName.toLowerCase() + (el.id ? '#' + el.id : '') }}; }})()",
        sel = serde_json::to_string(selector)?
    );
    Ok(to_query_result(&evaluate(conn, &expr)?))
}

/// Query all matching elements by CSS selector, piercing open shadow
/// roots (bounded to 1000 matches).
pub fn query_all(conn: &mut CdpConnection, selector: &str) -> JxResult<Vec<QueryResult>> {
    let expr = format!(
        "(() => {{ {DEEP_JS} return deepQueryAll({sel}).map(el => ({{ ref: el.getAttribute('data-jx-ref'), desc: el.tagName.toLowerCase() + (el.id ? '#' + el.id : '') }})); }})()",
        sel = serde_json::to_string(selector)?
    );
    let v = evaluate(conn, &expr)?;
    Ok(v.as_array()
        .map(|arr| arr.iter().map(to_query_result).collect())
        .unwrap_or_default())
}
