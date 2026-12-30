//! Accessibility audit: a bounded, honest subset of checks.
//!
//! Two sources, labelled in the result:
//! - The CDP accessibility tree: interactive roles (button, link,
//!   textbox, ...) whose accessible name is empty. This is the name
//!   assistive technology actually announces, computed by Chromium.
//! - A fixed in-page program over the composed tree (open shadow
//!   roots pierced, closed roots invisible): images without `alt`,
//!   form controls without a label, heading order/emptiness,
//!   generic link text, duplicate ids, missing `lang`, positive
//!   `tabindex`, focusable content under `aria-hidden`, and text
//!   contrast where it is honestly computable (solid foreground and
//!   background colors; gradients/images/alpha stacks are skipped,
//!   never guessed).
//!
//! This is NOT a WCAG conformance verdict and does not claim to be:
//! the result carries the exact check list that ran and a note that
//! passing means only "none of these checks fired". No arbitrary JS
//! path exists here; the program is fixed. READ permission.
//!
//! Bounds: composed scan <= 20k elements, contrast checks <= 2000
//! text elements, findings returned <= `max_findings` (clamped
//! 1..=500, default 100) with per-check/per-severity totals counted
//! over everything found, selector/snippet strings truncated.

use jx_cdp::CdpConnection;
use jx_core::JxResult;
use serde_json::{json, Map, Value};

/// Interactive AX roles that must carry an accessible name.
const NAMED_ROLES: &[&str] = &[
    "button",
    "link",
    "textbox",
    "searchbox",
    "checkbox",
    "radio",
    "combobox",
    "listbox",
    "slider",
    "spinbutton",
    "switch",
    "tab",
    "menuitem",
    "menuitemcheckbox",
    "menuitemradio",
    "option",
    "treeitem",
];

pub const CHECKS: &[&str] = &[
    "interactive_missing_name",
    "img_missing_alt",
    "form_control_missing_label",
    "heading_order_skip",
    "empty_heading",
    "missing_h1",
    "multiple_h1",
    "generic_link_text",
    "duplicate_id",
    "html_missing_lang",
    "positive_tabindex",
    "aria_hidden_focusable",
    "low_contrast",
];

fn severity_rank(sev: &str) -> u8 {
    match sev {
        "serious" => 0,
        "moderate" => 1,
        "minor" => 2,
        _ => 3,
    }
}

/// Findings from the AX tree: unnamed interactive nodes. Pure over
/// the CDP node list so it is unit-testable without a browser.
/// Node values (typed text) are never copied into findings.
pub fn ax_findings(nodes: &[Value]) -> (Vec<Value>, usize) {
    let mut findings = Vec::new();
    let mut interactive = 0usize;
    for node in nodes {
        if node
            .get("ignored")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let role = node
            .pointer("/role/value")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !NAMED_ROLES.contains(&role) {
            continue;
        }
        // Disabled controls are still announced; they still need a
        // name. Hidden ones arrive as ignored and are skipped above.
        interactive += 1;
        let name = node
            .pointer("/name/value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if name.is_empty() {
            findings.push(json!({
                "check": "interactive_missing_name",
                "severity": "serious",
                "source": "accessibility_tree",
                "role": role,
                "selector": Value::Null,
                "message": format!("{role} has no accessible name"),
            }));
        }
    }
    (findings, interactive)
}

