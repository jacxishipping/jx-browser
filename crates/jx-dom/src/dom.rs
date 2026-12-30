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
  const __jxSkipTags = new Set(['SCRIPT','STYLE','TEMPLATE','NOSCRIPT','HEAD','TITLE','META','LINK']);
  // Whitespace-normalize; already-normalized strings (deepText
  // output, most labels) skip the replace. The test matches
  // leading/trailing/consecutive whitespace or any non-space
  // whitespace, i.e. exactly what the replace would change.
  const __jxNorm = (s) => {
    if (!s) return '';
    return /(^|\s)\s|\s$|[^\S ]/.test(s) ? s.replace(/\s+/g, ' ').trim() : s;
  };
  // Per-evaluate caches. Every script embedding these helpers runs
  // synchronously, so page JS cannot mutate the DOM between calls
  // within one evaluate; our own tagging (data-jx-ref/-hit) does not
  // affect text or visibility. Without the caches, semantic locator
  // scans recompute checkVisibility/deepText for every ancestor and
  // descendant of every candidate (measured: deepText over all
  // elements of a 10k-element page ~76ms, most of it repeats).
  // Visibility state per element: 0 visible, 1 pruned as hidden,
  // 2 checkVisibility false but display:contents (children render),
  // 3 checkVisibility unavailable.
  const __jxVisStateCache = new WeakMap();
  const __jxVisState = (el) => {
    let v = __jxVisStateCache.get(el);
    if (v === undefined) {
      if (typeof el.checkVisibility !== 'function') v = 3;
      else if (el.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) v = 0;
      else v = getComputedStyle(el).display === 'contents' ? 2 : 1;
      __jxVisStateCache.set(el, v);
    }
    return v;
  };
  // checkVisibility result, or null where the API is unavailable.
  const deepCheckVisible = (el) => {
    const v = __jxVisState(el);
    return v === 3 ? null : v === 0;
  };
  // True when deepText must prune this subtree as hidden.
  const deepPruned = (el) => __jxVisState(el) === 1;
  const deepAll = (limit) => {
    // Composed preorder via native querySelectorAll per root: the
    // light-DOM list is already preorder, so emitting a host's
    // shadow subtree right after the host (before its light
    // descendants, which follow in the list) reproduces the exact
    // order of a recursive composed walk at native speed
    // (measured ~4.6ms -> sub-ms on a 10k-element page).
    const out = [];
    const walkRoot = (root, depth) => {
      for (const el of root.querySelectorAll('*')) {
        if (out.length >= limit) return;
        out.push(el);
        if (el.shadowRoot && depth < __jxMaxShadowDepth) {
          walkRoot(el.shadowRoot, depth + 1);
        }
      }
    };
    if (document.body) walkRoot(document.body, 0);
    return out;
  };
  const deepQueryAll = (sel) => {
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
  const __jxTextCache = new WeakMap();
  const deepText = (rootEl, maxChars) => {
    const cap = maxChars || 4000000;
    // Only container results are cached: leaf text is cheaper to
    // recompute than a per-element Map, and containers are where
    // ancestor/descendant scans repeat work.
    const cacheable = rootEl.nodeType === 1 &&
      (rootEl.childElementCount > 0 || rootEl.shadowRoot);
    let byCap = cacheable ? __jxTextCache.get(rootEl) : undefined;
    if (byCap) {
      const hit = byCap.get(cap);
      if (hit !== undefined) return hit;
    }
    let out = '';
    let visited = 0;
    const walk = (node, depth) => {
      if (out.length >= cap || visited >= 50000) return;
      visited += 1;
      if (node.nodeType === 3) { out += node.nodeValue + ' '; return; }
      if (node.nodeType !== 1 && node.nodeType !== 11) return;
      const tag = node.tagName || '';
      if (__jxSkipTags.has(tag)) return;
      if (node.nodeType === 1 && deepPruned(node)) return;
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
    let result;
    // Leaf fast path: no element children and no shadow root means
    // the composed text is the element's own text (visibility of
    // the root itself still checked, as in the walk).
    if (rootEl.nodeType === 1 && !rootEl.shadowRoot &&
        rootEl.childElementCount === 0 && rootEl.tagName !== 'SLOT' &&
        !__jxSkipTags.has(rootEl.tagName || '')) {
      result = deepPruned(rootEl)
        ? ''
        : (rootEl.textContent || '').replace(/\s+/g, ' ').trim().slice(0, cap);
    } else {
      walk(rootEl, 0);
      result = out.replace(/\s+/g, ' ').trim().slice(0, cap);
    }
    if (cacheable) {
      if (!byCap) { byCap = new Map(); __jxTextCache.set(rootEl, byCap); }
      byCap.set(cap, result);
    }
    return result;
  };
  // Streaming equivalent of matcher(deepText(rootEl, rawCap)
  // .slice(0, finalCap)) for a textMatcher (see locator helpers):
  // walks composed text segment by segment and stops as soon as
  // the match is decided — exact match diverges or overflows,
  // substring found, or the final-cap prefix is complete. This is
  // what makes name/text scans over container elements cheap: a
  // catalogue <ul> or row <li> is rejected on its first text
  // segment instead of walking the whole subtree. Returns
  // { matched, hasText } so callers with a fallback (accessible
  // name placeholder/title) can tell "no text" from "no match".
  // Raw/visited caps replicate deepText's walk exactly.
  const deepTextMatchState = (rootEl, matcher, rawCap, finalCap) => {
    const want = matcher.want;
    if (!want) return { matched: false, hasText: false };
    // Leaf: match the raw text first and only pay the visibility
    // check when it matches (hidden leaf text is empty, which
    // cannot match a non-empty want).
    if (rootEl.nodeType === 1 && !rootEl.shadowRoot &&
        rootEl.childElementCount === 0 && rootEl.tagName !== 'SLOT' &&
        !__jxSkipTags.has(rootEl.tagName || '')) {
      const raw = __jxNorm(rootEl.textContent).slice(0, finalCap);
      if (!raw) return { matched: false, hasText: false };
      if (!matcher(raw)) {
        // Non-matching visible text vs hidden (empty) text differ
        // only for fallback callers; report hasText conservatively
        // as unknown-but-present unless pruned. Checking prune here
        // would defeat the fast path, so hasText=true and callers
        // that need the fallback for hidden leaves must check
        // deepPruned themselves (accNameMatches does).
        return { matched: false, hasText: true };
      }
      return deepPruned(rootEl)
        ? { matched: false, hasText: false }
        : { matched: true, hasText: true };
    }
    let acc = '';
    let rawLen = 0;
    let visited = 0;
    let decided = null;
    let searched = 0;
    const segment = (text) => {
      const seg = __jxNorm(text);
      if (!seg) return;
      acc = acc ? acc + ' ' + seg : seg;
      if (matcher.exact) {
        if (acc.length >= finalCap) {
          decided = acc.slice(0, finalCap) === want;
        } else if (acc.length > want.length ||
            acc.slice(0, want.length) !== want.slice(0, acc.length)) {
          decided = false;
        }
      } else {
        // Search only the tail that could newly complete a match.
        const from = Math.max(0, searched - matcher.wl.length + 1);
        if (acc.slice(from, finalCap).toLowerCase().includes(matcher.wl)) {
          decided = true;
        } else if (acc.length >= finalCap) {
          decided = false;
        }
        searched = Math.min(acc.length, finalCap);
      }
    };
    const walk = (node, depth) => {
      if (decided !== null || rawLen >= rawCap || visited >= 50000) return;
      visited += 1;
      if (node.nodeType === 3) {
        rawLen += node.nodeValue.length + 1;
        segment(node.nodeValue);
        return;
      }
      if (node.nodeType !== 1 && node.nodeType !== 11) return;
      const tag = node.tagName || '';
      if (__jxSkipTags.has(tag)) return;
      if (node.nodeType === 1 && deepPruned(node)) return;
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
    walk(rootEl, 0);
    if (decided !== null) return { matched: decided, hasText: acc.length > 0 };
    return { matched: matcher(acc.slice(0, finalCap)), hasText: acc.length > 0 };
  };
  const deepTextMatches = (rootEl, matcher, rawCap, finalCap) =>
    deepTextMatchState(rootEl, matcher, rawCap, finalCap).matched;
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
