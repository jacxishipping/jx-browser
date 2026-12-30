//! Form understanding + fill: schema discovery and a prevalidated
//! multi-field fill in one bounded in-page program.
//!
//! `browser_get_form_schema` (READ) scans the composed tree (open
//! shadow roots pierced, closed roots inaccessible) for fillable
//! controls and describes each field: label, name, type, required,
//! options (select/radio/checkbox groups), and constraints.
//! Current values are never returned — a schema describes the form,
//! it does not read what a user typed (checked/selected state is
//! included; it is page state, not typed content).
//!
//! `browser_fill_form` (INTERACT; file fields additionally require
//! DOWNLOAD, like upload) takes a map keyed by field name, label, or
//! id (exact name first, then normalized label, then id; more than
//! one match at the winning level is an `ambiguous` per-field
//! error, never a silent first match). Every entry is validated
//! before anything mutates: unknown/ambiguous keys, disabled or
//! read-only fields, wrong value types, constraint violations
//! (required, pattern, length, numeric/date range and step,
//! email/url type), unknown select/radio/checkbox options, and
//! file count/accept mismatches are per-field errors and the whole
//! fill is refused. `dry_run` returns the validated plan without
//! mutating. `submit: true` additionally checks every required
//! field of the target form (planned or existing values) during
//! prevalidation, then `requestSubmit()` after filling — explicit
//! opt-in, never implied. Values are never logged, traced, or
//! echoed in errors; the trace records keys and counts only, and
//! fill_form is not recorded for replay (like frame-scoped fills).
//!
//! Bounds: <= 50 forms, <= 500 fields, <= 200 options per field,
//! <= 200 value entries, values object <= 256 KiB serialized,
//! individual strings <= 64k chars, file lists <= 32 paths (the
//! usual upload validation applies on top).

use jx_cdp::CdpConnection;
use jx_core::{JxError, JxResult};
use serde_json::{json, Value};

const MAX_VALUE_ENTRIES: usize = 200;
const MAX_VALUES_BYTES: usize = 256 * 1024;
const MAX_KEY_CHARS: usize = 256;
const MAX_STRING_CHARS: usize = 64 * 1024;
const MAX_ARRAY_ITEMS: usize = 32;

#[derive(Debug, Clone, Copy, Default)]
pub struct FillFormOptions {
    pub dry_run: bool,
    pub submit: bool,
    pub form_index: Option<usize>,
    /// Caller holds DOWNLOAD permission (checked by the API layer);
    /// a fill targeting a file field without it is refused in
    /// prevalidation, before any mutation.
    pub allow_upload: bool,
}

fn invalid(msg: impl Into<String>) -> JxError {
    JxError::invalid_argument(msg)
}

/// Validate the values map shape before any page work. Value types:
/// string, number, bool, or array of strings (multi-select,
/// checkbox group, file paths). Anything else fails the call.
pub fn validate_values(values: &Value) -> JxResult<()> {
    let obj = values
        .as_object()
        .ok_or_else(|| invalid("values must be an object keyed by field name/label/id"))?;
    if obj.is_empty() {
        return Err(invalid("values must contain at least one field"));
    }
    if obj.len() > MAX_VALUE_ENTRIES {
        return Err(invalid(format!(
            "values has {} entries, cap is {MAX_VALUE_ENTRIES}",
            obj.len()
        )));
    }
    let size = serde_json::to_string(values).map(|s| s.len()).unwrap_or(0);
    if size > MAX_VALUES_BYTES {
        return Err(invalid(format!(
            "values is {size} bytes serialized, cap is {MAX_VALUES_BYTES}"
        )));
    }
    for (k, v) in obj {
        if k.is_empty() || k.chars().count() > MAX_KEY_CHARS {
            return Err(invalid(format!(
                "values key must be 1..={MAX_KEY_CHARS} chars"
            )));
        }
        match v {
            Value::String(s) => {
                if s.chars().count() > MAX_STRING_CHARS {
                    return Err(invalid(format!(
                        "values[{k:?}] exceeds {MAX_STRING_CHARS} chars"
                    )));
                }
            }
            Value::Number(_) | Value::Bool(_) => {}
            Value::Array(items) => {
                if items.len() > MAX_ARRAY_ITEMS {
                    return Err(invalid(format!(
                        "values[{k:?}] has {} items, cap is {MAX_ARRAY_ITEMS}",
                        items.len()
                    )));
                }
                for item in items {
                    match item.as_str() {
                        Some(s) if s.chars().count() <= MAX_STRING_CHARS => {}
                        _ => {
                            return Err(invalid(format!(
                            "values[{k:?}] array items must be strings <= {MAX_STRING_CHARS} chars"
                        )))
                        }
                    }
                }
            }
            _ => {
                return Err(invalid(format!(
                    "values[{k:?}] must be a string, number, bool, or array of strings"
                )))
            }
        }
    }
    Ok(())
}

