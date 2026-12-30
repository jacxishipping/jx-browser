//! Compact, agent-oriented page representation built from DOM snapshots.

use jx_core::{ElementInfo, ElementType};
use jx_dom::ElementSnapshot;
use serde::{Deserialize, Serialize};

const MAX_LABEL_CHARS: usize = 120;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactPage {
    pub url: String,
    pub title: String,
    pub elements: Vec<CompactElement>,
    /// Elements dropped because of the `max_elements` cap.
    pub omitted: usize,
    /// Monotonic id assigned by the page that produced this snapshot
    /// (0 when built standalone). Pass it back as `since` to get only
    /// what changed instead of the whole page again.
    #[serde(default)]
    pub snapshot_id: u64,
}

/// What changed between two compact snapshots, keyed by stable ref.
/// This is the token-saving view: after an action, an agent usually
/// needs the delta, not another full page dump.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactDiff {
    pub url: String,
    pub title: String,
    /// Id of the snapshot this diff was computed from.
    pub since: u64,
    /// Id of the new snapshot; pass as `since` next time.
    pub snapshot_id: u64,
    /// Elements present now that were not in the previous snapshot.
    pub added: Vec<CompactElement>,
    /// Elements whose label/value/href/actions changed (new state).
    pub changed: Vec<CompactElement>,
    /// Refs present before and gone now.
    pub removed: Vec<String>,
    /// Elements identical in both snapshots.
    pub unchanged: usize,
    pub omitted: usize,
}

