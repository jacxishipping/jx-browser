//! Test emulation (viewport, locale, timezone, geolocation, user
//! agent) and cookie/storage management for a session.
//!
//! Emulation exists so agents can test *their own* sites as they
//! render at other viewports, locales and timezones. It is plain CDP
//! `Emulation.*` override — the same mechanism DevTools device mode
//! uses — and is not anti-detection/stealth tooling: it does not hide
//! automation, spoof fingerprints beyond the explicit overrides the
//! caller asked for, or evade bot checks.
//!
//! Cookie values are credentials: they are never written to logs or
//! the action trace (names/domains/counts only), matching the
//! redaction rules for typed text and network headers.

use crate::page::Page;
use crate::session::Session;
use jx_core::{JxError, JxResult};
use serde_json::{json, Value};

/// Viewport/device metrics override.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub device_scale_factor: f64,
    pub mobile: bool,
    pub touch: bool,
}

/// Geolocation override (test coordinates supplied by the caller).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Geolocation {
    pub latitude: f64,
    pub longitude: f64,
    pub accuracy: f64,
}

/// A partial emulation update: `None` fields leave the current
/// override untouched, so callers can change one aspect live.
/// `clear` resets every override (and the geolocation permission).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EmulationOptions {
    pub viewport: Option<Viewport>,
    pub locale: Option<String>,
    pub timezone: Option<String>,
    pub geolocation: Option<Geolocation>,
    pub user_agent: Option<String>,
    pub clear: bool,
}

impl EmulationOptions {
    pub fn is_empty(&self) -> bool {
        !self.clear
            && self.viewport.is_none()
            && self.locale.is_none()
            && self.timezone.is_none()
            && self.geolocation.is_none()
            && self.user_agent.is_none()
    }

    /// Merge `update` into the stored state (present fields win).
    fn merge(&mut self, update: &EmulationOptions) {
        if update.clear {
            *self = EmulationOptions::default();
            return;
        }
        if update.viewport.is_some() {
            self.viewport = update.viewport;
        }
        if update.locale.is_some() {
            self.locale = update.locale.clone();
        }
        if update.timezone.is_some() {
            self.timezone = update.timezone.clone();
        }
        if update.geolocation.is_some() {
            self.geolocation = update.geolocation;
        }
        if update.user_agent.is_some() {
            self.user_agent = update.user_agent.clone();
        }
    }

    /// Wire form (snake_case), for API responses.
    pub fn to_json(&self) -> Value {
        json!({
            "viewport": self.viewport.map(|v| json!({
                "width": v.width,
                "height": v.height,
                "device_scale_factor": v.device_scale_factor,
                "mobile": v.mobile,
                "touch": v.touch,
            })),
            "locale": self.locale,
            "timezone": self.timezone,
            "geolocation": self.geolocation.map(|g| json!({
                "latitude": g.latitude,
                "longitude": g.longitude,
                "accuracy": g.accuracy,
            })),
            "user_agent": self.user_agent,
        })
    }

    /// Parse + validate from the MCP/REST JSON shape. Unknown keys
    /// are rejected rather than silently ignored (no dead knobs).
    pub fn from_json(v: &Value) -> JxResult<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| JxError::invalid_argument("emulation must be an object"))?;
        let mut out = EmulationOptions::default();
        for (key, val) in obj {
            match key.as_str() {
                "clear" => {
                    out.clear = val.as_bool().ok_or_else(|| {
                        JxError::invalid_argument("emulation.clear must be a boolean")
                    })?;
                }
                "viewport" => out.viewport = Some(parse_viewport(val)?),
                "locale" => out.locale = Some(validate_locale(str_field(val, "locale")?)?),
                "timezone" => out.timezone = Some(validate_timezone(str_field(val, "timezone")?)?),
                "geolocation" => out.geolocation = Some(parse_geolocation(val)?),
                "user_agent" | "userAgent" => {
                    out.user_agent = Some(validate_user_agent(str_field(val, "user_agent")?)?)
                }
                other => {
                    return Err(JxError::invalid_argument(format!(
                        "unknown emulation field {other}"
                    )))
                }
            }
        }
        if out.clear && !out.is_empty() {
            // is_empty() is false when clear is set; check the rest.
            let rest = EmulationOptions {
                clear: false,
                ..out.clone()
            };
            if !rest.is_empty() {
                return Err(JxError::invalid_argument(
                    "emulation.clear cannot be combined with other fields",
                ));
            }
        }
        Ok(out)
    }
}

