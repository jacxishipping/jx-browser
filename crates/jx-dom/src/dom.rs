//! Low-level DOM reads through `Runtime.evaluate`.

use jx_cdp::CdpConnection;
use jx_core::{ErrorKind, JxError, JxResult};
use serde_json::{json, Value};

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
            "(() => {{ const el = document.querySelector({sel}); return el ? el.outerHTML : null; }})()",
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

/// Visible text of the document body (or of `selector`), using
/// `innerText` so hidden elements are excluded.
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
            "(() => {{ const el = document.querySelector({sel}); return el ? (el.innerText || '') : null; }})()",
            sel = serde_json::to_string(sel)?
        ),
        None => "(document.body ? document.body.innerText : '')".to_string(),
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

/// Query a single element by CSS selector (first match).
pub fn query_one(conn: &mut CdpConnection, selector: &str) -> JxResult<QueryResult> {
    let expr = format!(
        "(() => {{ const el = document.querySelector({sel}); if (!el) return null; return {{ ref: el.getAttribute('data-jx-ref'), desc: el.tagName.toLowerCase() + (el.id ? '#' + el.id : '') }}; }})()",
        sel = serde_json::to_string(selector)?
    );
    Ok(to_query_result(&evaluate(conn, &expr)?))
}

/// Query all matching elements by CSS selector.
pub fn query_all(conn: &mut CdpConnection, selector: &str) -> JxResult<Vec<QueryResult>> {
    let expr = format!(
        "Array.from(document.querySelectorAll({sel})).map(el => ({{ ref: el.getAttribute('data-jx-ref'), desc: el.tagName.toLowerCase() + (el.id ? '#' + el.id : '') }}))",
        sel = serde_json::to_string(selector)?
    );
    let v = evaluate(conn, &expr)?;
    Ok(v.as_array()
        .map(|arr| arr.iter().map(to_query_result).collect())
        .unwrap_or_default())
}