/// Diff `current` against `previous` by stable element ref.
pub fn diff(previous: &CompactPage, current: &CompactPage) -> CompactDiff {
    use std::collections::HashMap;
    let prev: HashMap<&str, &CompactElement> = previous
        .elements
        .iter()
        .map(|e| (e.r#ref.as_str(), e))
        .collect();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    let mut unchanged = 0usize;
    for el in &current.elements {
        match prev.get(el.r#ref.as_str()) {
            None => added.push(el.clone()),
            Some(old) if *old != el => changed.push(el.clone()),
            Some(_) => unchanged += 1,
        }
    }
    let cur: std::collections::HashSet<&str> =
        current.elements.iter().map(|e| e.r#ref.as_str()).collect();
    let removed = previous
        .elements
        .iter()
        .filter(|e| !cur.contains(e.r#ref.as_str()))
        .map(|e| e.r#ref.clone())
        .collect();
    CompactDiff {
        url: current.url.clone(),
        title: current.title.clone(),
        since: previous.snapshot_id,
        snapshot_id: current.snapshot_id,
        added,
        changed,
        removed,
        unchanged,
        omitted: current.omitted,
    }
}

/// Render a diff as terse markdown.
pub fn diff_to_markdown(d: &CompactDiff) -> String {
    let mut out = String::new();
    if !d.title.is_empty() {
        out.push_str(&format!("# {}\n", d.title));
    }
    out.push_str(&format!(
        "{}\n(diff since snapshot {}: {} added, {} changed, {} removed, {} unchanged)\n",
        d.url,
        d.since,
        d.added.len(),
        d.changed.len(),
        d.removed.len(),
        d.unchanged
    ));
    for (mark, els) in [("+", &d.added), ("~", &d.changed)] {
        for el in els {
            let action = el.actions.first().map_or("none", String::as_str);
            out.push_str(&format!(
                "{mark} [ref={}] {} \"{}\" -> {action}\n",
                el.r#ref, el.r#type, el.label
            ));
        }
    }
    for r in &d.removed {
        out.push_str(&format!("- [ref={r}]\n"));
    }
    out
}

/// One actionable element in a [`CompactPage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactElement {
    #[serde(rename = "ref")]
    pub r#ref: String,
    #[serde(rename = "type")]
    pub r#type: String,
    pub label: String,
    /// ARIA role (explicit or implicit), when known — lets an agent
    /// pick a role+name locator instead of relying on the ref.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Accessible name, when it differs from `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Associated `<label>` text, when it differs from `label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label_text: Option<String>,
    /// Placeholder, when it differs from `label`/`value`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub href: Option<String>,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompressOptions {
    pub max_elements: usize,
    pub include_hidden: bool,
    pub include_hrefs: bool,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            max_elements: 200,
            include_hidden: false,
            include_hrefs: true,
        }
    }
}

/// Compress a snapshot into a [`CompactPage`], preserving element order.
pub fn compress(snapshot: &ElementSnapshot, opts: &CompressOptions) -> CompactPage {
    let mut elements = Vec::new();
    let mut omitted = 0usize;
    for el in &snapshot.elements {
        if !opts.include_hidden && !el.visible {
            continue;
        }
        let label = derive_label(el);
        let value = derive_value(el);
        if label.is_empty() && value.is_none() {
            continue;
        }
        if elements.len() >= opts.max_elements {
            omitted += 1;
            continue;
        }
        let distinct = |v: &Option<String>| {
            v.as_deref()
                .map(normalize)
                .filter(|x| !x.is_empty() && *x != label)
        };
        let placeholder = distinct(&el.placeholder).filter(|x| Some(x) != value.as_ref());
        elements.push(CompactElement {
            r#ref: el.reference.clone(),
            r#type: type_name(el.element_type).to_string(),
            role: el
                .role
                .clone()
                .filter(|r| !r.is_empty() && r != type_name(el.element_type)),
            name: distinct(&el.accessible_name),
            label_text: distinct(&el.label),
            placeholder,
            label,
            value,
            href: el.href.clone().filter(|_| opts.include_hrefs),
            actions: actions_for(el),
        });
    }
    CompactPage {
        url: snapshot.url.clone(),
        title: snapshot.title.clone(),
        elements,
        omitted,
        snapshot_id: 0,
    }
}

/// Serialize a compact page as JSON.
pub fn to_json(page: &CompactPage) -> String {
    serde_json::to_string(page).unwrap_or_default()
}

/// Render a compact page as terse markdown: a header, then one line per
/// element (e.g. `[ref=e3] button "Sign in" -> click`).
pub fn to_markdown(page: &CompactPage) -> String {
    let mut out = String::new();
    if !page.title.is_empty() {
        out.push_str(&format!("# {}\n", page.title));
    }
    if !page.url.is_empty() {
        out.push_str(&format!("{}\n", page.url));
    }
    for el in &page.elements {
        let action = el.actions.first().map_or("none", String::as_str);
        let href = el.href.as_deref().map(|h| format!(" ({h})"));
        let href = href.as_deref().unwrap_or_default();
        let role = el
            .role
            .as_deref()
            .filter(|r| *r != el.r#type)
            .map(|r| format!(" role={r}"))
            .unwrap_or_default();
        out.push_str(&format!(
            "[ref={}] {} \"{}\"{role}{href} -> {action}\n",
            el.r#ref, el.r#type, el.label
        ));
    }
    if page.omitted > 0 {
        out.push_str(&format!("({} more elements omitted)\n", page.omitted));
    }
    out
}

fn normalize(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_LABEL_CHARS)
        .collect::<String>()
        .trim_end()
        .to_string()
}

/// First non-empty of text, accessible_name, label, placeholder, name_attr.
fn derive_label(el: &ElementInfo) -> String {
    let candidates = [
        &el.text,
        &el.accessible_name,
        &el.label,
        &el.placeholder,
        &el.name_attr,
    ];
    candidates
        .into_iter()
        .flatten()
        .map(|s| normalize(s))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

fn derive_value(el: &ElementInfo) -> Option<String> {
    (el.element_type == ElementType::Input)
        .then(|| el.placeholder.as_deref().map(normalize))
        .flatten()
        .filter(|s| !s.is_empty())
}

fn type_name(t: ElementType) -> &'static str {
    match t {
        ElementType::Button => "button",
        ElementType::Link => "link",
        ElementType::Input => "input",
        ElementType::Textarea => "textarea",
        ElementType::Select => "select",
        ElementType::Checkbox => "checkbox",
        ElementType::Radio => "radio",
        ElementType::Dialog => "dialog",
        ElementType::Navigation => "navigation",
        ElementType::Form => "form",
        ElementType::Custom => "custom",
        ElementType::Other => "other",
    }
}

fn actions_for(el: &ElementInfo) -> Vec<String> {
    if !el.enabled {
        return Vec::new();
    }
    let action = match el.element_type {
        ElementType::Button | ElementType::Link => "click",
        ElementType::Input | ElementType::Textarea => "fill",
        ElementType::Select => "select",
        ElementType::Checkbox | ElementType::Radio => "check",
        ElementType::Dialog => "dismiss",
        _ => "interact",
    };
    vec![action.to_string()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn elem(ref_: &str, t: ElementType, text: Option<&str>) -> ElementInfo {
        ElementInfo {
            reference: ref_.into(),
            element_type: t,
            tag: "div".into(),
            text: text.map(str::to_string),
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

    fn snap(elements: Vec<ElementInfo>) -> ElementSnapshot {
        ElementSnapshot {
            url: "https://example.com/".into(),
            title: "Example".into(),
            elements,
            truncated: 0,
        }
    }

    fn opts(max: usize, hidden: bool, hrefs: bool) -> CompressOptions {
        CompressOptions {
            max_elements: max,
            include_hidden: hidden,
            include_hrefs: hrefs,
        }
    }

    #[test]
    fn drops_invisible_unless_included() {
        let mut hidden = elem("e2", ElementType::Button, Some("Hidden"));
        hidden.visible = false;
        let s = snap(vec![elem("e1", ElementType::Button, Some("Shown")), hidden]);
        assert_eq!(compress(&s, &CompressOptions::default()).elements.len(), 1);
        let p = compress(&s, &opts(200, true, true));
        assert_eq!(p.elements.len(), 2);
        assert_eq!(p.elements[1].r#ref, "e2");
    }

    #[test]
    fn drops_elements_without_label_signal() {
        let mut blank = elem("e3", ElementType::Button, Some("   "));
        blank.accessible_name = Some(String::new());
        let s = snap(vec![
            elem("e1", ElementType::Button, Some("Real")),
            elem("e2", ElementType::Button, None),
            blank,
        ]);
        let p = compress(&s, &CompressOptions::default());
        assert_eq!(p.elements.len(), 1);
        assert_eq!(p.elements[0].label, "Real");
    }

    #[test]
    fn label_fallback_order_and_normalization() {
        let mut els = Vec::new();
        for (i, text) in [Some(" Sign  in "), Some("   "), None, None, None]
            .into_iter()
            .enumerate()
        {
            let mut e = elem(&format!("e{}", i + 1), ElementType::Button, text);
            e.accessible_name = (i < 2).then(|| "Access".to_string());
            e.label = (i < 3).then(|| "Label".to_string());
            e.placeholder = (i < 4).then(|| "Place".to_string());
            e.name_attr = Some("Name".into());
            els.push(e);
        }
        let p = compress(&snap(els), &CompressOptions::default());
        let labels: Vec<_> = p.elements.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["Sign in", "Access", "Label", "Place", "Name"]);
        let long = "x".repeat(200);
        let p = compress(
            &snap(vec![elem("e6", ElementType::Button, Some(&long))]),
            &CompressOptions::default(),
        );
        assert_eq!(p.elements[0].label.chars().count(), MAX_LABEL_CHARS);
    }

    #[test]
    fn actions_mapping_and_disabled() {
        let cases = [
            (ElementType::Button, "click"),
            (ElementType::Link, "click"),
            (ElementType::Input, "fill"),
            (ElementType::Textarea, "fill"),
            (ElementType::Select, "select"),
            (ElementType::Checkbox, "check"),
            (ElementType::Radio, "check"),
            (ElementType::Dialog, "dismiss"),
            (ElementType::Other, "interact"),
        ];
        let mut els: Vec<_> = cases
            .iter()
            .enumerate()
            .map(|(i, (t, _))| elem(&format!("e{}", i + 1), *t, Some("X")))
            .collect();
        let mut off = elem("e10", ElementType::Button, Some("Off"));
        off.enabled = false;
        els.push(off);
        let p = compress(&snap(els), &CompressOptions::default());
        for (i, (t, action)) in cases.iter().enumerate() {
            assert_eq!(p.elements[i].r#type, type_name(*t));
            assert_eq!(p.elements[i].actions, [*action]);
        }
        assert!(p.elements[9].actions.is_empty());
    }

    #[test]
    fn compact_carries_role_name_label_placeholder_signals() {
        let mut input = elem("e1", ElementType::Input, None);
        input.role = Some("textbox".into());
        input.accessible_name = Some("Email address".into());
        input.label = Some("Email address".into());
        input.placeholder = Some("you@example.com".into());
        let mut button = elem("e2", ElementType::Button, Some("Save"));
        button.role = Some("button".into());
        button.accessible_name = Some("Save".into());
        let p = compress(&snap(vec![input, button]), &CompressOptions::default());
        // role kept when it differs from type; name/label/placeholder
        // kept only when they add signal beyond the display label.
        assert_eq!(p.elements[0].role.as_deref(), Some("textbox"));
        assert_eq!(p.elements[0].value.as_deref(), Some("you@example.com"));
        assert_eq!(p.elements[1].role, None);
        assert_eq!(p.elements[1].name, None);
        let json = to_json(&p);
        assert!(json.contains("\"role\":\"textbox\""), "{json}");
    }

    #[test]
    fn json_roundtrip_and_optional_fields() {
        let mut input = elem("e1", ElementType::Input, None);
        input.placeholder = Some("you@example.com".into());
        let mut link = elem("e2", ElementType::Link, Some("Sign in"));
        link.href = Some("/home".into());
        let s = snap(vec![input, link]);
        let p = compress(&s, &CompressOptions::default());
        assert_eq!(p.elements[0].value.as_deref(), Some("you@example.com"));
        assert_eq!(p.elements[1].href.as_deref(), Some("/home"));
        let json = to_json(&p);
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["url"], "https://example.com/");
        assert_eq!(v["title"], "Example");
        assert_eq!(v["omitted"], 0);
        assert_eq!(v["elements"][0]["ref"], "e1");
        assert_eq!(v["elements"][0]["type"], "input");
        assert_eq!(v["elements"][0]["label"], "you@example.com");
        assert_eq!(v["elements"][0]["value"], "you@example.com");
        assert_eq!(v["elements"][1]["href"], "/home");
        assert_eq!(v["elements"][1]["actions"][0], "click");
        assert!(v["elements"][0].get("href").is_none());
        assert_eq!(serde_json::from_str::<CompactPage>(&json).unwrap(), p);
        assert!(compress(&s, &opts(200, false, false)).elements[1]
            .href
            .is_none());
    }

    #[test]
    fn markdown_has_ref_and_label() {
        let md = to_markdown(&compress(
            &snap(vec![elem("e3", ElementType::Button, Some("Sign in"))]),
            &CompressOptions::default(),
        ));
        assert!(md.contains("[ref=e3]"), "md was: {md}");
        assert!(md.contains("Sign in"), "md was: {md}");
    }

    #[test]
    fn max_elements_cap_sets_omitted() {
        let mut els: Vec<_> = (1..=5)
            .map(|i| elem(&format!("e{i}"), ElementType::Button, Some("Go")))
            .collect();
        let mut hidden = elem("e9", ElementType::Button, Some("Hidden"));
        hidden.visible = false;
        els.push(hidden);
        let p = compress(&snap(els), &opts(2, false, true));
        assert_eq!(p.elements.len(), 2);
        assert_eq!(p.elements[0].r#ref, "e1");
        assert_eq!(p.elements[1].r#ref, "e2");
        assert_eq!(p.omitted, 3);
    }

    #[test]
    fn diff_reports_added_changed_removed() {
        let prev = compress(
            &snap(vec![
                elem("e1", ElementType::Button, Some("Save")),
                elem("e2", ElementType::Button, Some("Cancel")),
                elem("e3", ElementType::Link, Some("Home")),
            ]),
            &CompressOptions::default(),
        );
        let mut cur = compress(
            &snap(vec![
                elem("e1", ElementType::Button, Some("Saved")),
                elem("e3", ElementType::Link, Some("Home")),
                elem("e4", ElementType::Button, Some("New")),
            ]),
            &CompressOptions::default(),
        );
        cur.snapshot_id = 7;
        let d = diff(&prev, &cur);
        assert_eq!(d.snapshot_id, 7);
        assert_eq!(d.added.len(), 1);
        assert_eq!(d.added[0].r#ref, "e4");
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.changed[0].label, "Saved");
        assert_eq!(d.removed, ["e2"]);
        assert_eq!(d.unchanged, 1);
        let md = diff_to_markdown(&d);
        assert!(md.contains("+ [ref=e4]"), "md: {md}");
        assert!(md.contains("- [ref=e2]"), "md: {md}");
    }

    #[test]
    fn compression_ratio_under_half() {
        let els: Vec<_> = (1..=50)
            .map(|i| {
                let mut e = elem(
                    &format!("e{i}"),
                    ElementType::Button,
                    Some(&format!("Action number {i}")),
                );
                e.selector = Some(format!(
                    "main > section > div:nth-of-type({i}) > button[data-action=\"{i}\"]"
                ));
                e.role = Some("button".into());
                e
            })
            .collect();
        let raw = serde_json::to_string(&els).unwrap().len();
        let compact = to_json(&compress(&snap(els), &CompressOptions::default()));
        assert!(
            compact.len() < raw / 2,
            "compact={} raw={raw}",
            compact.len()
        );
    }
}