fn str_field<'a>(v: &'a Value, name: &str) -> JxResult<&'a str> {
    v.as_str()
        .ok_or_else(|| JxError::invalid_argument(format!("emulation.{name} must be a string")))
}

fn parse_viewport(v: &Value) -> JxResult<Viewport> {
    let obj = v
        .as_object()
        .ok_or_else(|| JxError::invalid_argument("emulation.viewport must be an object"))?;
    let mut vp = Viewport {
        width: 0,
        height: 0,
        device_scale_factor: 1.0,
        mobile: false,
        touch: false,
    };
    for (key, val) in obj {
        match key.as_str() {
            "width" => vp.width = dim(val, "width")?,
            "height" => vp.height = dim(val, "height")?,
            "device_scale_factor" | "deviceScaleFactor" => {
                vp.device_scale_factor = val.as_f64().ok_or_else(|| {
                    JxError::invalid_argument("device_scale_factor must be a number")
                })?;
            }
            "mobile" => {
                vp.mobile = val
                    .as_bool()
                    .ok_or_else(|| JxError::invalid_argument("mobile must be a boolean"))?
            }
            "touch" => {
                vp.touch = val
                    .as_bool()
                    .ok_or_else(|| JxError::invalid_argument("touch must be a boolean"))?
            }
            other => {
                return Err(JxError::invalid_argument(format!(
                    "unknown viewport field {other}"
                )))
            }
        }
    }
    if vp.width == 0 || vp.height == 0 {
        return Err(JxError::invalid_argument(
            "viewport requires width and height",
        ));
    }
    if !(0.1..=5.0).contains(&vp.device_scale_factor) || !vp.device_scale_factor.is_finite() {
        return Err(JxError::invalid_argument(
            "device_scale_factor must be between 0.1 and 5",
        ));
    }
    Ok(vp)
}

fn dim(v: &Value, name: &str) -> JxResult<u32> {
    let n = v
        .as_u64()
        .ok_or_else(|| JxError::invalid_argument(format!("viewport {name} must be an integer")))?;
    if !(100..=8192).contains(&n) {
        return Err(JxError::invalid_argument(format!(
            "viewport {name} must be between 100 and 8192"
        )));
    }
    Ok(n as u32)
}

fn parse_geolocation(v: &Value) -> JxResult<Geolocation> {
    let obj = v
        .as_object()
        .ok_or_else(|| JxError::invalid_argument("emulation.geolocation must be an object"))?;
    let (mut lat, mut lon, mut acc) = (None, None, 1.0f64);
    for (key, val) in obj {
        match key.as_str() {
            "latitude" => lat = val.as_f64(),
            "longitude" => lon = val.as_f64(),
            "accuracy" => {
                acc = val.as_f64().ok_or_else(|| {
                    JxError::invalid_argument("geolocation.accuracy must be a number")
                })?
            }
            other => {
                return Err(JxError::invalid_argument(format!(
                    "unknown geolocation field {other}"
                )))
            }
        }
    }
    let latitude = lat.ok_or_else(|| JxError::invalid_argument("geolocation requires latitude"))?;
    let longitude =
        lon.ok_or_else(|| JxError::invalid_argument("geolocation requires longitude"))?;
    if !(-90.0..=90.0).contains(&latitude) || !latitude.is_finite() {
        return Err(JxError::invalid_argument(
            "latitude must be between -90 and 90",
        ));
    }
    if !(-180.0..=180.0).contains(&longitude) || !longitude.is_finite() {
        return Err(JxError::invalid_argument(
            "longitude must be between -180 and 180",
        ));
    }
    if !(0.0..=100_000.0).contains(&acc) || !acc.is_finite() {
        return Err(JxError::invalid_argument(
            "accuracy must be between 0 and 100000 metres",
        ));
    }
    Ok(Geolocation {
        latitude,
        longitude,
        accuracy: acc,
    })
}

fn validate_locale(s: &str) -> JxResult<String> {
    // BCP 47-ish: language[-script][-region][-variants], bounded.
    let ok = (2..=35).contains(&s.len())
        && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !s.ends_with('-')
        && !s.contains("--");
    if !ok {
        return Err(JxError::invalid_argument(format!(
            "invalid locale {s:?}: expected a BCP 47 tag like en-US or de-DE"
        )));
    }
    Ok(s.to_string())
}

