//! Structured extraction: a declarative field schema evaluated
//! against the page in one bounded in-page pass.
//!
//! The caller describes *what* to pull out (field name, locator,
//! type, required, list/object nesting); the runtime runs a fixed
//! extraction program with the validated schema as data. There is
//! deliberately no arbitrary-JS path here — that stays behind
//! `browser_evaluate` at ADMIN. Extraction is READ.
//!
//! Semantics (also in docs/api/mcp.md):
//! - Locators use the same strategies and fallback order as actions
//!   (ref, css, test_id, label, placeholder, role+name,
//!   accessible_name, xpath, text), scoped to the enclosing
//!   object/list item, piercing open shadow roots. Unlike actions,
//!   hidden elements match: extraction reads data, it does not act.
//!   A field with no locator reads the scope element itself (the
//!   list item / object element / body at the top level).
//! - Single fields are strict like locators: more than one match is
//!   an `ambiguous` field error unless `nth` picks one.
//! - Field problems never fail the whole call. The result is
//!   `{data, errors}`; each error carries a JSON path
//!   (`products[2].price`), a code, and a message. Missing optional
//!   fields are `null` (empty list for lists); missing/empty
//!   required fields are `missing_required` errors. Schema problems
//!   (unknown keys/types, duplicates, caps) fail the call with
//!   `invalid_argument` before anything runs.
//! - Coercion: `text` is visible composed text (form controls read
//!   their value; password values are never returned), whitespace
//!   collapsed. `number` takes the first numeric token
//!   (`$1,299.00` -> 1299, `4.5 stars` -> 4.5, `50%` -> 50).
//!   `bool` accepts true/yes/on/1/checked and false/no/off/0/
//!   unchecked (checkbox/radio read their checked state). `url`
//!   resolves href/src or text against the page URL and rejects
//!   javascript:/data:/vbscript:/file: schemes. `attr` reads
//!   `getAttribute`. `html` is innerHTML (light DOM; shadow
//!   internals are not serialized). `table` maps header cells to
//!   row objects. `object` scopes subfields; `list` repeats an
//!   item schema (or a scalar `item_type`) per match.
//!
//! Bounds: schema <= 64 KiB serialized, <= 200 fields, nesting
//! depth <= 5, list items <= 1000 per field (default 100), table
//! rows <= 1000 / cols <= 64, text <= 10k chars per value, html
//! <= 64 KiB, attr <= 4 KiB, <= 10k scalar values total, result
//! <= 1 MiB serialized (explicit error past that).

use jx_cdp::CdpConnection;
use jx_core::{ErrorKind, JxError, JxResult, Locator};
use serde_json::{json, Map, Value};

const MAX_SCHEMA_BYTES: usize = 64 * 1024;
const MAX_FIELDS: usize = 200;
const MAX_DEPTH: usize = 5;
const MAX_ITEMS_CAP: usize = 1000;
const DEFAULT_MAX_ITEMS: usize = 100;
const MAX_SCALARS: usize = 10_000;
const MAX_ERRORS: usize = 200;
const MAX_RESULT_BYTES: usize = 1024 * 1024;
const MAX_LOCATOR_CHARS: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldType {
    Text,
    Number,
    Bool,
    Url,
    Attr,
    Html,
    Table,
    Object,
    List,
}

impl FieldType {
    fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "text" => Self::Text,
            "number" => Self::Number,
            "bool" => Self::Bool,
            "url" => Self::Url,
            "attr" => Self::Attr,
            "html" => Self::Html,
            "table" => Self::Table,
            "object" => Self::Object,
            "list" => Self::List,
            _ => return None,
        })
    }
    fn is_scalar(self) -> bool {
        matches!(
            self,
            Self::Text | Self::Number | Self::Bool | Self::Url | Self::Attr | Self::Html
        )
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Number => "number",
            Self::Bool => "bool",
            Self::Url => "url",
            Self::Attr => "attr",
            Self::Html => "html",
            Self::Table => "table",
            Self::Object => "object",
            Self::List => "list",
        }
    }
}

#[derive(Debug, Clone)]
struct Field {
    name: String,
    locator: Option<Locator>,
    ty: FieldType,
    /// Scalar item type for `list` without subfields / `multiple`.
    item_type: FieldType,
    attr: Option<String>,
    required: bool,
    multiple: bool,
    max_items: usize,
    fields: Vec<Field>,
}

fn invalid(msg: impl Into<String>) -> JxError {
    JxError::invalid_argument(msg)
}