const FORM_JS: &str = r#"
  const __jxCap = (s, n) => s == null ? null : String(s).slice(0, n || 500);
  const __jxNormLabel = (s) => __jxNorm(s || '').replace(/[\s*:]+$/, '').toLowerCase();
  const __jxLabelText = (lab, el) => {
    if (!lab) return '';
    const clone = lab.cloneNode(true);
    for (const c of clone.querySelectorAll('input,textarea,select,button')) c.remove();
    return __jxNorm(clone.textContent || '');
  };
  const __jxFieldLabel = (el) => {
    const aria = el.getAttribute && el.getAttribute('aria-label');
    if (aria && __jxNorm(aria)) return __jxNorm(aria);
    const labelledby = el.getAttribute && el.getAttribute('aria-labelledby');
    if (labelledby) {
      const parts = labelledby.split(/\s+/).map(id => byIdInRoot(el, id))
        .filter(Boolean).map(n => deepText(n, 500)).filter(Boolean);
      if (parts.length) return __jxNorm(parts.join(' '));
    }
    if (el.labels && el.labels.length) {
      const t = __jxLabelText(el.labels[0], el);
      if (t) return t;
    }
    const wrap = closestComposed(el, 'label');
    if (wrap) { const t = __jxLabelText(wrap, el); if (t) return t; }
    return null;
  };
  const __jxGroupLabel = (els) => {
    const fs = closestComposed(els[0], 'fieldset');
    if (fs) {
      const legend = fs.querySelector(':scope > legend');
      if (legend && __jxNorm(legend.textContent)) return __jxNorm(legend.textContent);
    }
    return __jxFieldLabel(els[0]);
  };
  const __jxIsControl = (el) => {
    const tag = el.tagName;
    if (tag === 'TEXTAREA' || tag === 'SELECT') return true;
    if (tag === 'INPUT') {
      return !['hidden','submit','button','reset','image'].includes((el.type || 'text').toLowerCase());
    }
    return el.isContentEditable === true;
  };
  const __jxScan = () => {
    const forms = deepQueryAll('form').slice(0, 50);
    const formIndex = new Map(forms.map((f, i) => [f, i]));
    const controls = deepAll(20000).filter(__jxIsControl);
    const fields = [];
    const groups = new Map();
    for (const el of controls) {
      const type = el.tagName === 'SELECT' ? 'select'
        : el.tagName === 'TEXTAREA' ? 'textarea'
        : el.tagName === 'INPUT' ? (el.type || 'text').toLowerCase()
        : 'contenteditable';
      const formEl = el.form || closestComposed(el, 'form');
      if ((type === 'radio' || type === 'checkbox') && el.name) {
        const key = type + '|' + (formEl ? formIndex.get(formEl) : -1) + '|' + el.name;
        if (!groups.has(key)) {
          const field = { els: [], type, name: el.name, formEl };
          groups.set(key, field);
          fields.push(field);
        }
        groups.get(key).els.push(el);
      } else {
        fields.push({ els: [el], type, name: el.name || null, formEl });
      }
    }
    for (const f of fields) {
      const el = f.els[0];
      f.form_index = f.formEl && formIndex.has(f.formEl) ? formIndex.get(f.formEl) : null;
      f.id = el.id || null;
      f.label = (f.type === 'radio' || (f.type === 'checkbox' && f.els.length > 1))
        ? __jxGroupLabel(f.els) : __jxFieldLabel(el);
      f.required = f.els.some(e => e.required);
      f.disabled = f.els.every(e => e.disabled || (e.matches && e.matches(':disabled')));
      f.readonly = !!el.readOnly;
      f.multiple = f.type === 'select' || f.type === 'file' ? !!el.multiple
        : (f.type === 'checkbox' && f.els.length > 1);
    }
    return { forms, fields };
  };
  const __jxConstraints = (el) => {
    const c = {};
    const attrs = ['pattern','min','max','step','accept','autocomplete','placeholder','title'];
    for (const a of attrs) {
      const v = el.getAttribute && el.getAttribute(a);
      if (v != null && v !== '') c[a] = __jxCap(v, 500);
    }
    if (el.minLength > 0) c.minlength = el.minLength;
    if (el.maxLength > 0) c.maxlength = el.maxLength;
    return c;
  };
  const __jxOptions = (f) => {
    const el = f.els[0];
    if (f.type === 'select') {
      return Array.from(el.options).slice(0, 200).map(o => ({
        value: __jxCap(o.value, 500), label: __jxCap(__jxNorm(o.label || o.text), 500),
        selected: !!o.selected, disabled: !!o.disabled,
      }));
    }
    if (f.type === 'radio' || (f.type === 'checkbox' && f.els.length > 1)) {
      return f.els.slice(0, 200).map(e => ({
        value: __jxCap(e.value, 500), label: __jxCap(__jxFieldLabel(e), 500),
        checked: !!e.checked, disabled: !!e.disabled,
      }));
    }
    return null;
  };
  const __jxFieldSchema = (f) => {
    const el = f.els[0];
    const out = {
      label: __jxCap(f.label, 500), name: __jxCap(f.name, 500), id: __jxCap(f.id, 500),
      type: f.type, required: f.required, disabled: f.disabled, readonly: f.readonly,
      multiple: f.multiple, form_index: f.form_index,
      visible: deepCheckVisible(el),
      constraints: __jxConstraints(el),
    };
    const options = __jxOptions(f);
    if (options) {
      out.options = options;
      const total = f.type === 'select' ? el.options.length : f.els.length;
      if (total > options.length) out.options_truncated = total - options.length;
    }
    if (f.type === 'checkbox' && f.els.length === 1) out.checked = !!el.checked;
    return out;
  };
  const __jxSchema = () => {
    const { forms, fields } = __jxScan();
    const shown = fields.slice(0, 500);
    return {
      forms: forms.map((form, i) => {
        let action = null;
        try { const u = new URL(form.action || location.href); action = u.origin + u.pathname; } catch (e) {}
        return {
          index: i, id: __jxCap(form.id || null, 500), name: __jxCap(form.name || null, 500),
          method: (form.method || 'get').toLowerCase(), action,
          field_count: fields.filter(f => f.form_index === i).length,
        };
      }),
      fields: shown.map(__jxFieldSchema),
      total_fields: fields.length,
      truncated: fields.length > shown.length,
      note: 'Current values are never included; hidden/submit/button inputs are excluded. Closed shadow roots are inaccessible.',
    };
  };
  const __jxMatch = (fields, key, formIndex) => {
    const pool = formIndex == null ? fields : fields.filter(f => f.form_index === formIndex);
    const levels = [
      pool.filter(f => f.name && f.name === key),
      pool.filter(f => f.label && __jxNormLabel(f.label) === __jxNormLabel(key)),
      pool.filter(f => f.id && f.id === key),
    ];
    for (const level of levels) {
      if (level.length === 1) return { field: level[0] };
      if (level.length > 1) return { error: 'ambiguous', count: level.length };
    }
    return { error: 'not_found' };
  };
  const __jxExistingFilled = (f) => {
    if (f.type === 'checkbox') return f.els.some(e => e.checked);
    if (f.type === 'radio') return f.els.some(e => e.checked);
    if (f.type === 'file') return f.els[0].files && f.els[0].files.length > 0;
    if (f.type === 'select') return Array.from(f.els[0].selectedOptions).some(o => o.value !== '');
    if (f.type === 'contenteditable') return __jxNorm(f.els[0].textContent) !== '';
    return (f.els[0].value || '') !== '';
  };
  const __jxValidate = (f, value) => {
    const el = f.els[0];
    const err = (code, message) => ({ code, message });
    if (f.disabled) return err('disabled', 'field is disabled');
    if (f.readonly && !['select','checkbox','radio','file'].includes(f.type)) {
      return err('readonly', 'field is read-only');
    }
    const empty = value === '' || (Array.isArray(value) && value.length === 0);
    if (f.required && empty) return err('required', 'field is required and the value is empty');
    if (f.type === 'checkbox' && f.els.length === 1) {
      if (typeof value !== 'boolean') return err('type_error', 'checkbox value must be a boolean');
      return null;
    }
    if (f.type === 'checkbox' || f.type === 'radio' || f.type === 'select') {
      const options = __jxOptions(f) || [];
      const wanted = Array.isArray(value) ? value : [value];
      if (f.type === 'radio' && Array.isArray(value)) return err('type_error', 'radio value must be a single string');
      if (f.type === 'select' && !f.multiple && Array.isArray(value) && value.length > 1) {
        return err('type_error', 'select is not multiple; give a single string');
      }
      for (const w of wanted) {
        if (typeof w !== 'string') return err('type_error', 'option values must be strings');
        const opt = options.find(o => o.value === w || (o.label && o.label === w));
        if (!opt) return err('invalid_option', 'value is not one of the field options');
        if (opt.disabled) return err('invalid_option', 'chosen option is disabled');
      }
      return null;
    }
    if (f.type === 'file') {
      const paths = Array.isArray(value) ? value : [value];
      if (paths.some(p => typeof p !== 'string' || p === '')) {
        return err('type_error', 'file value must be a path string or array of path strings');
      }
      if (paths.length > 1 && !f.multiple) return err('type_error', 'file input does not accept multiple files');
      const accept = el.getAttribute('accept');
      if (accept) {
        const exts = accept.split(',').map(s => s.trim().toLowerCase()).filter(s => s.startsWith('.'));
        if (exts.length) {
          for (const p of paths) {
            const lower = p.toLowerCase();
            if (!exts.some(ext => lower.endsWith(ext))) {
              return err('invalid_option', 'file extension does not match the accept constraint');
            }
          }
        }
      }
      return null;
    }
    // Text-like (incl. textarea, date/time/number/email/url, contenteditable).
    if (typeof value !== 'string' && typeof value !== 'number') {
      return err('type_error', 'value must be a string or number');
    }
    const text = String(value);
    if (el.maxLength > 0 && text.length > el.maxLength) return err('constraint', 'value exceeds maxlength');
    if (el.minLength > 0 && text !== '' && text.length < el.minLength) return err('constraint', 'value is shorter than minlength');
    if (f.type !== 'contenteditable' && el.cloneNode) {
      const clone = el.cloneNode(false);
      clone.removeAttribute('required');
      clone.value = text;
      if (text !== '' && clone.value === '' &&
          ['number','date','time','datetime-local','month','week','range','color'].includes(f.type)) {
        return err('type_error', 'value is not valid for this field type');
      }
      const v = clone.validity;
      if (v) {
        if (v.typeMismatch) return err('type_error', 'value does not match the field type');
        if (v.patternMismatch) return err('constraint', 'value does not match the pattern constraint');
        if (v.rangeUnderflow || v.rangeOverflow) return err('constraint', 'value is outside the min/max range');
        if (v.stepMismatch) return err('constraint', 'value does not align with the step constraint');
      }
    }
    return null;
  };
  const __jxPlan = (values, opts) => {
    const { forms, fields } = __jxScan();
    const errors = [];
    const planned = [];
    for (const key of Object.keys(values)) {
      const m = __jxMatch(fields, key, opts.form_index);
      if (m.error === 'ambiguous') {
        errors.push({ key, code: 'ambiguous', message: m.count + ' fields match this key; use a unique name/id or form_index' });
        continue;
      }
      if (m.error) {
        errors.push({ key, code: 'not_found', message: 'no field matches this name/label/id' });
        continue;
      }
      const problem = __jxValidate(m.field, values[key]);
      if (problem) {
        errors.push({ key, code: problem.code, message: problem.message });
        continue;
      }
      planned.push({ key, field: m.field });
    }
    let targetForm = null;
    if (opts.form_index != null) {
      targetForm = forms[opts.form_index] || null;
      if (!targetForm) errors.push({ key: '_submit', code: 'not_found', message: 'form_index does not exist' });
    } else {
      const idx = [...new Set(planned.map(p => p.field.form_index).filter(i => i != null))];
      if (idx.length === 1) targetForm = forms[idx[0]];
      else if (idx.length > 1 && opts.submit) {
        errors.push({ key: '_submit', code: 'ambiguous', message: 'fields span multiple forms; give form_index to submit' });
      }
    }
    if (opts.submit) {
      if (!targetForm && !errors.some(e => e.key === '_submit')) {
        errors.push({ key: '_submit', code: 'no_form', message: 'target fields are not inside a form; cannot submit' });
      }
      if (targetForm) {
        const plannedFields = new Map(planned.map(p => [p.field, values[p.key]]));
        for (const f of fields) {
          if (f.formEl !== targetForm || !f.required || f.disabled) continue;
          const plannedValue = plannedFields.get(f);
          const filled = plannedValue !== undefined
            ? !(plannedValue === '' || plannedValue === false || (Array.isArray(plannedValue) && plannedValue.length === 0))
            : __jxExistingFilled(f);
          if (!filled) {
            errors.push({
              key: f.name || f.label || f.id || '(unnamed)',
              code: 'required', message: 'required field would still be empty at submit',
            });
          }
        }
      }
    }
    return { forms, fields, planned, errors, targetForm };
  };
  const __jxMeta = (p) => ({
    key: p.key, label: __jxCap(p.field.label, 500), name: __jxCap(p.field.name, 500),
    type: p.field.type, form_index: p.field.form_index,
  });
  const __jxSetValue = (el, text) => {
    const proto = el.tagName === 'TEXTAREA' ? HTMLTextAreaElement.prototype : HTMLInputElement.prototype;
    const desc = Object.getOwnPropertyDescriptor(proto, 'value');
    if (desc && desc.set) desc.set.call(el, text); else el.value = text;
    el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
    el.dispatchEvent(new Event('change', { bubbles: true, composed: true }));
  };
  const __jxApply = (values, opts) => {
    const plan = __jxPlan(values, opts);
    if (plan.errors.length) return { errors: plan.errors, planned: plan.planned.map(__jxMeta), filled: [], file_fields: [] };
    const filled = [];
    const fileFields = [];
    for (const p of plan.planned) {
      const f = p.field;
      const el = f.els[0];
      const value = values[p.key];
      if (f.type === 'file') {
        const token = 'jx-form-' + Math.random().toString(36).slice(2, 10) + '-' + fileFields.length;
        el.setAttribute('data-jx-form-file', token);
        fileFields.push({ key: p.key, token, multiple: f.multiple });
        filled.push(__jxMeta(p));
        continue;
      }
      if (f.type === 'checkbox' && f.els.length === 1) {
        if (!!el.checked !== value) el.click();
      } else if (f.type === 'checkbox') {
        const wanted = new Set((Array.isArray(value) ? value : [value]).map(w => {
          const opt = (__jxOptions(f) || []).find(o => o.value === w || o.label === w);
          return opt ? opt.value : w;
        }));
        for (const e of f.els) if (!!e.checked !== wanted.has(e.value)) e.click();
      } else if (f.type === 'radio') {
        const target = f.els.find(e => e.value === value || __jxFieldLabel(e) === value);
        if (target && !target.checked) target.click();
      } else if (f.type === 'select') {
        const wanted = new Set((Array.isArray(value) ? value : [value]).map(w => {
          const opt = Array.from(el.options).find(o => o.value === w || (o.label || o.text) === w);
          return opt ? opt.value : w;
        }));
        for (const o of el.options) o.selected = wanted.has(o.value);
        el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
        el.dispatchEvent(new Event('change', { bubbles: true, composed: true }));
      } else if (f.type === 'contenteditable') {
        el.focus();
        el.textContent = String(value);
        el.dispatchEvent(new Event('input', { bubbles: true, composed: true }));
      } else {
        __jxSetValue(el, String(value));
      }
      filled.push(__jxMeta(p));
    }
    return {
      errors: [], planned: plan.planned.map(__jxMeta), filled, file_fields: fileFields,
      form: plan.targetForm ? {
        index: plan.planned.length ? plan.planned[0].field.form_index : opts.form_index,
        id: __jxCap(plan.targetForm.id || null, 500), name: __jxCap(plan.targetForm.name || null, 500),
      } : null,
    };
  };