fn validate_timezone(s: &str) -> JxResult<String> {
    // IANA names (Europe/Berlin, America/New_York, UTC). Chromium is
    // the final arbiter; this bounds charset/length up front.
    let ok = (1..=64).contains(&s.len())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-' | '+'))
        && !s.starts_with('/')
        && !s.ends_with('/')
        && !s.contains("//")
        && (s.contains('/') || matches!(s, "UTC" | "GMT"));
    if !ok {
        return Err(JxError::invalid_argument(format!(
            "invalid timezone {s:?}: expected an IANA name like Europe/Berlin or UTC"
        )));
    }
    Ok(s.to_string())
}

fn validate_user_agent(s: &str) -> JxResult<String> {
    if s.is_empty() || s.len() > 512 || s.chars().any(|c| c.is_control()) {
        return Err(JxError::invalid_argument(
            "user_agent must be 1-512 chars without control characters",
        ));
    }
    Ok(s.to_string())
}

/// One cookie to set, parsed + validated from JSON.
#[derive(Debug, Clone, PartialEq)]
pub struct CookieSpec {
    pub name: String,
    pub value: String,
    pub url: Option<String>,
    pub domain: Option<String>,
    pub path: Option<String>,
    pub secure: Option<bool>,
    pub http_only: Option<bool>,
    pub same_site: Option<String>,
    pub expires: Option<f64>,
}

/// Cap on cookies returned in one call; beyond it the result is
/// truncated and flagged rather than unbounded.
pub const MAX_COOKIES_RETURNED: usize = 500;
const MAX_COOKIE_NAME: usize = 256;
const MAX_COOKIE_VALUE: usize = 4096;

fn validate_cookie_name(name: &str) -> JxResult<()> {
    // RFC 6265 token: no separators, whitespace or controls.
    let ok = !name.is_empty()
        && name.len() <= MAX_COOKIE_NAME
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        });
    if !ok {
        return Err(JxError::invalid_argument(
            "cookie name must be 1-256 RFC 6265 token characters",
        ));
    }
    Ok(())
}

fn validate_cookie_url(url: &str) -> JxResult<()> {
    if url.len() > 2048 || !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(JxError::invalid_argument(
            "cookie url must be an http(s) URL of at most 2048 chars",
        ));
    }
    Ok(())
}

impl CookieSpec {
    pub fn from_json(v: &Value) -> JxResult<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| JxError::invalid_argument("cookie must be an object"))?;
        let mut spec = CookieSpec {
            name: String::new(),
            value: String::new(),
            url: None,
            domain: None,
            path: None,
            secure: None,
            http_only: None,
            same_site: None,
            expires: None,
        };
        let mut have_value = false;
        for (key, val) in obj {
            match key.as_str() {
                "name" => {
                    spec.name = val
                        .as_str()
                        .ok_or_else(|| JxError::invalid_argument("cookie.name must be a string"))?
                        .to_string()
                }
                "value" => {
                    spec.value = val
                        .as_str()
                        .ok_or_else(|| JxError::invalid_argument("cookie.value must be a string"))?
                        .to_string();
                    have_value = true;
                }
                "url" => {
                    let u = val
                        .as_str()
                        .ok_or_else(|| JxError::invalid_argument("cookie.url must be a string"))?;
                    validate_cookie_url(u)?;
                    spec.url = Some(u.to_string());
                }
                "domain" => {
                    let d = val.as_str().ok_or_else(|| {
                        JxError::invalid_argument("cookie.domain must be a string")
                    })?;
                    let host = d.strip_prefix('.').unwrap_or(d);
                    if d.is_empty()
                        || d.len() > 253
                        || !host
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                    {
                        return Err(JxError::invalid_argument("invalid cookie domain"));
                    }
                    spec.domain = Some(d.to_string());
                }
                "path" => {
                    let p = val
                        .as_str()
                        .ok_or_else(|| JxError::invalid_argument("cookie.path must be a string"))?;
                    if !p.starts_with('/') || p.len() > 1024 || p.chars().any(|c| c.is_control()) {
                        return Err(JxError::invalid_argument(
                            "cookie.path must start with / and be at most 1024 chars",
                        ));
                    }
                    spec.path = Some(p.to_string());
                }
                "secure" => spec.secure = val.as_bool(),
                "http_only" | "httpOnly" => spec.http_only = val.as_bool(),
                "same_site" | "sameSite" => {
                    let s = val.as_str().ok_or_else(|| {
                        JxError::invalid_argument("cookie.same_site must be a string")
                    })?;
                    if !matches!(s, "Strict" | "Lax" | "None") {
                        return Err(JxError::invalid_argument(
                            "cookie.same_site must be Strict, Lax or None",
                        ));
                    }
                    spec.same_site = Some(s.to_string());
                }
                "expires" => {
                    let e = val.as_f64().ok_or_else(|| {
                        JxError::invalid_argument("cookie.expires must be epoch seconds")
                    })?;
                    if !e.is_finite() || e < 0.0 {
                        return Err(JxError::invalid_argument(
                            "cookie.expires must be a non-negative epoch time",
                        ));
                    }
                    spec.expires = Some(e);
                }
                other => {
                    return Err(JxError::invalid_argument(format!(
                        "unknown cookie field {other}"
                    )))
                }
            }
        }
        validate_cookie_name(&spec.name)?;
        if !have_value {
            return Err(JxError::invalid_argument("cookie requires a value"));
        }
        if spec.value.len() > MAX_COOKIE_VALUE
            || spec.value.chars().any(|c| c.is_control() || c == ';')
        {
            return Err(JxError::invalid_argument(
                "cookie value must be at most 4096 chars without controls or ';'",
            ));
        }
        Ok(spec)
    }
}