fn parse_locator(v: &Value, path: &str) -> JxResult<Locator> {
    let obj = v
        .as_object()
        .ok_or_else(|| invalid(format!("{path}.locator must be an object")))?;
    let mut loc = Locator::default();
    for (k, val) in obj {
        let s = |val: &Value| -> JxResult<String> {
            let s = val
                .as_str()
                .ok_or_else(|| invalid(format!("{path}.locator.{k} must be a string")))?;
            if s.chars().count() > MAX_LOCATOR_CHARS {
                return Err(invalid(format!(
                    "{path}.locator.{k} exceeds {MAX_LOCATOR_CHARS} chars"
                )));
            }
            Ok(s.to_string())
        };
        match k.as_str() {
            "css" => loc.css = Some(s(val)?),
            "xpath" => loc.xpath = Some(s(val)?),
            "text" => loc.text = Some(s(val)?),
            "role" => loc.role = Some(s(val)?),
            "accessible_name" => loc.accessible_name = Some(s(val)?),
            "label" => loc.label = Some(s(val)?),
            "placeholder" => loc.placeholder = Some(s(val)?),
            "test_id" => loc.test_id = Some(s(val)?),
            "ref" => loc.reference = Some(s(val)?),
            "exact" => {
                loc.exact = Some(
                    val.as_bool()
                        .ok_or_else(|| invalid(format!("{path}.locator.exact must be a bool")))?,
                )
            }
            "nth" => {
                let n = val.as_u64().ok_or_else(|| {
                    invalid(format!("{path}.locator.nth must be an integer >= 0"))
                })?;
                if n > 10_000 {
                    return Err(invalid(format!("{path}.locator.nth must be <= 10000")));
                }
                loc.nth = Some(n as usize);
            }
            "coordinates" => {
                return Err(invalid(format!(
                    "{path}.locator.coordinates cannot extract (no element); use an element locator"
                )))
            }
            other => return Err(invalid(format!("{path}.locator: unknown key {other}"))),
        }
    }
    if loc.field_count() == 0 {
        return Err(invalid(format!(
            "{path}.locator must set at least one strategy field"
        )));
    }
    Ok(loc)
}

fn parse_fields(v: &Value, path: &str, depth: usize, budget: &mut usize) -> JxResult<Vec<Field>> {
    if depth > MAX_DEPTH {
        return Err(invalid(format!(
            "extract schema nesting exceeds depth {MAX_DEPTH} at {path}"
        )));
    }
    let arr = v
        .as_array()
        .ok_or_else(|| invalid(format!("{path} must be an array of fields")))?;
    if arr.is_empty() {
        return Err(invalid(format!("{path} must contain at least one field")));
    }
    let mut out = Vec::with_capacity(arr.len());
    let mut seen = std::collections::HashSet::new();
    for (i, fv) in arr.iter().enumerate() {
        *budget += 1;
        if *budget > MAX_FIELDS {
            return Err(invalid(format!(
                "extract schema exceeds {MAX_FIELDS} fields total"
            )));
        }
        let fpath = format!("{path}[{i}]");
        let obj = fv
            .as_object()
            .ok_or_else(|| invalid(format!("{fpath} must be an object")))?;
        for k in obj.keys() {
            if !matches!(
                k.as_str(),
                "name"
                    | "locator"
                    | "css"
                    | "type"
                    | "item_type"
                    | "attr"
                    | "required"
                    | "multiple"
                    | "max_items"
                    | "fields"
            ) {
                return Err(invalid(format!("{fpath}: unknown key {k}")));
            }
        }
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid(format!("{fpath}.name must be a string")))?;
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(invalid(format!(
                "{fpath}.name must match [A-Za-z0-9_-]{{1,64}}"
            )));
        }
        if !seen.insert(name.to_string()) {
            return Err(invalid(format!("{path}: duplicate field name {name}")));
        }
        let ty_name = obj.get("type").and_then(Value::as_str).unwrap_or("text");
        let ty = FieldType::parse(ty_name)
            .ok_or_else(|| invalid(format!("{fpath}.type {ty_name:?} is not a known type")))?;
        let item_type = match obj.get("item_type") {
            None => {
                if ty == FieldType::List {
                    FieldType::Text
                } else {
                    ty
                }
            }
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| invalid(format!("{fpath}.item_type must be a string")))?;
                let t = FieldType::parse(s)
                    .ok_or_else(|| invalid(format!("{fpath}.item_type {s:?} is not known")))?;
                if ty != FieldType::List {
                    return Err(invalid(format!(
                        "{fpath}.item_type only applies to type list"
                    )));
                }
                if !t.is_scalar() && t != FieldType::Table {
                    return Err(invalid(format!(
                        "{fpath}.item_type must be a scalar type or table"
                    )));
                }
                t
            }
        };
        let locator = match (obj.get("locator"), obj.get("css")) {
            (Some(_), Some(_)) => {
                return Err(invalid(format!(
                    "{fpath}: give locator or css shorthand, not both"
                )))
            }
            (Some(l), None) => Some(parse_locator(l, &fpath)?),
            (None, Some(c)) => {
                let css = c
                    .as_str()
                    .ok_or_else(|| invalid(format!("{fpath}.css must be a string")))?;
                if css.chars().count() > MAX_LOCATOR_CHARS {
                    return Err(invalid(format!(
                        "{fpath}.css exceeds {MAX_LOCATOR_CHARS} chars"
                    )));
                }
                Some(Locator::css(css))
            }
            (None, None) => None,
        };
        let multiple = match obj.get("multiple") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| invalid(format!("{fpath}.multiple must be a bool")))?,
        };
        if multiple && !ty.is_scalar() && ty != FieldType::Table {
            return Err(invalid(format!(
                "{fpath}.multiple only applies to scalar/table types; use type list for objects"
            )));
        }
        if (ty == FieldType::List || multiple) && locator.is_none() {
            return Err(invalid(format!(
                "{fpath}: list/multiple fields need a locator matching the items"
            )));
        }
        let max_items = match obj.get("max_items") {
            None => {
                if ty == FieldType::Table {
                    MAX_ITEMS_CAP
                } else {
                    DEFAULT_MAX_ITEMS
                }
            }
            Some(v) => {
                let n = v
                    .as_u64()
                    .ok_or_else(|| invalid(format!("{fpath}.max_items must be an integer")))?;
                if n == 0 || n > MAX_ITEMS_CAP as u64 {
                    return Err(invalid(format!(
                        "{fpath}.max_items must be 1..={MAX_ITEMS_CAP}"
                    )));
                }
                if ty != FieldType::List && !multiple && ty != FieldType::Table {
                    return Err(invalid(format!(
                        "{fpath}.max_items only applies to list/multiple/table fields"
                    )));
                }
                n as usize
            }
        };
        let needs_attr =
            ty == FieldType::Attr || (ty == FieldType::List && item_type == FieldType::Attr);
        let attr = match obj.get("attr") {
            Some(v) => {
                let a = v
                    .as_str()
                    .ok_or_else(|| invalid(format!("{fpath}.attr must be a string")))?;
                if a.is_empty()
                    || a.len() > 128
                    || !a
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':' | '.'))
                {
                    return Err(invalid(format!("{fpath}.attr is not an attribute name")));
                }
                if !needs_attr {
                    return Err(invalid(format!(
                        "{fpath}.attr only applies to type/item_type attr"
                    )));
                }
                Some(a.to_string())
            }
            None if needs_attr => {
                return Err(invalid(format!(
                    "{fpath}: type attr requires the attr name"
                )))
            }
            None => None,
        };
        let required = match obj.get("required") {
            None => false,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| invalid(format!("{fpath}.required must be a bool")))?,
        };
        let fields = match obj.get("fields") {
            Some(fv) => {
                if ty != FieldType::Object && ty != FieldType::List {
                    return Err(invalid(format!(
                        "{fpath}.fields only applies to type object/list"
                    )));
                }
                parse_fields(fv, &format!("{fpath}.fields"), depth + 1, budget)?
            }
            None => {
                if ty == FieldType::Object {
                    return Err(invalid(format!("{fpath}: type object requires fields")));
                }
                Vec::new()
            }
        };
        if ty == FieldType::List && !fields.is_empty() && obj.get("item_type").is_some() {
            return Err(invalid(format!(
                "{fpath}: list takes either fields (object items) or item_type (scalar items), not both"
            )));
        }
        out.push(Field {
            name: name.to_string(),
            locator,
            ty,
            item_type,
            attr,
            required,
            multiple,
            max_items,
            fields,
        });
    }
    Ok(out)
}