/// Run the audit. `ax_nodes` is `None` inside a frame (the CDP AX
/// tree covers the whole page, so attributing it to one frame would
/// be wrong); the DOM checks still run in the frame's context.
pub fn audit(
    conn: &mut CdpConnection,
    max_findings: Option<usize>,
    ax_nodes: Option<&[Value]>,
    context_id: Option<i64>,
) -> JxResult<Value> {
    let max_findings = max_findings.unwrap_or(100).clamp(1, 500);
    let dom = jx_dom::dom::evaluate_in(conn, &audit_js(), context_id)?;
    let mut findings: Vec<Value> = dom
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut by_check: Map<String, Value> = dom
        .get("by_check")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut ax_summary = Value::Null;
    if let Some(nodes) = ax_nodes {
        let (ax, interactive) = ax_findings(nodes);
        if !ax.is_empty() {
            let cur = by_check
                .get("interactive_missing_name")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            by_check.insert(
                "interactive_missing_name".into(),
                json!(cur + ax.len() as u64),
            );
        }
        ax_summary = json!({
            "nodes": nodes.len(),
            "interactive": interactive,
            "unnamed_interactive": ax.len(),
        });
        findings.extend(ax);
    }
    // Totals by severity over everything found (DOM counts come from
    // by_check, which the in-page program maintains past its own
    // findings cap; severity is fixed per check).
    let mut by_severity: Map<String, Value> = Map::new();
    let mut total = 0u64;
    for (check, count) in &by_check {
        let n = count.as_u64().unwrap_or(0);
        total += n;
        let sev = severity_of(check);
        let cur = by_severity.get(sev).and_then(Value::as_u64).unwrap_or(0);
        by_severity.insert(sev.into(), json!(cur + n));
    }
    findings.sort_by(|a, b| {
        let ra = severity_rank(a.get("severity").and_then(Value::as_str).unwrap_or("info"));
        let rb = severity_rank(b.get("severity").and_then(Value::as_str).unwrap_or("info"));
        ra.cmp(&rb).then_with(|| {
            a.get("check")
                .and_then(Value::as_str)
                .unwrap_or("")
                .cmp(b.get("check").and_then(Value::as_str).unwrap_or(""))
        })
    });
    let truncated = total.saturating_sub(max_findings.min(findings.len()) as u64);
    findings.truncate(max_findings);
    Ok(json!({
        "findings": findings,
        "total": total,
        "returned": findings.len(),
        "truncated": truncated,
        "by_severity": by_severity,
        "by_check": by_check,
        "checks_run": CHECKS,
        "scanned": dom.get("scanned").cloned().unwrap_or(Value::Null),
        "scan_truncated": dom.get("scan_truncated").cloned().unwrap_or(json!(false)),
        "accessibility_tree": ax_summary,
        "note": "Subset audit, not a WCAG conformance verdict: passing means none of checks_run fired. Contrast is only reported where solid fg/bg colors make it computable; closed shadow roots and cross-frame content are not scanned (audit a frame via frame_id).",
    }))
}

fn severity_of(check: &str) -> &'static str {
    match check {
        "interactive_missing_name"
        | "form_control_missing_label"
        | "aria_hidden_focusable"
        | "low_contrast" => "serious",
        "img_missing_alt" | "duplicate_id" | "html_missing_lang" | "heading_order_skip" => {
            "moderate"
        }
        "empty_heading" | "generic_link_text" | "positive_tabindex" => "minor",
        _ => "info",
    }
}