impl Page {
    /// Apply the present fields of an emulation update to this page.
    pub fn apply_emulation(&mut self, opts: &EmulationOptions) -> JxResult<()> {
        if opts.clear {
            return self.clear_emulation();
        }
        if let Some(vp) = opts.viewport {
            self.conn.call(
                "Emulation.setDeviceMetricsOverride",
                json!({
                    "width": vp.width,
                    "height": vp.height,
                    "deviceScaleFactor": vp.device_scale_factor,
                    "mobile": vp.mobile,
                }),
            )?;
            self.conn.call(
                "Emulation.setTouchEmulationEnabled",
                json!({ "enabled": vp.touch, "maxTouchPoints": if vp.touch { 5 } else { 1 } }),
            )?;
        }
        if let Some(locale) = &opts.locale {
            self.conn
                .call("Emulation.setLocaleOverride", json!({ "locale": locale }))?;
        }
        if let Some(tz) = &opts.timezone {
            self.conn
                .call("Emulation.setTimezoneOverride", json!({ "timezoneId": tz }))?;
        }
        if let Some(geo) = opts.geolocation {
            self.conn.call(
                "Emulation.setGeolocationOverride",
                json!({
                    "latitude": geo.latitude,
                    "longitude": geo.longitude,
                    "accuracy": geo.accuracy,
                }),
            )?;
        }
        if opts.user_agent.is_some() || opts.locale.is_some() {
            // setLocaleOverride drives Intl defaults but not
            // navigator.language; that comes from acceptLanguage on
            // the UA override. Send both together, preserving the
            // current UA when only the locale is being set.
            let ua = match &opts.user_agent {
                Some(ua) => ua.clone(),
                None => self
                    .evaluate("navigator.userAgent")?
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
            };
            let mut params = json!({ "userAgent": ua });
            if let Some(locale) = &opts.locale {
                params["acceptLanguage"] = json!(locale);
            }
            self.conn.call("Emulation.setUserAgentOverride", params)?;
        }
        // Trace carries shape only: no UA string, no exact coordinates.
        self.record(
            "set_emulation",
            json!({
                "viewport": opts.viewport.map(|v| json!({
                    "width": v.width, "height": v.height,
                    "device_scale_factor": v.device_scale_factor,
                    "mobile": v.mobile, "touch": v.touch,
                })),
                "locale": opts.locale,
                "timezone": opts.timezone,
                "geolocation": opts.geolocation.is_some(),
                "user_agent_chars": opts.user_agent.as_ref().map(|u| u.chars().count()),
            }),
        );
        Ok(())
    }