/// Validate a caller schema (`fields` array). Returns the parsed
/// fields or an `invalid_argument` naming the offending path.
fn parse_schema(fields: &Value) -> JxResult<Vec<Field>> {
    let size = serde_json::to_string(fields).map(|s| s.len()).unwrap_or(0);
    if size > MAX_SCHEMA_BYTES {
        return Err(invalid(format!(
            "extract schema is {size} bytes serialized, cap is {MAX_SCHEMA_BYTES}"
        )));
    }
    let mut budget = 0;
    parse_fields(fields, "fields", 1, &mut budget)
}

fn locator_json(loc: &Locator) -> Value {
    let mut m = Map::new();
    let mut put = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            m.insert(k.to_string(), json!(v));
        }
    };
    put("css", &loc.css);
    put("xpath", &loc.xpath);
    put("text", &loc.text);
    put("role", &loc.role);
    put("accessible_name", &loc.accessible_name);
    put("label", &loc.label);
    put("placeholder", &loc.placeholder);
    put("test_id", &loc.test_id);
    put("ref", &loc.reference);
    if let Some(e) = loc.exact {
        m.insert("exact".to_string(), json!(e));
    }
    if let Some(n) = loc.nth {
        m.insert("nth".to_string(), json!(n));
    }
    Value::Object(m)
}

fn field_json(f: &Field) -> Value {
    json!({
        "name": f.name,
        "locator": f.locator.as_ref().map(locator_json),
        "type": f.ty.as_str(),
        "item_type": f.item_type.as_str(),
        "attr": f.attr,
        "multiple": f.multiple,
        "max_items": f.max_items,
        "fields": f.fields.iter().map(field_json).collect::<Vec<_>>(),
    })
}