fn audit_js() -> String {
    format!(
        r#"(() => {{ {deep}
  const findings = [];
  const byCheck = {{}};
  const add = (check, severity, selector, message, extra) => {{
    byCheck[check] = (byCheck[check] || 0) + 1;
    if (findings.length < 1000) findings.push(Object.assign(
      {{ check, severity, source: 'dom', selector: selector || null, message }}, extra || {{}}));
  }};
  const clip = (s, n) => (s || '').replace(/\s+/g, ' ').trim().slice(0, n);
  const selectorOf = (el) => {{
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && parts.length < 6) {{
      let part = cur.tagName.toLowerCase();
      if (cur.id) part += '#' + cur.id;
      else if (cur.parentElement) {{
        const sibs = Array.from(cur.parentElement.children).filter(c => c.tagName === cur.tagName);
        if (sibs.length > 1) part += ':nth-of-type(' + (sibs.indexOf(cur) + 1) + ')';
      }}
      parts.unshift(part);
      if (cur.parentElement) {{ cur = cur.parentElement; continue; }}
      const root = cur.getRootNode ? cur.getRootNode() : null;
      if (root && root.host) {{ parts.unshift('>>'); cur = root.host; continue; }}
      break;
    }}
    return parts.join(' ').slice(0, 200);
  }};
  const visible = (el) => typeof el.checkVisibility !== 'function' ||
    el.checkVisibility({{ checkOpacity: true, checkVisibilityCSS: true }});
  const all = deepAll(20000);
  const scanTruncated = all.length >= 20000;

  if (!document.documentElement.getAttribute('lang')) {{
    add('html_missing_lang', 'moderate', 'html', 'html element has no lang attribute');
  }}

  const idCounts = new Map();
  for (const el of all) if (el.id) idCounts.set(el.id, (idCounts.get(el.id) || 0) + 1);
  for (const [id, n] of idCounts) {{
    if (n > 1) add('duplicate_id', 'moderate', '#' + id,
      'id "' + clip(id, 60) + '" used ' + n + ' times (label/aria references are ambiguous)');
  }}

  let images = 0, controls = 0, headings = 0, prevLevel = 0, h1s = 0;
  const generic = new Set(['click here','here','link','more','read more','this','go','details']);
  for (const el of all) {{
    const tag = el.tagName;
    if (tag === 'IMG' || (tag === 'INPUT' && el.type === 'image')) {{
      images += 1;
      const role = (el.getAttribute('role') || '').toLowerCase();
      if (!el.hasAttribute('alt') && role !== 'presentation' && role !== 'none' &&
          el.getAttribute('aria-hidden') !== 'true') {{
        add('img_missing_alt', 'moderate', selectorOf(el),
          'image has no alt attribute (use alt="" only if purely decorative)');
      }}
    }}
    if ((tag === 'INPUT' && !['hidden','submit','button','reset','image'].includes(el.type)) ||
        tag === 'SELECT' || tag === 'TEXTAREA') {{
      controls += 1;
      const labelled = (el.labels && el.labels.length > 0) ||
        clip(el.getAttribute('aria-label'), 10) ||
        (el.getAttribute('aria-labelledby') || '').split(/\s+/).filter(Boolean)
          .some(id => {{ const t = byIdInRoot(el, id); return t && clip(t.textContent, 10); }});
      if (!labelled) {{
        add('form_control_missing_label', 'serious', selectorOf(el),
          'form control has no label (placeholder/title do not count)');
      }}
    }}
    if (/^H[1-6]$/.test(tag)) {{
      headings += 1;
      const level = Number(tag[1]);
      if (level === 1) h1s += 1;
      if (prevLevel && level > prevLevel + 1) {{
        add('heading_order_skip', 'moderate', selectorOf(el),
          'heading level jumps h' + prevLevel + ' -> h' + level,
          {{ snippet: clip(deepText(el, 200), 80) }});
      }}
      if (!clip(deepText(el, 200), 10)) {{
        add('empty_heading', 'minor', selectorOf(el), 'heading has no text');
      }}
      prevLevel = level;
    }}
    if (tag === 'A' && el.hasAttribute('href')) {{
      const text = clip(deepText(el, 200), 80).toLowerCase();
      if (generic.has(text)) {{
        add('generic_link_text', 'minor', selectorOf(el),
          'link text "' + text + '" does not describe the destination');
      }}
    }}
    const ti = el.getAttribute && el.getAttribute('tabindex');
    if (ti !== null && ti !== undefined && Number(ti) > 0) {{
      add('positive_tabindex', 'minor', selectorOf(el),
        'positive tabindex=' + ti + ' breaks natural tab order');
    }}
    if (el.getAttribute && el.getAttribute('aria-hidden') === 'true') {{
      const focusable = 'a[href],button,input,select,textarea,[tabindex]:not([tabindex="-1"])';
      const hit = (el.matches && el.matches(focusable)) ||
        (el.querySelector && el.querySelector(focusable)) ||
        (el.shadowRoot && el.shadowRoot.querySelector(focusable));
      if (hit) add('aria_hidden_focusable', 'serious', selectorOf(el),
        'aria-hidden subtree contains focusable content');
    }}
  }}
  if (headings > 0 && h1s === 0) {{
    add('missing_h1', 'info', null, 'page has headings but no h1');
  }}
  if (h1s > 1) {{
    add('multiple_h1', 'info', null, 'page has ' + h1s + ' h1 headings');
  }}

  // Contrast: only where honestly computable. Solid fg over a
  // solid bg found by walking composed ancestors; any
  // background-image or unparseable color before a solid bg means
  // "unknown" and the element is skipped, never guessed. The
  // canvas default (white) applies only when no ancestor paints.
  const parseColor = (s) => {{
    const m = /^rgba?\(([^)]+)\)$/.exec(s || '');
    if (!m) return null;
    const p = m[1].split(',').map(v => parseFloat(v));
    if (p.length < 3 || p.some(Number.isNaN)) return null;
    return {{ r: p[0], g: p[1], b: p[2], a: p.length > 3 ? p[3] : 1 }};
  }};
  const lum = (c) => {{
    const f = (v) => {{ v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }};
    return 0.2126 * f(c.r) + 0.7152 * f(c.g) + 0.0722 * f(c.b);
  }};
  const over = (fg, bg) => ({{
    r: fg.r * fg.a + bg.r * (1 - fg.a),
    g: fg.g * fg.a + bg.g * (1 - fg.a),
    b: fg.b * fg.a + bg.b * (1 - fg.a), a: 1 }});
  let contrastChecked = 0, contrastSkipped = 0;
  for (const el of all) {{
    if (contrastChecked >= 2000) break;
    const directText = Array.from(el.childNodes || [])
      .some(n => n.nodeType === 3 && n.nodeValue.trim());
    if (!directText || !visible(el)) continue;
    const style = getComputedStyle(el);
    const fg = parseColor(style.color);
    if (!fg) {{ contrastSkipped += 1; continue; }}
    let bg = null, unknown = false, cur = el;
    while (cur && cur.nodeType === 1) {{
      const cs = getComputedStyle(cur);
      if (cs.backgroundImage && cs.backgroundImage !== 'none') {{ unknown = true; break; }}
      const c = parseColor(cs.backgroundColor);
      if (c && c.a >= 1) {{ bg = c; break; }}
      if (c && c.a > 0) {{ unknown = true; break; }}
      if (cur.parentElement) {{ cur = cur.parentElement; continue; }}
      const root = cur.getRootNode ? cur.getRootNode() : null;
      cur = root && root.host ? root.host : null;
    }}
    if (unknown) {{ contrastSkipped += 1; continue; }}
    if (!bg) bg = {{ r: 255, g: 255, b: 255, a: 1 }};
    const solidFg = fg.a >= 1 ? fg : over(fg, bg);
    const ratio = (Math.max(lum(solidFg), lum(bg)) + 0.05) /
                  (Math.min(lum(solidFg), lum(bg)) + 0.05);
    contrastChecked += 1;
    const size = parseFloat(style.fontSize) || 16;
    const weight = parseInt(style.fontWeight, 10) || 400;
    const large = size >= 24 || (size >= 18.66 && weight >= 700);
    const threshold = large ? 3 : 4.5;
    if (ratio < threshold) {{
      add('low_contrast', 'serious', selectorOf(el),
        'text contrast ' + ratio.toFixed(2) + ':1 is below ' + threshold + ':1' +
          (large ? ' (large text)' : ''),
        {{ snippet: clip(el.textContent, 80),
           ratio: Math.round(ratio * 100) / 100, threshold }});
    }}
  }}

  return {{
    findings,
    by_check: byCheck,
    scanned: {{ elements: all.length, images, controls, headings,
                contrast_checked: contrastChecked,
                contrast_skipped_unknown: contrastSkipped }},
    scan_truncated: scanTruncated,
  }};
}})()"#,
        deep = jx_dom::dom::DEEP_JS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ax_findings_flag_unnamed_interactive_only() {
        let nodes = vec![
            json!({"role": {"value": "button"}, "name": {"value": ""}}),
            json!({"role": {"value": "button"}, "name": {"value": "Save"}}),
            json!({"role": {"value": "textbox"}, "name": {"value": "  "},
                   "value": {"value": "secret typed text"}}),
            json!({"role": {"value": "heading"}, "name": {"value": ""}}),
            json!({"role": {"value": "link"}, "name": {"value": ""}, "ignored": true}),
            json!({"role": {"value": "generic"}, "name": {"value": ""}}),
        ];
        let (findings, interactive) = ax_findings(&nodes);
        assert_eq!(interactive, 3);
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f["severity"] == "serious"));
        // Typed values never leak into findings.
        assert!(!serde_json::to_string(&findings).unwrap().contains("secret"));
    }

    #[test]
    fn severity_mapping_covers_checks() {
        for check in CHECKS {
            assert_ne!(severity_of(check), "", "{check}");
        }
        assert_eq!(severity_of("low_contrast"), "serious");
        assert_eq!(severity_of("missing_h1"), "info");
    }
}