    /// Remove every emulation override from this page.
    pub fn clear_emulation(&mut self) -> JxResult<()> {
        self.conn
            .call("Emulation.clearDeviceMetricsOverride", json!({}))?;
        let _ = self.conn.call(
            "Emulation.setTouchEmulationEnabled",
            json!({ "enabled": false }),
        );
        // Empty/absent values clear these overrides in CDP.
        let _ = self
            .conn
            .call("Emulation.setLocaleOverride", json!({ "locale": "" }));
        let _ = self
            .conn
            .call("Emulation.setTimezoneOverride", json!({ "timezoneId": "" }));
        let _ = self
            .conn
            .call("Emulation.clearGeolocationOverride", json!({}));
        let _ = self
            .conn
            .call("Emulation.setUserAgentOverride", json!({ "userAgent": "" }));
        self.record("clear_emulation", json!({}));
        Ok(())
    }

    /// Cookies visible to this session. With `urls`, only cookies for
    /// those URLs (`Network.getCookies`); without, all cookies in the
    /// session's profile/context (`Network.getAllCookies`). Bounded:
    /// at most [`MAX_COOKIES_RETURNED`], with `truncated` flagged.
    pub fn get_cookies(&mut self, urls: Option<&[String]>) -> JxResult<Value> {
        let result = match urls {
            Some(urls) => {
                if urls.len() > 20 {
                    return Err(JxError::invalid_argument("at most 20 cookie urls"));
                }
                for u in urls {
                    validate_cookie_url(u)?;
                }
                self.conn
                    .call("Network.getCookies", json!({ "urls": urls }))?
            }
            None => self.conn.call("Network.getAllCookies", json!({}))?,
        };
        let all = result
            .get("cookies")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let truncated = all.len() > MAX_COOKIES_RETURNED;
        let cookies: Vec<Value> = all
            .into_iter()
            .take(MAX_COOKIES_RETURNED)
            .map(|c| {
                json!({
                    "name": c.get("name"),
                    "value": c.get("value"),
                    "domain": c.get("domain"),
                    "path": c.get("path"),
                    "expires": c.get("expires"),
                    "size": c.get("size"),
                    "http_only": c.get("httpOnly"),
                    "secure": c.get("secure"),
                    "session": c.get("session"),
                    "same_site": c.get("sameSite"),
                })
            })
            .collect();
        // Count only in the trace — values are credentials.
        self.record("get_cookies", json!({ "count": cookies.len() }));
        Ok(json!({ "cookies": cookies, "truncated": truncated }))
    }

    /// Set one cookie. Without `url`/`domain`, the active page's URL
    /// is used, so the cookie lands on the site being tested.
    pub fn set_cookie(&mut self, spec: &CookieSpec) -> JxResult<()> {
        let mut params = json!({ "name": spec.name, "value": spec.value });
        match (&spec.url, &spec.domain) {
            (Some(u), _) => params["url"] = json!(u),
            (None, Some(d)) => params["domain"] = json!(d),
            (None, None) => {
                let current = self.url()?;
                validate_cookie_url(&current).map_err(|_| {
                    JxError::invalid_argument(
                        "cookie needs url or domain when the page is not on an http(s) site",
                    )
                })?;
                params["url"] = json!(current);
            }
        }
        if let Some(p) = &spec.path {
            params["path"] = json!(p);
        }
        if let Some(s) = spec.secure {
            params["secure"] = json!(s);
        }
        if let Some(h) = spec.http_only {
            params["httpOnly"] = json!(h);
        }
        if let Some(ss) = &spec.same_site {
            params["sameSite"] = json!(ss);
        }
        if let Some(e) = spec.expires {
            params["expires"] = json!(e);
        }
        let result = self.conn.call("Network.setCookie", params)?;
        if result.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(JxError::invalid_argument(
                "Chromium rejected the cookie (check domain/path/secure combination)",
            ));
        }
        // Name + domain only; the value never reaches the trace.
        self.record(
            "set_cookie",
            json!({ "name": spec.name, "domain": spec.domain }),
        );
        Ok(())
    }

    /// Delete cookies matching `name` (and optionally url/domain/path).
    pub fn delete_cookies(
        &mut self,
        name: &str,
        url: Option<&str>,
        domain: Option<&str>,
        path: Option<&str>,
    ) -> JxResult<()> {
        validate_cookie_name(name)?;
        let mut params = json!({ "name": name });
        // CDP requires url or domain; default to the active page.
        match (url, domain) {
            (Some(u), _) => {
                validate_cookie_url(u)?;
                params["url"] = json!(u);
            }
            (None, None) => {
                let current = self.url()?;
                validate_cookie_url(&current).map_err(|_| {
                    JxError::invalid_argument(
                        "delete_cookies needs url or domain when the page is not on an http(s) site",
                    )
                })?;
                params["url"] = json!(current);
            }
            (None, Some(_)) => {}
        }
        if let Some(d) = domain {
            params["domain"] = json!(d);
        }
        if let Some(p) = path {
            params["path"] = json!(p);
        }
        self.conn.call("Network.deleteCookies", params)?;
        self.record("delete_cookies", json!({ "name": name }));
        Ok(())
    }

    /// Clear cookies + web storage for the active page's origin.
    /// Other origins in the session are untouched.
    pub fn clear_storage(&mut self) -> JxResult<Value> {
        let origin = self
            .evaluate("location.origin")?
            .as_str()
            .unwrap_or_default()
            .to_string();
        if !(origin.starts_with("http://") || origin.starts_with("https://")) {
            return Err(JxError::invalid_argument(
                "clear_storage needs the page to be on an http(s) origin",
            ));
        }
        self.conn.call(
            "Storage.clearDataForOrigin",
            json!({
                "origin": origin,
                "storageTypes": "cookies,local_storage,session_storage",
            }),
        )?;
        self.record("clear_storage", json!({ "origin": origin }));
        Ok(json!({ "cleared_origin": origin }))
    }
}

