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

use crate::dom::{evaluate, evaluate_in, DEEP_JS};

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
  /*__DEEP__*/
  const INTERACTIVE_TAGS = new Set(['A','BUTTON','INPUT','TEXTAREA','SELECT','OPTION','SUMMARY','DETAILS']);
  const INTERACTIVE_ROLES = new Set(['button','link','checkbox','radio','textbox','combobox','menuitem','tab','switch','slider','spinbutton','searchbox','dialog','alertdialog','navigation']);
  // One composed-tree traversal shared by the label lookup, the
  // stable-ref scan and the candidate filter below (this used to
  // walk the tree three times).
  const all = deepAll(50000);
  // Label lookup built once instead of a querySelector per element.
  const labelsByRoot = new WeakMap();
  for (const lab of all) {
    if (lab.tagName !== 'LABEL' || !lab.htmlFor) continue;
    const root = lab.getRootNode();
    if (!labelsByRoot.has(root)) labelsByRoot.set(root, new Map());
    const m = labelsByRoot.get(root);
    if (!m.has(lab.htmlFor)) m.set(lab.htmlFor, deepText(lab, 500));
  }
  // Returns the element's rect when visible, else null. checkVisibility
  // already covers display/visibility/opacity, so computed style is only
  // consulted on engines without it.
  const visibleRect = (el) => {
    const cv = deepCheckVisible(el);
    if (cv === false) return null;
    if (cv === null) {
      const cs = getComputedStyle(el);
      if (cs.display === 'none' || cs.visibility === 'hidden' || cs.visibility === 'collapse') return null;
      if (parseFloat(cs.opacity || '1') === 0) return null;
    }
    const r = el.getBoundingClientRect();
    return r.width > 0 && r.height > 0 ? r : null;
  };
  const siblingCache = new WeakMap();
  const cssPath = (el) => {
    const root = el.getRootNode ? el.getRootNode() : null;
    if (root && root.host) return cssPath(root.host) + ' >> ' + cssPathInner(el);
    return cssPathInner(el);
  };
  const cssPathInner = (el) => {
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
        // Sibling positions cached per parent: scanning
        // parent.children for every element is O(n^2) on long
        // same-tag lists (catalogues, tables, feeds).
        let info = siblingCache.get(parent);
        if (!info) {
          info = { counts: new Map(), index: new WeakMap() };
          for (const sib of parent.children) {
            const c = (info.counts.get(sib.tagName) || 0) + 1;
            info.counts.set(sib.tagName, c);
            info.index.set(sib, c);
          }
          siblingCache.set(parent, info);
        }
        if ((info.counts.get(cur.tagName) || 0) > 1) {
          part += ':nth-of-type(' + info.index.get(cur) + ')';
        }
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
        const t = byIdInRoot(el, id);
        return t ? deepText(t, 500) : '';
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
  const implicitRoleOf = (el, tag) => {
    const type = (el.getAttribute('type') || 'text').toLowerCase();
    if (tag === 'a') return el.hasAttribute('href') ? 'link' : '';
    if (tag === 'button') return 'button';
    if (tag === 'input') {
      if (['submit','button','reset','image'].includes(type)) return 'button';
      if (type === 'checkbox') return 'checkbox';
      if (type === 'radio') return 'radio';
      if (type === 'range') return 'slider';
      if (type === 'number') return 'spinbutton';
      if (type === 'search') return 'searchbox';
      return type === 'hidden' ? '' : 'textbox';
    }
    if (tag === 'textarea') return 'textbox';
    if (tag === 'select') return (el.multiple || el.size > 1) ? 'listbox' : 'combobox';
    if (/^h[1-6]$/.test(tag)) return 'heading';
    if (tag === 'img') return 'img';
    if (tag === 'nav') return 'navigation';
    if (tag === 'main') return 'main';
    if (tag === 'dialog') return 'dialog';
    if (el.isContentEditable) return 'textbox';
    return '';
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
  for (const el of all) { if (!el.hasAttribute('data-jx-ref')) continue;
    const m = /^e(\d+)$/.exec(el.getAttribute('data-jx-ref') || '');
    if (m) n = Math.max(n, parseInt(m[1], 10));
  }
  // Phase 1 (read-only): filter interactive + visible and capture
  // rects. No DOM mutation here — assigning refs between
  // checkVisibility/rect reads invalidates style/layout and forces
  // a recalc per element.
  const candidates = [];
  for (const el of all) {
    const tag = el.tagName.toLowerCase();
    if (tag === 'option') continue;
    const role = (el.getAttribute('role') || '').toLowerCase();
    const tabindex = el.getAttribute('tabindex');
    const interactive = INTERACTIVE_TAGS.has(el.tagName) || INTERACTIVE_ROLES.has(role) || el.isContentEditable || (tabindex !== null && tabindex !== '-1');
    if (!interactive) continue;
    const r = visibleRect(el);
    if (!r) continue;
    candidates.push({ el, tag, role, r });
  }
  // Phase 2: assign stable refs and build result rows.
  const seenRefs = new Set();
  for (const { el, tag, role, r } of candidates) {
    let ref = el.getAttribute('data-jx-ref');
    if (!ref || seenRefs.has(ref)) {
      n += 1;
      ref = 'e' + n;
      el.setAttribute('data-jx-ref', ref);
    }
    seenRefs.add(ref);
    // Past the payload cap, only the ref assignment above matters
    // (numbering stability); skip label/text/selector work.
    if (results.length >= 2000) { truncated += 1; continue; }
    const disabled = el.disabled === true || el.getAttribute('aria-disabled') === 'true';
    const rootLabels = labelsByRoot.get(el.getRootNode());
    let labelText = el.id && rootLabels ? rootLabels.get(el.id) : undefined;
    if (labelText === undefined &&
        ['INPUT','TEXTAREA','SELECT','BUTTON'].includes(el.tagName)) {
      const wrap = closestComposed(el, 'label');
      if (wrap) labelText = deepText(wrap, 500);
    }
    // Composed text (pierces open shadow roots), read once and shared.
    const text = deepText(el, 2000);
    // Omit null fields and round the box: on a 2000-element page
    // the CDP returnByValue payload is a real cost, and the Rust
    // parser defaults absent fields to None.
    const row = {
      ref,
      element_type: classify(el, tag, role),
      tag,
      visible: true,
      enabled: !disabled,
      selector: cssPath(el),
      bounding_box: {
        x: Math.round(r.x * 100) / 100, y: Math.round(r.y * 100) / 100,
        width: Math.round(r.width * 100) / 100,
        height: Math.round(r.height * 100) / 100
      }
    };
    const textOut = text.slice(0, 500);
    if (textOut) row.text = textOut;
    const roleOut = role || implicitRoleOf(el, tag);
    if (roleOut) row.role = roleOut;
    const nameOut = accessibleName(el, text, labelText);
    if (nameOut) row.accessible_name = nameOut;
    if (labelText !== undefined) row.label = labelText;
    const placeholder = el.getAttribute('placeholder');
    if (placeholder !== null) row.placeholder = placeholder;
    const nameAttr = el.getAttribute('name');
    if (nameAttr !== null) row.name_attr = nameAttr;
    if (tag === 'input') row.input_type = el.getAttribute('type') || 'text';
    if (tag === 'a') {
      const href = el.getAttribute('href');
      if (href !== null) row.href = href;
    }
    results.push(row);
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
    let v = evaluate_in(
        conn,
        &SNAPSHOT_JS.replace("/*__DEEP__*/", DEEP_JS),
        context_id,
    )?;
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

/// Shared in-page helpers for semantic matching: accessible name,
/// implicit role, label text, visibility. One copy, embedded in every
/// strategy expression. All page content is read-only data here.
pub const LOCATOR_HELPERS_JS: &str = r#"
  const norm = __jxNorm;
  // Matcher with the wanted string normalized/lowercased once, not
  // per candidate.
  const textMatcher = (want, exact) => {
    const w = norm(want);
    const wl = exact ? '' : w.toLowerCase();
    const m = (hay) => {
      if (!hay || !w) return false;
      const h = norm(hay);
      if (!h) return false;
      return exact ? h === w : h.toLowerCase().includes(wl);
    };
    m.want = w;
    m.exact = !!exact;
    m.wl = wl;
    return m;
  };
  const matchText = (hay, want, exact) => textMatcher(want, exact)(hay);
  // Per-evaluate caches (see DEEP_JS): a scan computes role/name/
  // label once per element even though the strategy filter and the
  // candidate-info pass both ask.
  const __jxLabelCache = new WeakMap();
  const __jxWrapLabelCache = new WeakMap();
  const labelTextOf = (el) => {
    let v = __jxLabelCache.get(el);
    if (v !== undefined) return v;
    v = '';
    let foundFor = false;
    if (el.id) {
      const root = el.getRootNode ? el.getRootNode() : document;
      const lab = root.querySelector('label[for="' + CSS.escape(el.id) + '"]');
      if (lab) { foundFor = true; v = norm(deepText(lab, 500)); }
    }
    if (!foundFor) {
      // Wrapping <label> via a composed-ancestor walk comparing
      // tagName directly (closestComposed's matches('label') per
      // ancestor was a measurable slice of accName on big pages),
      // memoized per ancestor node: candidates in one list share
      // most of the chain.
      let cur = el;
      const visited = [];
      let wrap = null;
      while (cur && cur.nodeType === 1) {
        if (cur.tagName === 'LABEL' || cur.tagName === 'label') { wrap = cur; break; }
        const memo = __jxWrapLabelCache.get(cur);
        if (memo !== undefined) { wrap = memo; break; }
        visited.push(cur);
        if (cur.parentElement) { cur = cur.parentElement; continue; }
        const root = cur.getRootNode ? cur.getRootNode() : null;
        cur = root && root.host ? root.host : null;
      }
      for (const n of visited) __jxWrapLabelCache.set(n, wrap);
      if (wrap) v = norm(deepText(wrap, 500));
    }
    __jxLabelCache.set(el, v);
    return v;
  };
  const __jxAccNameCache = new WeakMap();
  const accName = (el) => {
    let v = __jxAccNameCache.get(el);
    if (v !== undefined) return v;
    v = computeAccName(el);
    __jxAccNameCache.set(el, v);
    return v;
  };
  const computeAccName = (el) => {
    const aria = norm(el.getAttribute('aria-label'));
    if (aria) return aria;
    const labelledby = el.getAttribute('aria-labelledby');
    if (labelledby) {
      const parts = labelledby.split(/\s+/).map(id => {
        const t = byIdInRoot(el, id);
        return t ? norm(deepText(t, 500)) : '';
      }).filter(Boolean);
      if (parts.length) return parts.join(' ');
    }
    const lab = labelTextOf(el);
    if (lab) return lab;
    const alt = norm(el.getAttribute('alt'));
    if (alt) return alt;
    const tag = el.tagName;
    if (tag === 'INPUT' || tag === 'input') {
      const type = (el.getAttribute('type') || '').toLowerCase();
      if (type === 'submit' || type === 'button' || type === 'reset' || type === 'image') {
        return norm(el.value || el.getAttribute('alt') || '');
      }
    }
    if (tag === 'IMG' || tag === 'img') return norm(el.getAttribute('title'));
    const text = norm(deepText(el, 2000));
    if (text) return text.slice(0, 500);
    if (el.placeholder) return norm(el.placeholder);
    return norm(el.getAttribute('title'));
  };
  // matcher(accName(el)) without always materializing the name:
  // same source precedence as computeAccName, but the text source
  // streams with early exit (deepTextMatchState) and leaf elements
  // skip the visibility check unless the outcome needs it.
  const accNameMatches = (el, matcher) => {
    const aria = norm(el.getAttribute('aria-label'));
    if (aria) return matcher(aria);
    const labelledby = el.getAttribute('aria-labelledby');
    if (labelledby) {
      const parts = labelledby.split(/\s+/).map(id => {
        const t = byIdInRoot(el, id);
        return t ? norm(deepText(t, 500)) : '';
      }).filter(Boolean);
      if (parts.length) return matcher(parts.join(' '));
    }
    const lab = labelTextOf(el);
    if (lab) return matcher(lab);
    const alt = norm(el.getAttribute('alt'));
    if (alt) return matcher(alt);
    const tag = el.tagName;
    if (tag === 'INPUT' || tag === 'input') {
      const type = (el.getAttribute('type') || '').toLowerCase();
      if (type === 'submit' || type === 'button' || type === 'reset' || type === 'image') {
        return matcher(norm(el.value || el.getAttribute('alt') || ''));
      }
    }
    if (tag === 'IMG' || tag === 'img') return matcher(norm(el.getAttribute('title')));
    const fallback = el.placeholder ? norm(el.placeholder) : norm(el.getAttribute('title'));
    // Leaf text: decide from raw text; visibility only matters
    // when the text matches or a fallback could take over.
    if (!el.shadowRoot && el.childElementCount === 0 &&
        tag !== 'SLOT' && !__jxSkipTags.has(tag || '')) {
      const raw = norm(el.textContent).slice(0, 500);
      if (!raw) return matcher(fallback);
      if (matcher(raw)) return !deepPruned(el) || matcher(fallback);
      return !!fallback && deepPruned(el) && matcher(fallback);
    }
    const state = deepTextMatchState(el, matcher, 2000, 500);
    if (state.matched) return true;
    if (state.hasText) return false;
    return matcher(fallback);
  };
  const __jxRoleCache = new WeakMap();
  const implicitRole = (el) => {
    let v = __jxRoleCache.get(el);
    if (v !== undefined) return v;
    v = computeImplicitRole(el);
    __jxRoleCache.set(el, v);
    return v;
  };
  const inputRole = (el) => {
    const type = (el.getAttribute('type') || 'text').toLowerCase();
    if (type === 'submit' || type === 'button' || type === 'reset' || type === 'image') return 'button';
    if (type === 'checkbox') return 'checkbox';
    if (type === 'radio') return 'radio';
    if (type === 'range') return 'slider';
    if (type === 'number') return 'spinbutton';
    if (type === 'search') return 'searchbox';
    if (type === 'hidden') return '';
    return 'textbox';
  };
  const computeImplicitRole = (el) => {
    const explicit = (el.getAttribute('role') || '').trim().toLowerCase().split(/\s+/)[0];
    if (explicit) return explicit;
    // HTML tagName is uppercase; switch on it directly instead of
    // lowercasing + a type-attribute read for every element in the
    // scan. Lowercase/mixed tags (XHTML, SVG) take the fallback.
    switch (el.tagName) {
      case 'A': case 'AREA': return el.hasAttribute('href') ? 'link' : '';
      case 'BUTTON': return 'button';
      case 'INPUT': return inputRole(el);
      case 'TEXTAREA': return 'textbox';
      case 'SELECT': return (el.multiple || el.size > 1) ? 'listbox' : 'combobox';
      case 'OPTION': return 'option';
      case 'H1': case 'H2': case 'H3': case 'H4': case 'H5': case 'H6': return 'heading';
      case 'IMG': return (el.getAttribute('alt') === '') ? 'presentation' : 'img';
      case 'NAV': return 'navigation';
      case 'MAIN': return 'main';
      case 'HEADER': return 'banner';
      case 'FOOTER': return 'contentinfo';
      case 'ASIDE': return 'complementary';
      case 'FORM': return 'form';
      case 'SECTION':
        return (el.getAttribute('aria-label') || el.getAttribute('aria-labelledby')) ? 'region' : '';
      case 'ARTICLE': return 'article';
      case 'UL': case 'OL': return 'list';
      case 'LI': return 'listitem';
      case 'TABLE': return 'table';
      case 'TR': return 'row';
      case 'TD': return 'cell';
      case 'TH': return 'columnheader';
      case 'DIALOG': return 'dialog';
      case 'PROGRESS': return 'progressbar';
      case 'HR': return 'separator';
    }
    const tag = el.tagName || '';
    if (!/[a-z]/.test(tag)) return el.isContentEditable ? 'textbox' : '';
    const t = tag.toLowerCase();
    if (t === 'a' || t === 'area') return el.hasAttribute('href') ? 'link' : '';
    if (t === 'button') return 'button';
    if (t === 'input') return inputRole(el);
    if (t === 'textarea') return 'textbox';
    if (t === 'select') return (el.multiple || el.size > 1) ? 'listbox' : 'combobox';
    if (t === 'option') return 'option';
    if (/^h[1-6]$/.test(t)) return 'heading';
    if (t === 'img') return (el.getAttribute('alt') === '') ? 'presentation' : 'img';
    if (t === 'nav') return 'navigation';
    if (t === 'main') return 'main';
    if (t === 'header') return 'banner';
    if (t === 'footer') return 'contentinfo';
    if (t === 'aside') return 'complementary';
    if (t === 'form') return 'form';
    if (t === 'section') return (el.getAttribute('aria-label') || el.getAttribute('aria-labelledby')) ? 'region' : '';
    if (t === 'article') return 'article';
    if (t === 'ul' || t === 'ol') return 'list';
    if (t === 'li') return 'listitem';
    if (t === 'table') return 'table';
    if (t === 'tr') return 'row';
    if (t === 'td') return 'cell';
    if (t === 'th') return 'columnheader';
    if (t === 'dialog') return 'dialog';
    if (t === 'progress') return 'progressbar';
    if (t === 'hr') return 'separator';
    return el.isContentEditable ? 'textbox' : '';
  };
  const __jxVisibleCache = new WeakMap();
  const isVisible = (el) => {
    let v = __jxVisibleCache.get(el);
    if (v !== undefined) return v;
    const cv = deepCheckVisible(el);
    if (cv === false) {
      v = false;
    } else if (cv === null) {
      const cs = getComputedStyle(el);
      v = !(cs.display === 'none' || cs.visibility === 'hidden' ||
        cs.visibility === 'collapse' || parseFloat(cs.opacity || '1') === 0);
      if (v) {
        const r = el.getBoundingClientRect();
        v = r.width > 0 && r.height > 0;
      }
    } else {
      const r = el.getBoundingClientRect();
      v = r.width > 0 && r.height > 0;
    }
    __jxVisibleCache.set(el, v);
    return v;
  };
  // Bounded scan: a pathological page must not make matching unbounded.
  const scanAll = () => deepAll(20000);
  const dedupe = (els) => Array.from(new Set(els.filter(el => el && el.nodeType === 1)));
"#;

/// Build a JS expression evaluating to an array of matching elements
/// for one strategy. `name` is only used by the combined role+name
/// strategy. Text-like strategies honour `exact`.
fn strategy_js(strategy: &str, value: &str, name: Option<&str>, exact: bool) -> JxResult<String> {
    let v = js_str(value)?;
    let exact_js = if exact { "true" } else { "false" };
    // Every strategy returns unique elements by construction
    // (scanAll/deepQueryAll are duplicate-free; label/xpath dedupe
    // internally), so no blanket dedupe pass over up to 20k matches.
    let body = match strategy {
        "css" => format!("deepQueryAll({v})"),
        "xpath" => format!(
            "(() => {{ const snap = document.evaluate({v}, document, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null); const out = []; for (let i = 0; i < Math.min(snap.snapshotLength, 1000); i++) out.push(snap.snapshotItem(i)); return dedupe(out); }})()"
        ),
        // Smallest elements containing the text: a match whose
        // descendant also matches is dropped (getByText semantics).
        // Matches are in composed preorder, so a match has a matching
        // descendant iff the *next* match is inside it (descendants
        // precede any match outside the subtree) — O(n) containment
        // walks instead of the O(n^2) pairwise check.
        "text" => format!(
            "(() => {{ const m = textMatcher({v}, {exact_js}); const els = scanAll().filter(el => !__jxSkipTags.has(el.tagName) && deepTextMatches(el, m, 2000, 2000)); return els.filter((el, i) => i + 1 >= els.length || !composedContains(el, els[i + 1])); }})()"
        ),
        "role" => {
            let name_filter = match name {
                Some(n) => {
                    let n = js_str(n)?;
                    format!("const m = textMatcher({n}, {exact_js}); ")
                }
                None => String::new(),
            };
            let name_check = if name.is_some() {
                " && accNameMatches(el, m)"
            } else {
                ""
            };
            format!(
                "(() => {{ const wr = {v}.toLowerCase(); {name_filter}return scanAll().filter(el => implicitRole(el) === wr{name_check}); }})()"
            )
        }
        "accessible_name" => format!(
            "(() => {{ const m = textMatcher({v}, {exact_js}); return scanAll().filter(el => implicitRole(el) && accNameMatches(el, m)); }})()"
        ),
        // getByLabel: <label> text (for/wrapping) resolving to its
        // control, plus aria-label/aria-labelledby on the control.
        // One scan; output order preserved (label-derived controls
        // first, then aria controls, deduped).
        "label" => format!(
            "(() => {{ const m = textMatcher({v}, {exact_js}); const fromLabel = []; const fromAria = []; for (const el of scanAll()) {{ if (el.tagName === 'LABEL' && deepTextMatches(el, m, 500, 500)) {{ const c = el.control || (el.htmlFor ? byIdInRoot(el, el.htmlFor) : null) || el.querySelector('input,textarea,select,button'); if (c) fromLabel.push(c); }} if (el.tagName === 'INPUT' || el.tagName === 'TEXTAREA' || el.tagName === 'SELECT' || el.isContentEditable) {{ if (m(el.getAttribute('aria-label'))) {{ fromAria.push(el); }} else {{ const lb = el.getAttribute('aria-labelledby'); if (lb) {{ const lbText = lb.split(/\\s+/).map(id => {{ const t = byIdInRoot(el, id); return t ? norm(deepText(t, 500)) : ''; }}).join(' '); if (m(lbText)) fromAria.push(el); }} }} }} }} return dedupe(fromLabel.concat(fromAria)); }})()"
        ),
        "placeholder" => format!(
            "(() => {{ const m = textMatcher({v}, {exact_js}); return deepQueryAll('[placeholder]').filter(el => m(el.getAttribute('placeholder'))); }})()"
        ),
        "test_id" => format!(
            "deepQueryAll('[data-testid]').filter(el => el.getAttribute('data-testid') === {v})"
        ),
        "ref" => format!(
            "deepQueryAll('[data-jx-ref]').filter(el => el.getAttribute('data-jx-ref') === {v})"
        ),
        _ => return Ok("[]".to_string()),
    };
    // Body only: the caller embeds it in an expression that already
    // defines DEEP_JS + LOCATOR_HELPERS_JS, so the helpers are
    // parsed once per resolve, not twice.
    Ok(body)
}

/// Cap on candidate infos returned per strategy (strict counting uses
/// the true total; infos are for error messages / picking `nth`).
const MAX_LOCATOR_CANDIDATES: usize = 100;

/// Try each locator field that is set, in a fixed fallback order:
/// ref, css, test_id, label, placeholder, role(+name), accessible_name,
/// xpath, text. Matching is strict: a strategy matching more than one
/// visible element is an `ambiguous_locator` error naming the count,
/// unless `locator.nth` picks one (0-based, document order). A strategy
/// with zero visible matches falls through to the next; if none match,
/// an `ElementNotFound` error lists every strategy attempted.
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
    if let Some(nth) = locator.nth {
        if nth > 10_000 {
            return Err(JxError::invalid_argument("locator nth must be <= 10000"));
        }
    }
    // (strategy, value, name-for-role)
    let mut attempts: Vec<(&str, String, Option<String>)> = Vec::new();
    if let Some(v) = &locator.reference {
        attempts.push(("ref", v.clone(), None));
    }
    if let Some(v) = &locator.css {
        attempts.push(("css", v.clone(), None));
    }
    if let Some(v) = &locator.test_id {
        attempts.push(("test_id", v.clone(), None));
    }
    if let Some(v) = &locator.label {
        attempts.push(("label", v.clone(), None));
    }
    if let Some(v) = &locator.placeholder {
        attempts.push(("placeholder", v.clone(), None));
    }
    if let Some(v) = &locator.role {
        // role + accessible_name (or text) = getByRole(role, {name}).
        let name = locator
            .accessible_name
            .clone()
            .or_else(|| locator.text.clone());
        attempts.push(("role", v.clone(), name));
    } else if let Some(v) = &locator.accessible_name {
        attempts.push(("accessible_name", v.clone(), None));
    }
    if let Some(v) = &locator.xpath {
        attempts.push(("xpath", v.clone(), None));
    }
    if locator.role.is_none() {
        if let Some(v) = &locator.text {
            attempts.push(("text", v.clone(), None));
        }
    }
    let exact = locator.exact.unwrap_or(false);
    for (strategy, value, name) in &attempts {
        let js = strategy_js(strategy, value, name.as_deref(), exact)?;
        // Candidate infos: visibility + tag for every capped
        // candidate (strict counting), full name/text/label fields
        // only for the ones Rust can actually use — the chosen
        // element (nth, or the unique match) and the first five
        // candidates named in an ambiguous-locator error. Tagging
        // and enriching all 100 candidates (deepText + accName +
        // label + rect each, with a DOM mutation interleaved)
        // dominated broad-locator resolves on large pages. The
        // selection below mirrors the Rust logic exactly, including
        // the capped-total strict count.
        let nth_js = locator.nth.map(|n| n as i64).unwrap_or(-1);
        let require_visible_js = if require_visible { "true" } else { "false" };
        let expr = format!(
            "(() => {{ const els = {js}; const total = els.length; \
             const capped = els.slice(0, {MAX_LOCATOR_CANDIDATES}); \
             const vis = capped.map(el => isVisible(el)); \
             const candIdx = []; \
             capped.forEach((el, i) => {{ if (!{require_visible_js} || vis[i]) candIdx.push(i); }}); \
             const matchCount = total > capped.length ? total : candIdx.length; \
             let chosenIdx = -1; \
             if ({nth_js} >= 0) {{ if ({nth_js} < candIdx.length) chosenIdx = candIdx[{nth_js}]; }} \
             else if (matchCount === 1 && candIdx.length === 1) chosenIdx = candIdx[0]; \
             const enrich = new Set(candIdx.slice(0, 5)); \
             if (chosenIdx >= 0) enrich.add(chosenIdx); \
             const infos = capped.map((el, i) => {{ \
               const info = {{ visible: vis[i], tag: el.tagName.toLowerCase() }}; \
               if (enrich.has(i)) {{ \
                 info.ref = el.getAttribute('data-jx-ref'); \
                 info.text = norm(deepText(el, 2000)).slice(0, 200); \
                 info.role = implicitRole(el) || null; \
                 info.accessible_name = accName(el) || null; \
                 info.label = labelTextOf(el) || null; \
                 info.placeholder = el.getAttribute('placeholder'); \
                 info.enabled = !el.disabled && el.getAttribute('aria-disabled') !== 'true'; \
                 info.input_type = el.getAttribute('type'); \
               }} \
               if (i === chosenIdx) {{ \
                 const r = el.getBoundingClientRect(); \
                 info.bbox = {{ x: r.x, y: r.y, width: r.width, height: r.height }}; \
                 const hit = 'h' + Math.random().toString(36).slice(2) + '-' + i; \
                 el.setAttribute('data-jx-hit', hit); \
                 info.selector = '[data-jx-hit=\"' + hit + '\"]'; \
               }} \
               return info; \
             }}); \
             return {{ total, infos }}; }})"
        );
        // Helpers + strategy body evaluated together (single parse).
        let expr = format!("(() => {{ {DEEP_JS} {LOCATOR_HELPERS_JS} try {{ return ({expr})(); }} catch (e) {{ return {{ __jx_error: String(e && e.stack || e) }}; }} }})()");
        let v = evaluate_in(conn, &expr, context_id)?;
        if let Some(err) = v.get("__jx_error").and_then(Value::as_str) {
            return Err(JxError::invalid_argument(format!(
                "invalid {strategy} locator {value:?}: {err}"
            )));
        }
        let infos = v
            .get("infos")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let total = v.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
        let mut candidates: Vec<&Value> = infos
            .iter()
            .filter(|i| {
                !require_visible || i.get("visible").and_then(Value::as_bool).unwrap_or(false)
            })
            .collect();
        // When infos were capped, visible count beyond the cap is
        // unknown; treat total as the count for strictness.
        let match_count = if total > infos.len() {
            total
        } else {
            candidates.len()
        };
        if match_count == 0 {
            continue;
        }
        let chosen = match locator.nth {
            Some(nth) => {
                if nth >= candidates.len() {
                    return Err(JxError::new(
                        ErrorKind::ElementNotFound,
                        format!(
                            "locator [{}] matched {match_count} element(s) via {strategy}; nth={nth} is out of range",
                            locator.describe()
                        ),
                    ));
                }
                candidates.remove(nth)
            }
            None => {
                if match_count > 1 {
                    let examples: Vec<String> = candidates
                        .iter()
                        .take(5)
                        .map(|c| {
                            format!(
                                "<{}> {:?}",
                                c.get("tag").and_then(Value::as_str).unwrap_or("?"),
                                c.get("accessible_name")
                                    .and_then(Value::as_str)
                                    .or_else(|| c.get("text").and_then(Value::as_str))
                                    .unwrap_or("")
                            )
                        })
                        .collect();
                    return Err(JxError::new(
                        ErrorKind::AmbiguousLocator,
                        format!(
                            "strict mode: locator [{}] matched {match_count} elements via {strategy} ({}); refine it or set nth",
                            locator.describe(),
                            examples.join(", ")
                        ),
                    )
                    .with_details(serde_json::json!({
                        "strategy": strategy,
                        "matches": match_count,
                    })));
                }
                candidates.remove(0)
            }
        };
        let selector = chosen
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        // Scroll the chosen element into view and refresh its box so
        // the returned coordinates are click-ready. The selector is
        // the unique random data-jx-hit tag, so a document-level hit
        // is the element; only shadow-DOM choices need deepQuery.
        let sel = js_str(&selector)?;
        let refreshed = evaluate_in(
            conn,
            &format!(
                "(() => {{ {DEEP_JS} const el = document.querySelector({sel}) || deepQuery({sel}); if (!el) return null; el.scrollIntoView({{ block: 'center', inline: 'center' }}); const r = el.getBoundingClientRect(); return {{ x: r.x, y: r.y, width: r.width, height: r.height }}; }})()"
            ),
            context_id,
        )?;
        let bbox = if refreshed.is_null() {
            chosen.get("bbox").cloned().unwrap_or(Value::Null)
        } else {
            refreshed
        };
        let element = ElementInfo {
            reference: chosen
                .get("ref")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            element_type: ElementType::parse(
                chosen
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("other"),
            ),
            tag: chosen
                .get("tag")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            text: chosen
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_string),
            role: chosen
                .get("role")
                .and_then(Value::as_str)
                .map(str::to_string),
            accessible_name: chosen
                .get("accessible_name")
                .and_then(Value::as_str)
                .map(str::to_string),
            label: chosen
                .get("label")
                .and_then(Value::as_str)
                .map(str::to_string),
            placeholder: chosen
                .get("placeholder")
                .and_then(Value::as_str)
                .map(str::to_string),
            name_attr: None,
            input_type: chosen
                .get("input_type")
                .and_then(Value::as_str)
                .map(str::to_string),
            href: None,
            selector: Some(selector),
            visible: chosen
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            enabled: chosen
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            bounding_box: Some(BoundingBox {
                x: bbox.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                y: bbox.get("y").and_then(Value::as_f64).unwrap_or(0.0),
                width: bbox.get("width").and_then(Value::as_f64).unwrap_or(0.0),
                height: bbox.get("height").and_then(Value::as_f64).unwrap_or(0.0),
            }),
        };
        return Ok(LocatorOutcome {
            element,
            strategy: if name.is_some() {
                "role+name".to_string()
            } else {
                strategy.to_string()
            },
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
                .map(|(s, _, _)| *s)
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
    // Poll cadence: when the element exists and only stability is
    // outstanding, re-check after one frame (~16ms) instead of the
    // full 50ms search cadence — measured click latency was dominated
    // by the fixed 50ms sleep. Not-found/disabled keep 50ms so a
    // long wait does not busy-poll the page.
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
                    // Fast stability check: one frame later, re-read
                    // only this element's box/enabled by its hit
                    // selector instead of a second full locator scan
                    // (the helpers script is ~27 KB and re-parsing it
                    // per poll dominated click latency). If it moved,
                    // fall through to the full resolve loop.
                    if let Some(selector) = out.element.selector.clone() {
                        std::thread::sleep(std::time::Duration::from_millis(16));
                        if let Ok(sel) = js_str(&selector) {
                            let expr = format!(
                                "(() => {{ {DEEP_JS} const el = document.querySelector({sel}) || deepQuery({sel}); if (!el) return null; const r = el.getBoundingClientRect(); const cs = getComputedStyle(el); return {{ x: r.x, y: r.y, width: r.width, height: r.height, visible: r.width > 0 && r.height > 0 && cs.visibility !== 'hidden' && cs.display !== 'none', enabled: !el.disabled && el.getAttribute('aria-disabled') !== 'true' }}; }})()"
                            );
                            if let Ok(v) = evaluate_in(conn, &expr, context_id) {
                                if !v.is_null() {
                                    let key2 = (
                                        v.get("x").and_then(Value::as_f64).unwrap_or(0.0).round()
                                            as i64,
                                        v.get("y").and_then(Value::as_f64).unwrap_or(0.0).round()
                                            as i64,
                                        v.get("width")
                                            .and_then(Value::as_f64)
                                            .unwrap_or(0.0)
                                            .round() as i64,
                                        v.get("height")
                                            .and_then(Value::as_f64)
                                            .unwrap_or(0.0)
                                            .round() as i64,
                                    );
                                    let visible =
                                        v.get("visible").and_then(Value::as_bool).unwrap_or(false);
                                    let enabled =
                                        v.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                                    if visible && (!require_enabled || enabled) && Some(key2) == key
                                    {
                                        let mut out = out;
                                        out.element.bounding_box = Some(BoundingBox {
                                            x: v.get("x").and_then(Value::as_f64).unwrap_or(0.0),
                                            y: v.get("y").and_then(Value::as_f64).unwrap_or(0.0),
                                            width: v
                                                .get("width")
                                                .and_then(Value::as_f64)
                                                .unwrap_or(0.0),
                                            height: v
                                                .get("height")
                                                .and_then(Value::as_f64)
                                                .unwrap_or(0.0),
                                        });
                                        return Ok(out);
                                    }
                                    last_box = Some(key2);
                                }
                            }
                        }
                    }
                    blocker = "element is still moving (layout/animation)".to_string();
                    if last_box.is_none() {
                        last_box = key;
                    }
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
        "(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el) return null; el.scrollIntoView({{ block: 'center', inline: 'center' }}); const r = el.getBoundingClientRect(); return {{ x: r.x + r.width / 2, y: r.y + r.height / 2 }}; }})()"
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
    let expr = format!("(() => {{ {DEEP_JS} const el = deepQuery({sel}); if (!el) return false; el.focus(); return true; }})()");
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
    Ok(evaluate(
        conn,
        &format!("(() => {{ {DEEP_JS} return !!deepQuery({sel}); }})()"),
    )?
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