/// The fixed in-page extraction program. The validated schema is
/// embedded as JSON data; nothing caller-supplied is evaluated as
/// code (locator strings are data to the matcher, like every other
/// locator surface).
fn extract_js(fields: &[Field]) -> JxResult<String> {
    let schema = serde_json::to_string(&fields.iter().map(field_json).collect::<Vec<_>>())?;
    Ok(format!(
        r#"(() => {{
  {deep}
  {helpers}
  const SCHEMA = {schema};
  const MAX_SCAN = 20000;
  // Cached per scope: every field re-scans its scope, and the DOM
  // cannot change during this synchronous program.
  const __scopedCache = new WeakMap();
  const scopedAll = (scope) => {{
    let out = __scopedCache.get(scope);
    if (out) return out;
    out = [scope];
    // Composed preorder via native querySelectorAll per root (see
    // deepAll): scope, its shadow subtree, then light descendants
    // with each host's shadow subtree after the host.
    const walkRoot = (root, depth) => {{
      for (const el of root.querySelectorAll('*')) {{
        if (out.length >= MAX_SCAN) return;
        out.push(el);
        if (el.shadowRoot && depth < 10) walkRoot(el.shadowRoot, depth + 1);
      }}
    }};
    if (scope.shadowRoot) walkRoot(scope.shadowRoot, 1);
    walkRoot(scope, 0);
    __scopedCache.set(scope, out);
    return out;
  }};
  const inScope = (scope, el) => el === scope || composedContains(scope, el);
  // One locator strategy against a scope. Returns an array of
  // elements, or throws for an invalid selector/xpath.
  const matchStrategy = (scope, cand, kind, value, name, exact) => {{
    switch (kind) {{
      case 'css': return cand.filter(el => el.matches(value));
      case 'ref': return cand.filter(el => el.getAttribute('data-jx-ref') === value);
      case 'test_id': return cand.filter(el => el.getAttribute('data-testid') === value);
      case 'placeholder': {{ const m = textMatcher(value, exact); return cand.filter(el => m(el.getAttribute('placeholder'))); }}
      case 'role': {{ const m = name ? textMatcher(name, exact) : null; const wr = value.toLowerCase(); return cand.filter(el => implicitRole(el) === wr && (!m || accNameMatches(el, m))); }}
      case 'accessible_name': {{ const m = textMatcher(value, exact); return cand.filter(el => implicitRole(el) && accNameMatches(el, m)); }}
      case 'label': {{
        const m = textMatcher(value, exact);
        const out = [];
        for (const lab of cand.filter(e => e.tagName === 'LABEL')) {{
          if (deepTextMatches(lab, m, 500, 500)) {{
            const c = lab.control || (lab.htmlFor ? byIdInRoot(lab, lab.htmlFor) : null) || lab.querySelector('input,textarea,select,button');
            if (c && inScope(scope, c)) out.push(c);
          }}
        }}
        for (const el of cand) {{
          if (['INPUT','TEXTAREA','SELECT'].includes(el.tagName) || el.isContentEditable) {{
            const aria = el.getAttribute('aria-label');
            const lb = el.getAttribute('aria-labelledby');
            const lbText = lb ? lb.split(/\s+/).map(id => {{ const t = byIdInRoot(el, id); return t ? norm(deepText(t, 500)) : ''; }}).join(' ') : '';
            if (m(aria) || m(lbText)) out.push(el);
          }}
        }}
        return dedupe(out);
      }}
      case 'xpath': {{
        const snap = document.evaluate(value, scope, null, XPathResult.ORDERED_NODE_SNAPSHOT_TYPE, null);
        const out = [];
        for (let i = 0; i < Math.min(snap.snapshotLength, 1000); i++) {{
          const el = snap.snapshotItem(i);
          if (el && el.nodeType === 1 && inScope(scope, el)) out.push(el);
        }}
        return out;
      }}
      case 'text': {{
        const m = textMatcher(value, exact);
        const els = cand.filter(el => !__jxSkipTags.has(el.tagName) && deepTextMatches(el, m, 2000, 2000));
        return els.filter((el, i) => i + 1 >= els.length || !composedContains(el, els[i + 1]));
      }}
    }}
    return [];
  }};
  // Same fallback order as action locators; first strategy with a
  // match wins. An invalid selector is an error, not a fallthrough.
  const matchLocator = (scope, loc) => {{
    const cand = scopedAll(scope);
    const exact = !!loc.exact;
    const attempts = [];
    if (loc.ref) attempts.push(['ref', loc.ref, null]);
    if (loc.css) attempts.push(['css', loc.css, null]);
    if (loc.test_id) attempts.push(['test_id', loc.test_id, null]);
    if (loc.label) attempts.push(['label', loc.label, null]);
    if (loc.placeholder) attempts.push(['placeholder', loc.placeholder, null]);
    if (loc.role) attempts.push(['role', loc.role, loc.accessible_name || loc.text || null]);
    else if (loc.accessible_name) attempts.push(['accessible_name', loc.accessible_name, null]);
    if (loc.xpath) attempts.push(['xpath', loc.xpath, null]);
    if (loc.text && !loc.role) attempts.push(['text', loc.text, null]);
    for (const [kind, value, name] of attempts) {{
      const els = dedupe(matchStrategy(scope, cand, kind, value, name, exact));
      if (els.length) return els;
    }}
    return [];
  }};
  const capStr = (s, cap) => s.length > cap ? {{ v: s.slice(0, cap), trunc: true }} : {{ v: s }};
  const tableRaw = (el, maxRows) => {{
    if (el.tagName !== 'TABLE') return {{ code: 'not_a_table', v: null }};
    const rows = Array.from(el.rows || []);
    let headers = [];
    let body = rows;
    const thead = el.tHead;
    if (thead && thead.rows.length) {{
      const hr = thead.rows[thead.rows.length - 1];
      headers = Array.from(hr.cells).slice(0, 64).map(c => deepText(c, 500));
      body = rows.filter(r => !thead.contains(r));
    }} else if (rows.length && Array.from(rows[0].cells).length && Array.from(rows[0].cells).every(c => c.tagName === 'TH')) {{
      headers = Array.from(rows[0].cells).slice(0, 64).map(c => deepText(c, 500));
      body = rows.slice(1);
    }}
    const trunc = body.length > maxRows;
    const outRows = body.slice(0, maxRows).map(r => Array.from(r.cells).slice(0, 64).map(c => deepText(c, 2000)));
    return {{ table: {{ headers, rows: outRows }}, trunc }};
  }};
  const rawOf = (el, ty, field) => {{
    if (ty === 'attr') {{
      const v = el.getAttribute(field.attr);
      return v === null ? {{ v: null }} : capStr(v, 4096);
    }}
    if (ty === 'html') return capStr(el.innerHTML || '', 65536);
    if (ty === 'table') return tableRaw(el, field.max_items);
    if (ty === 'url') {{
      const v = el.href || el.src || deepText(el, 2000);
      return capStr(String(v || ''), 4096);
    }}
    const tag = el.tagName;
    const type = (el.getAttribute('type') || '').toLowerCase();
    if (tag === 'INPUT' && type === 'password') return {{ code: 'password_redacted', v: null }};
    if (tag === 'INPUT' && (type === 'checkbox' || type === 'radio')) return {{ v: String(!!el.checked) }};
    if (tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT') return capStr(String(el.value ?? ''), 10000);
    return capStr(deepText(el, 10000), 10000);
  }};
  const extractFields = (scope, fields) => {{
    const out = {{}};
    for (const f of fields) out[f.name] = extractField(scope, f);
    return out;
  }};
  const extractField = (scope, f) => {{
    let els;
    if (!f.locator) els = [scope];
    else {{
      try {{ els = matchLocator(scope, f.locator); }}
      catch (e) {{ return {{ count: 0, values: [], code: 'invalid_locator', message: String(e && e.message || e) }}; }}
    }}
    const count = els.length;
    const isList = f.type === 'list' || f.multiple;
    let picked;
    if (isList) picked = els.slice(0, f.max_items);
    else if (f.locator && typeof f.locator.nth === 'number') picked = els[f.locator.nth] ? [els[f.locator.nth]] : [];
    else picked = els.slice(0, 1);
    const values = picked.map(el => {{
      if (f.type === 'object') return extractFields(el, f.fields);
      if (f.type === 'list' && f.fields.length) return extractFields(el, f.fields);
      if (f.type === 'list') return rawOf(el, f.item_type, f);
      return rawOf(el, f.type, f);
    }});
    return {{ count, values }};
  }};
  const root = document.body || document.documentElement;
  return {{ base: location.href, fields: extractFields(root, SCHEMA) }};
}})()"#,
        deep = jx_dom::dom::DEEP_JS,
        helpers = jx_dom::snapshot::LOCATOR_HELPERS_JS,
        schema = schema,
    ))
}