impl Session {
    /// Apply an emulation update to every tab and remember it, so
    /// tabs opened later inherit it. Geolocation also grants the
    /// `geolocation` permission scoped to this session (its browser
    /// context in context mode, its dedicated process otherwise) so
    /// the page under test can read the override.
    pub fn set_emulation(&mut self, update: &EmulationOptions) -> JxResult<Value> {
        if update.clear {
            for page in &mut self.pages {
                page.clear_emulation()?;
            }
            self.reset_geolocation_permission();
            self.emulation = EmulationOptions::default();
            return Ok(self.emulation.to_json());
        }
        if update.is_empty() {
            return Err(JxError::invalid_argument(
                "emulation update sets nothing; pass viewport/locale/timezone/geolocation/user_agent or clear",
            ));
        }
        // Merge first, then apply the full stored state: overrides
        // interact (locale rides on the UA override's
        // acceptLanguage), and re-applying is idempotent.
        self.emulation.merge(update);
        let stored = self.emulation.clone();
        for page in &mut self.pages {
            page.apply_emulation(&stored)?;
        }
        if stored.geolocation.is_some() {
            self.grant_geolocation_permission()?;
        }
        Ok(self.emulation.to_json())
    }

    /// Current stored emulation state.
    pub fn emulation_state(&self) -> Value {
        self.emulation.to_json()
    }

    /// Re-apply stored emulation to a freshly opened tab.
    pub(crate) fn apply_stored_emulation(&mut self) -> JxResult<()> {
        if self.emulation.is_empty() {
            return Ok(());
        }
        let stored = self.emulation.clone();
        if let Some(page) = self.pages.last_mut() {
            page.apply_emulation(&stored)?;
        }
        Ok(())
    }

    pub(crate) fn grant_geolocation_permission(&mut self) -> JxResult<()> {
        let mut params = json!({ "permissions": ["geolocation"] });
        // Scope the grant to the origin under test when there is one;
        // an origin-less grant applies session-wide (launch-time
        // emulation before the first navigation).
        if let Ok(page) = self.active() {
            if let Ok(origin) = page.evaluate("location.origin") {
                if let Some(origin) = origin.as_str() {
                    if origin.starts_with("http://") || origin.starts_with("https://") {
                        params["origin"] = json!(origin);
                    }
                }
            }
        }
        if let Some(ctx) = self.process.context_id() {
            params["browserContextId"] = json!(ctx);
        }
        let origin = params
            .get("origin")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string();
        if self.permission_conn.is_none() {
            self.permission_conn = Some(self.browser_conn()?);
        }
        let conn = self.permission_conn.as_mut().expect("just set");
        conn.call("Browser.grantPermissions", params)?;
        // Recorded so list_permissions shows it and clearing
        // emulation can undo exactly this grant (not every
        // permission set through the permissions API).
        self.permissions
            .insert((origin, "geolocation".to_string()), "granted".to_string());
        Ok(())
    }