"#;

fn eval_form(conn: &mut CdpConnection, context_id: Option<i64>, expr: String) -> JxResult<Value> {
    jx_dom::dom::evaluate_in(conn, &expr, context_id)
}

pub fn form_schema(conn: &mut CdpConnection, context_id: Option<i64>) -> JxResult<Value> {
    eval_form(
        conn,
        context_id,
        format!(
            "(() => {{ {} {FORM_JS} return __jxSchema(); }})()",
            jx_dom::dom::DEEP_JS
        ),
    )
}

fn plan_result(planned: Value, errors: Value, opts: &FillFormOptions, form: Value) -> Value {
    let ok = errors.as_array().map(|a| a.is_empty()).unwrap_or(false);
    json!({
        "ok": ok,
        "dry_run": opts.dry_run,
        "planned": planned,
        "filled": [],
        "errors": errors,
        "submitted": false,
        "form": form,
    })
}

pub fn fill_form(
    conn: &mut CdpConnection,
    values: &Value,
    opts: &FillFormOptions,
    context_id: Option<i64>,
) -> JxResult<Value> {
    validate_values(values)?;
    if let Some(i) = opts.form_index {
        if i > 10_000 {
            return Err(invalid("form_index is unreasonably large"));
        }
    }
    let opts_json = json!({
        "submit": opts.submit,
        "form_index": opts.form_index,
    });
    let values_json = serde_json::to_string(values)?;
    let opts_str = serde_json::to_string(&opts_json)?;

    // Phase 1: plan + validate in-page. No mutation.
    let plan = eval_form(
        conn,
        context_id,
        format!(
            "(() => {{ {} {FORM_JS} const plan = __jxPlan({values_json}, {opts_str}); return {{ errors: plan.errors, planned: plan.planned.map(__jxMeta), file_keys: plan.planned.filter(p => p.field.type === 'file').map(p => p.key) }}; }})()",
            jx_dom::dom::DEEP_JS
        ),
    )?;
    let errors = plan.get("errors").cloned().unwrap_or(json!([]));
    let planned = plan.get("planned").cloned().unwrap_or(json!([]));
    if errors.as_array().map(|a| !a.is_empty()).unwrap_or(false) {
        return Ok(plan_result(planned, errors, opts, Value::Null));
    }
    let file_keys: Vec<String> = plan
        .get("file_keys")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // File permission + path validation before any mutation.
    let mut file_paths: Vec<(String, Vec<String>)> = Vec::new();
    if !file_keys.is_empty() {
        if !opts.allow_upload {
            let errs: Vec<Value> = file_keys
                .iter()
                .map(|k| {
                    json!({
                        "key": k, "code": "permission_denied",
                        "message": "filling a file field requires DOWNLOAD permission (like upload)",
                    })
                })
                .collect();
            return Ok(plan_result(planned, json!(errs), opts, Value::Null));
        }
        for key in &file_keys {
            let raw = values.get(key).cloned().unwrap_or(Value::Null);
            let paths: Vec<String> = match &raw {
                Value::String(s) => vec![s.clone()],
                Value::Array(items) => items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect(),
                _ => Vec::new(),
            };
            match super::actions::validate_upload_files(&paths) {
                Ok(canonical) => file_paths.push((key.clone(), canonical)),
                Err(e) => {
                    // Message from validate_upload_files names the
                    // path the caller supplied; keep the code, drop
                    // path detail from the per-field error.
                    let _ = e;
                    return Ok(plan_result(
                        planned,
                        json!([{
                            "key": key, "code": "invalid_file",
                            "message": "file path is missing, not a regular file, or over the upload caps",
                        }]),
                        opts,
                        Value::Null,
                    ));
                }
            }
        }
    }
    if opts.dry_run {
        return Ok(plan_result(planned, json!([]), opts, Value::Null));
    }

    // Phase 2: apply (re-plans in-page; DOM may have changed).
    let applied = eval_form(
        conn,
        context_id,
        format!(
            "(() => {{ {} {FORM_JS} return __jxApply({values_json}, {opts_str}); }})()",
            jx_dom::dom::DEEP_JS
        ),
    )?;
    let apply_errors = applied.get("errors").cloned().unwrap_or(json!([]));
    if apply_errors
        .as_array()
        .map(|a| !a.is_empty())
        .unwrap_or(false)
    {
        return Ok(plan_result(
            applied.get("planned").cloned().unwrap_or(planned),
            apply_errors,
            opts,
            Value::Null,
        ));
    }
    let filled = applied.get("filled").cloned().unwrap_or(json!([]));
    let form = applied.get("form").cloned().unwrap_or(Value::Null);

    // Phase 3: files via CDP on the tagged inputs, then cleanup.
    let mut result_errors: Vec<Value> = Vec::new();
    if let Some(file_fields) = applied.get("file_fields").and_then(Value::as_array) {
        for ff in file_fields {
            let key = ff.get("key").and_then(Value::as_str).unwrap_or_default();
            let token = ff.get("token").and_then(Value::as_str).unwrap_or_default();
            let selector = format!("[data-jx-form-file=\"{token}\"]");
            let paths = file_paths
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, p)| p.clone())
                .unwrap_or_default();
            if let Err(e) =
                super::actions::set_file_input_files_in(conn, &selector, &paths, context_id)
            {
                let _ = e;
                result_errors.push(json!({
                    "key": key, "code": "invalid_file",
                    "message": "browser refused the file selection",
                }));
            }
        }
        let _ = eval_form(
            conn,
            context_id,
            format!(
                "(() => {{ {} for (const el of deepQueryAll('[data-jx-form-file]')) el.removeAttribute('data-jx-form-file'); return true; }})()",
                jx_dom::dom::DEEP_JS
            ),
        );
    }

    // Phase 4: explicit submit.
    let mut submitted = false;
    if opts.submit && result_errors.is_empty() {
        let form_index = form
            .get("index")
            .and_then(Value::as_u64)
            .map(|i| i as usize)
            .or(opts.form_index);
        let submit = eval_form(
            conn,
            context_id,
            format!(
                "(() => {{ {} {FORM_JS} const forms = deepQueryAll('form'); const form = forms[{idx}]; if (!form) return {{ submitted: false, errors: [{{ key: '_submit', code: 'no_form', message: 'form no longer present' }}] }}; if (!form.checkValidity()) {{ const bad = Array.from(form.elements).filter(e => e.willValidate && !e.validity.valid).slice(0, 50).map(e => ({{ key: e.name || __jxFieldLabel(e) || e.id || '(unnamed)', code: 'constraint', message: 'field fails browser validation at submit' }})); return {{ submitted: false, errors: bad }}; }} form.requestSubmit(); return {{ submitted: true, errors: [] }}; }})()",
                jx_dom::dom::DEEP_JS,
                idx = form_index.unwrap_or(0)
            ),
        )?;
        submitted = submit
            .get("submitted")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if let Some(errs) = submit.get("errors").and_then(Value::as_array) {
            result_errors.extend(errs.iter().cloned());
        }
    }

    Ok(json!({
        "ok": result_errors.is_empty(),
        "dry_run": false,
        "planned": planned,
        "filled": filled,
        "errors": result_errors,
        "submitted": submitted,
        "form": form,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_shape_validation() {
        assert!(
            validate_values(&json!({ "name": "x", "age": 3, "ok": true, "tags": ["a"] })).is_ok()
        );
        assert!(validate_values(&json!({})).is_err());
        assert!(validate_values(&json!([])).is_err());
        assert!(validate_values(&json!({ "a": { "nested": 1 } })).is_err());
        assert!(validate_values(&json!({ "a": null })).is_err());
        assert!(validate_values(&json!({ "a": [1, 2] })).is_err());
        let many: Value = (0..201)
            .map(|i| (format!("k{i}"), json!("v")))
            .collect::<serde_json::Map<_, _>>()
            .into();
        assert!(validate_values(&many).is_err());
    }
}