struct Ctx<'a> {
    base: &'a str,
    errors: Vec<Value>,
    scalars: usize,
    budget_hit: bool,
}

impl Ctx<'_> {
    fn error(&mut self, path: &str, code: &str, message: String) {
        if self.errors.len() < MAX_ERRORS {
            self.errors
                .push(json!({ "path": path, "code": code, "message": message }));
        }
    }
}

fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// First numeric token: optional sign, digits with thousands
/// commas, optional fraction/exponent. `$1,299.00` -> 1299.
fn parse_number(s: &str) -> Option<f64> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i] as char;
        let starts = c.is_ascii_digit()
            || ((c == '-' || c == '+' || c == '.')
                && bytes.get(i + 1).is_some_and(|b| b.is_ascii_digit()));
        if starts {
            // A '-' glued to a preceding digit/letter is a range or
            // hyphen, not a sign ("3-5" -> 3, already returned).
            let mut j = i;
            let mut tok = String::new();
            if c == '-' || c == '+' {
                tok.push(c);
                j += 1;
            }
            let mut seen_digit = false;
            let mut seen_dot = false;
            while j < bytes.len() {
                let d = bytes[j] as char;
                if d.is_ascii_digit() {
                    seen_digit = true;
                    tok.push(d);
                } else if d == ',' && seen_digit && !seen_dot {
                    // thousands separator: skip
                } else if d == '.' && !seen_dot {
                    seen_dot = true;
                    tok.push(d);
                } else {
                    break;
                }
                j += 1;
            }
            if seen_digit {
                // Exponent only when well-formed (1e5, 1.5e-3).
                if j < bytes.len() && (bytes[j] == b'e' || bytes[j] == b'E') {
                    let mut k = j + 1;
                    if k < bytes.len() && (bytes[k] == b'-' || bytes[k] == b'+') {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k].is_ascii_digit() {
                        tok.push('e');
                        if k > j + 1 {
                            tok.push(bytes[j + 1] as char);
                        }
                        while k < bytes.len() && bytes[k].is_ascii_digit() {
                            tok.push(bytes[k] as char);
                            k += 1;
                        }
                    }
                }
                if let Ok(n) = tok.parse::<f64>() {
                    if n.is_finite() {
                        return Some(n);
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_bool(s: &str) -> Option<bool> {
    match collapse(s).to_ascii_lowercase().as_str() {
        "true" | "yes" | "on" | "1" | "checked" => Some(true),
        "false" | "no" | "off" | "0" | "unchecked" => Some(false),
        _ => None,
    }
}

/// Resolve a (possibly relative) URL against the page base without
/// a URL crate; reject script/data/file schemes outright.
fn resolve_url(raw: &str, base: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    for bad in ["javascript:", "data:", "vbscript:", "file:"] {
        if lower.starts_with(bad) {
            return None;
        }
    }
    // Absolute with a scheme (http:, https:, mailto:, tel:, ...).
    if let Some(colon) = s.find(':') {
        let scheme = &s[..colon];
        if !scheme.is_empty()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            && scheme
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic())
        {
            return Some(s.to_string());
        }
    }
    let (scheme, rest) = base.split_once("://")?;
    let authority = rest.split('/').next().unwrap_or("");
    if let Some(stripped) = s.strip_prefix("//") {
        return Some(format!("{scheme}://{stripped}"));
    }
    if s.starts_with('/') {
        return Some(format!("{scheme}://{authority}{s}"));
    }
    if s.starts_with('#') || s.starts_with('?') {
        let base_no_frag = base.split('#').next().unwrap_or(base);
        let base_no_q = if s.starts_with('?') {
            base_no_frag.split('?').next().unwrap_or(base_no_frag)
        } else {
            base_no_frag
        };
        return Some(format!("{base_no_q}{s}"));
    }
    // Relative path: resolve against the base's directory, folding
    // ./ and ../ segments.
    let base_path = rest
        .split_once('/')
        .map(|(_, p)| format!("/{p}"))
        .unwrap_or_else(|| "/".to_string());
    let base_path = base_path
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .to_string();
    let dir = match base_path.rfind('/') {
        Some(i) => &base_path[..=i],
        None => "/",
    };
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for seg in s.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let trailing = if s.ends_with('/') { "/" } else { "" };
    Some(format!(
        "{scheme}://{authority}/{}{trailing}",
        parts.join("/")
    ))
}

fn coerce_scalar(ctx: &mut Ctx, ty: FieldType, raw: &Value, path: &str, required: bool) -> Value {
    ctx.scalars += 1;
    if ctx.scalars > MAX_SCALARS {
        if !ctx.budget_hit {
            ctx.budget_hit = true;
            ctx.error(
                path,
                "truncated",
                format!("extract stopped at {MAX_SCALARS} scalar values"),
            );
        }
        return Value::Null;
    }
    if let Some(code) = raw.get("code").and_then(Value::as_str) {
        if code == "password_redacted" {
            ctx.error(
                path,
                "sensitive_value",
                "password input values are never extracted".to_string(),
            );
            return Value::Null;
        }
        if code == "not_a_table" {
            ctx.error(
                path,
                "type_error",
                "matched element is not a <table>".to_string(),
            );
            return Value::Null;
        }
    }
    if raw.get("trunc").and_then(Value::as_bool) == Some(true) {
        ctx.error(path, "truncated", "value exceeded its size cap".to_string());
    }
    if ty == FieldType::Table {
        return coerce_table(raw);
    }
    let v = raw.get("v").and_then(Value::as_str);
    let text = v.map(collapse).unwrap_or_default();
    if text.is_empty() {
        if required {
            ctx.error(
                path,
                "missing_required",
                "required field matched but its value is empty".to_string(),
            );
        }
        return Value::Null;
    }
    match ty {
        FieldType::Text | FieldType::Attr => json!(text),
        FieldType::Html => json!(v.unwrap_or_default()),
        FieldType::Number => match parse_number(&text) {
            Some(n) if n.fract() == 0.0 && n.abs() < 9.007_199_254_740_992e15 => {
                json!(n as i64)
            }
            Some(n) => json!(n),
            None => {
                ctx.error(path, "type_error", format!("no number in {text:?}"));
                Value::Null
            }
        },
        FieldType::Bool => match parse_bool(&text) {
            Some(b) => json!(b),
            None => {
                ctx.error(path, "type_error", format!("not a boolean value: {text:?}"));
                Value::Null
            }
        },
        FieldType::Url => match resolve_url(&text, ctx.base) {
            Some(u) => json!(u),
            None => {
                ctx.error(path, "type_error", format!("not an allowed URL: {text:?}"));
                Value::Null
            }
        },
        _ => Value::Null,
    }
}

fn coerce_table(raw: &Value) -> Value {
    let table = raw.get("table").cloned().unwrap_or_else(|| json!({}));
    let headers: Vec<String> = table
        .get("headers")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .map(|h| collapse(h.as_str().unwrap_or_default()))
                .collect()
        })
        .unwrap_or_default();
    let rows: Vec<Vec<Value>> = table
        .get("rows")
        .and_then(Value::as_array)
        .map(|rs| {
            rs.iter()
                .map(|r| {
                    r.as_array()
                        .map(|cells| {
                            cells
                                .iter()
                                .map(|c| {
                                    let t = collapse(c.as_str().unwrap_or_default());
                                    if t.is_empty() {
                                        Value::Null
                                    } else {
                                        json!(t)
                                    }
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default();
    if headers.is_empty() {
        return json!({ "headers": [], "rows": rows });
    }
    // Header names as keys; duplicates/empties get stable suffixes.
    let mut keys: Vec<String> = Vec::with_capacity(headers.len());
    for (i, h) in headers.iter().enumerate() {
        let base = if h.is_empty() {
            format!("col_{}", i + 1)
        } else {
            h.clone()
        };
        let mut key = base.clone();
        let mut n = 2;
        while keys.contains(&key) {
            key = format!("{base}_{n}");
            n += 1;
        }
        keys.push(key);
    }
    let row_objs: Vec<Value> = rows
        .iter()
        .map(|cells| {
            let mut m = Map::new();
            for (i, key) in keys.iter().enumerate() {
                m.insert(key.clone(), cells.get(i).cloned().unwrap_or(Value::Null));
            }
            if cells.len() > keys.len() {
                m.insert(
                    "_extra".to_string(),
                    Value::Array(cells[keys.len()..].to_vec()),
                );
            }
            Value::Object(m)
        })
        .collect();
    json!({ "headers": headers, "rows": row_objs })
}

fn process_field(ctx: &mut Ctx, field: &Field, node: &Value, path: &str) -> Value {
    let is_list = field.ty == FieldType::List || field.multiple;
    if let Some(code) = node.get("code").and_then(Value::as_str) {
        let message = node
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("invalid locator")
            .to_string();
        ctx.error(path, code, message);
        return if is_list { json!([]) } else { Value::Null };
    }
    let count = node.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
    let values = node
        .get("values")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if count == 0 {
        if field.required {
            ctx.error(
                path,
                "missing_required",
                format!(
                    "required field matched nothing ({})",
                    field
                        .locator
                        .as_ref()
                        .map(|l| l.describe())
                        .unwrap_or_else(|| "scope".to_string())
                ),
            );
        }
        return if is_list { json!([]) } else { Value::Null };
    }
    if is_list {
        if count > field.max_items {
            ctx.error(
                path,
                "truncated",
                format!("{count} items matched, max_items is {}", field.max_items),
            );
        }
        let mut out = Vec::with_capacity(values.len());
        for (i, item) in values.iter().enumerate() {
            let ipath = format!("{path}[{i}]");
            if field.ty == FieldType::List && !field.fields.is_empty() {
                out.push(process_fields(ctx, &field.fields, item, &ipath));
            } else {
                let ty = if field.ty == FieldType::List {
                    field.item_type
                } else {
                    field.ty
                };
                out.push(coerce_scalar(ctx, ty, item, &ipath, false));
            }
        }
        if field.required && out.is_empty() {
            ctx.error(
                path,
                "missing_required",
                "required list is empty".to_string(),
            );
        }
        return Value::Array(out);
    }
    // Single value: strict unless nth picked one.
    let nth = field.locator.as_ref().and_then(|l| l.nth);
    if count > 1 && nth.is_none() {
        ctx.error(
            path,
            "ambiguous",
            format!("{count} elements matched; refine the locator or set nth (or multiple/list)"),
        );
        return Value::Null;
    }
    if values.is_empty() {
        // nth past the end.
        if field.required {
            ctx.error(
                path,
                "missing_required",
                format!("nth {} is past the {count} match(es)", nth.unwrap_or(0)),
            );
        }
        return Value::Null;
    }
    let item = &values[0];
    if field.ty == FieldType::Object {
        return process_fields(ctx, &field.fields, item, path);
    }
    coerce_scalar(ctx, field.ty, item, path, field.required)
}

fn process_fields(ctx: &mut Ctx, fields: &[Field], node: &Value, path: &str) -> Value {
    let mut m = Map::new();
    for f in fields {
        let fpath = if path.is_empty() {
            f.name.clone()
        } else {
            format!("{path}.{}", f.name)
        };
        let child = node.get(&f.name).cloned().unwrap_or_else(|| json!({}));
        m.insert(f.name.clone(), process_field(ctx, f, &child, &fpath));
    }
    Value::Object(m)
}

/// Run structured extraction on a connection (optionally inside a
/// frame execution context). `fields` is the caller schema array.
pub fn extract(
    conn: &mut CdpConnection,
    fields: &Value,
    context_id: Option<i64>,
) -> JxResult<Value> {
    let parsed = parse_schema(fields)?;
    let js = extract_js(&parsed)?;
    let raw = jx_dom::dom::evaluate_in(conn, &js, context_id)?;
    let base = raw
        .get("base")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut ctx = Ctx {
        base: &base,
        errors: Vec::new(),
        scalars: 0,
        budget_hit: false,
    };
    let data = process_fields(
        &mut ctx,
        &parsed,
        raw.get("fields").unwrap_or(&Value::Null),
        "",
    );
    let result = json!({ "data": data, "errors": ctx.errors });
    let size = serde_json::to_string(&result).map(|s| s.len()).unwrap_or(0);
    if size > MAX_RESULT_BYTES {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!(
                "extract result is {size} bytes serialized, cap is {MAX_RESULT_BYTES}; narrow the schema or lower max_items"
            ),
        ));
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_validation() {
        // Happy path incl. shorthand + nesting.
        let ok = json!([
            {"name": "title", "css": "h1", "required": true},
            {"name": "items", "type": "list", "css": ".card", "fields": [
                {"name": "price", "css": ".p", "type": "number"}
            ]},
            {"name": "tags", "css": ".tag", "multiple": true},
            {"name": "sku", "css": ".sku", "type": "attr", "attr": "data-sku"},
            {"name": "link", "locator": {"role": "link", "accessible_name": "Buy"}, "type": "url"}
        ]);
        assert!(parse_schema(&ok).is_ok());
        for (bad, why) in [
            (json!([]), "empty"),
            (json!([{"name": "a"}, {"name": "a"}]), "duplicate"),
            (json!([{"name": "bad name"}]), "name chars"),
            (json!([{"name": "a", "type": "wat"}]), "type"),
            (json!([{"name": "a", "type": "attr"}]), "attr name required"),
            (json!([{"name": "a", "attr": "href"}]), "attr on text"),
            (json!([{"name": "a", "type": "object"}]), "object fields"),
            (json!([{"name": "a", "type": "list"}]), "list locator"),
            (json!([{"name": "a", "multiple": true}]), "multiple locator"),
            (
                json!([{"name": "a", "css": "h1", "locator": {"css": "h2"}}]),
                "both",
            ),
            (json!([{"name": "a", "locator": {}}]), "empty locator"),
            (
                json!([{"name": "a", "locator": {"coordinates": [1, 2]}}]),
                "coords",
            ),
            (
                json!([{"name": "a", "locator": {"css": "h1", "bogus": 1}}]),
                "locator key",
            ),
            (json!([{"name": "a", "bogus": 1}]), "field key"),
            (
                json!([{"name": "a", "css": ".x", "multiple": true, "max_items": 0}]),
                "max_items 0",
            ),
            (
                json!([{"name": "a", "css": ".x", "multiple": true, "max_items": 1001}]),
                "max_items cap",
            ),
            (
                json!([{"name": "a", "css": ".x", "max_items": 5}]),
                "max_items scalar",
            ),
            (
                json!([{"name": "a", "type": "list", "css": ".x", "item_type": "object"}]),
                "item_type",
            ),
            (
                json!([{"name": "a", "type": "list", "css": ".x", "item_type": "text", "fields": [{"name": "b"}]}]),
                "list both",
            ),
        ] {
            assert!(parse_schema(&bad).is_err(), "should reject: {why}");
        }
        // Depth cap: nest objects 6 deep.
        let mut deep = json!([{"name": "leaf"}]);
        for _ in 0..6 {
            deep = json!([{"name": "o", "type": "object", "fields": deep}]);
        }
        assert!(parse_schema(&deep).is_err(), "depth cap");
        // Field-count cap.
        let many: Vec<Value> = (0..201).map(|i| json!({"name": format!("f{i}")})).collect();
        assert!(parse_schema(&Value::Array(many)).is_err(), "field cap");
    }

    #[test]
    fn coercion_rules() {
        assert_eq!(parse_number("$1,299.00"), Some(1299.0));
        assert_eq!(parse_number("4.5 stars"), Some(4.5));
        assert_eq!(parse_number("-3.25 kg"), Some(-3.25));
        assert_eq!(parse_number("50%"), Some(50.0));
        assert_eq!(parse_number("1.5e3"), Some(1500.0));
        assert_eq!(parse_number("no digits"), None);
        assert_eq!(parse_number("v2.0.1"), Some(2.0));
        assert_eq!(parse_bool("Yes"), Some(true));
        assert_eq!(parse_bool("off"), Some(false));
        assert_eq!(parse_bool("maybe"), None);
        let base = "https://shop.example.com/cat/list.html?page=2";
        assert_eq!(
            resolve_url("/p/1", base).as_deref(),
            Some("https://shop.example.com/p/1")
        );
        assert_eq!(
            resolve_url("p/1", base).as_deref(),
            Some("https://shop.example.com/cat/p/1")
        );
        assert_eq!(
            resolve_url("../p/1", base).as_deref(),
            Some("https://shop.example.com/p/1")
        );
        assert_eq!(
            resolve_url("//cdn.example.com/x", base).as_deref(),
            Some("https://cdn.example.com/x")
        );
        assert_eq!(resolve_url("javascript:alert(1)", base), None);
        assert_eq!(resolve_url("data:text/html,x", base), None);
        assert_eq!(
            resolve_url("mailto:a@example.com", base).as_deref(),
            Some("mailto:a@example.com")
        );
    }

    #[test]
    fn process_errors_and_table() {
        let fields = parse_schema(&json!([
            {"name": "title", "css": "h1", "required": true},
            {"name": "price", "css": ".p", "type": "number"},
            {"name": "items", "type": "list", "css": ".card", "max_items": 1, "fields": [
                {"name": "name", "css": ".n", "required": true}
            ]},
            {"name": "t", "css": "table", "type": "table"}
        ]))
        .unwrap();
        let raw = json!({
            "title": {"count": 0, "values": []},
            "price": {"count": 2, "values": [{"v": "$5"}]},
            "items": {"count": 3, "values": [{"name": {"count": 1, "values": [{"v": "A"}]}}]},
            "t": {"count": 1, "values": [{"table": {"headers": ["Name", "Name", ""], "rows": [["x", "y", ""], ["only"]]}}]}
        });
        let mut ctx = Ctx {
            base: "https://example.com/",
            errors: Vec::new(),
            scalars: 0,
            budget_hit: false,
        };
        let data = process_fields(&mut ctx, &fields, &raw, "");
        assert_eq!(data["title"], Value::Null);
        assert_eq!(data["price"], Value::Null, "ambiguous is null, not first");
        assert_eq!(data["items"][0]["name"], "A");
        assert_eq!(data["t"]["rows"][0]["Name"], "x");
        assert_eq!(data["t"]["rows"][0]["Name_2"], "y");
        assert_eq!(data["t"]["rows"][0]["col_3"], Value::Null);
        assert_eq!(data["t"]["rows"][1]["Name_2"], Value::Null);
        let codes: Vec<&str> = ctx
            .errors
            .iter()
            .map(|e| e["code"].as_str().unwrap())
            .collect();
        assert_eq!(codes, ["missing_required", "ambiguous", "truncated"]);
        assert_eq!(ctx.errors[0]["path"], "title");
    }
}