    fn reset_geolocation_permission(&mut self) {
        // Undo only the emulation geolocation grant(s): a blanket
        // Browser.resetPermissions would also wipe permissions set
        // through the permissions API. Session-wide grants (empty
        // origin, made before first navigation) can only be undone
        // by a full reset; do that only when nothing else is set.
        let geo_origins: Vec<String> = self
            .permissions
            .keys()
            .filter(|(_, name)| name == "geolocation")
            .map(|(origin, _)| origin.clone())
            .collect();
        let others = self
            .permissions
            .keys()
            .any(|(_, name)| name != "geolocation");
        if let Some(conn) = &mut self.permission_conn {
            if geo_origins.iter().any(|o| o.is_empty()) && !others {
                let mut params = json!({});
                if let Some(ctx) = self.process.context_id() {
                    params["browserContextId"] = json!(ctx);
                }
                let _ = conn.call("Browser.resetPermissions", params);
            } else {
                for origin in geo_origins.iter().filter(|o| !o.is_empty()) {
                    let mut params = json!({
                        "permission": { "name": "geolocation" },
                        "setting": "prompt",
                        "origin": origin,
                    });
                    if let Some(ctx) = self.process.context_id() {
                        params["browserContextId"] = json!(ctx);
                    }
                    let _ = conn.call("Browser.setPermission", params);
                }
            }
        }
        self.permissions
            .retain(|(_, name), _| name != "geolocation");
        if self.permissions.is_empty() {
            self.permission_conn = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_full_emulation() {
        let opts = EmulationOptions::from_json(&json!({
            "viewport": {"width": 390, "height": 844, "device_scale_factor": 3, "mobile": true, "touch": true},
            "locale": "de-DE",
            "timezone": "Europe/Berlin",
            "geolocation": {"latitude": 52.52, "longitude": 13.405, "accuracy": 10},
            "user_agent": "TestAgent/1.0"
        }))
        .unwrap();
        assert_eq!(opts.viewport.unwrap().width, 390);
        assert_eq!(opts.locale.as_deref(), Some("de-DE"));
        assert_eq!(opts.geolocation.unwrap().accuracy, 10.0);
    }

    #[test]
    fn rejects_out_of_bounds_and_unknown_fields() {
        for bad in [
            json!({"viewport": {"width": 10, "height": 844}}),
            json!({"viewport": {"width": 390, "height": 99999}}),
            json!({"viewport": {"width": 390, "height": 844, "device_scale_factor": 99}}),
            json!({"viewport": {"width": 390}}),
            json!({"locale": "not a locale!"}),
            json!({"timezone": "Berlin"}),
            json!({"timezone": "../etc/passwd"}),
            json!({"geolocation": {"latitude": 91, "longitude": 0}}),
            json!({"geolocation": {"latitude": 0, "longitude": -181}}),
            json!({"user_agent": ""}),
            json!({"user_agent": "bad\nagent"}),
            json!({"stealth": true}),
            json!({"clear": true, "locale": "de-DE"}),
        ] {
            assert!(EmulationOptions::from_json(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn cookie_spec_validation() {
        let ok = CookieSpec::from_json(&json!({
            "name": "session", "value": "abc", "url": "https://example.com/",
            "http_only": true, "same_site": "Lax"
        }))
        .unwrap();
        assert_eq!(ok.name, "session");
        for bad in [
            json!({"name": "a b", "value": "x"}),
            json!({"name": "a;b", "value": "x"}),
            json!({"name": "a"}),
            json!({"name": "a", "value": "x;y"}),
            json!({"name": "a", "value": "x", "url": "file:///etc/passwd"}),
            json!({"name": "a", "value": "x", "same_site": "Sometimes"}),
            json!({"name": "a", "value": "x", "path": "relative"}),
            json!({"name": "a", "value": "x", "partitioned": true}),
        ] {
            assert!(CookieSpec::from_json(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn merge_keeps_untouched_fields() {
        let mut state = EmulationOptions::from_json(&json!({"locale": "de-DE"})).unwrap();
        state.merge(&EmulationOptions::from_json(&json!({"timezone": "UTC"})).unwrap());
        assert_eq!(state.locale.as_deref(), Some("de-DE"));
        assert_eq!(state.timezone.as_deref(), Some("UTC"));
        state.merge(&EmulationOptions::from_json(&json!({"clear": true})).unwrap());
        assert!(state.is_empty());
    }
}
