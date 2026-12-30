//! Visual comparison: named screenshot baselines + pixel diff.
//!
//! Approach (no new dependencies): baselines are viewport PNG
//! screenshots stored per owner under the data dir
//! (`visual-baselines/<owner>/<name>.json`, dirs `0700`, files
//! `0600`, atomic write — a screenshot can show logged-in content,
//! so it is treated like other credential-adjacent state). The diff
//! itself runs in-page on a canvas: both PNGs are decoded by
//! Chromium's own image decoder, compared pixel by pixel in a fixed
//! program (the images and options are data, never code), and only
//! statistics, changed-region boxes, and optionally a bounded diff
//! image come back. That avoids hand-rolling a PNG/JPEG decoder
//! (zlib inflate included) in Rust.
//!
//! Bounds: at most [`MAX_BASELINES_PER_OWNER`] baselines per owner,
//! each PNG at most [`MAX_BASELINE_PNG_BYTES`], dimensions at most
//! [`MAX_DIMENSION_PX`] per side and [`MAX_PIXELS`] total (canvas
//! memory), at most [`MAX_MASK_SELECTORS`] mask selectors, at most
//! [`MAX_REGIONS`] reported regions, diff image at most
//! [`MAX_DIFF_IMAGE_B64`] base64 chars (dropped with a flag past
//! that, never silently truncated into a corrupt image).
//!
//! Semantics: viewport screenshots only (full-page/element captures
//! have no stable mask coordinate space); baseline and current must
//! have identical dimensions or the diff fails explicitly (resize
//! the viewport / re-capture). A pixel counts as changed when any
//! RGBA channel differs by more than `threshold` (0-255, default
//! [`DEFAULT_THRESHOLD`]). Mask selectors are CSS selectors (open
//! shadow roots pierced); every match's viewport rect is excluded
//! from both numerator and denominator. Regions are bounding boxes
//! of changed 32px grid cells, merged when adjacent, largest first.

use crate::browser::{lock, Browser};
use crate::checkpoint::validate_component;
use jx_core::{ErrorKind, JxError, JxResult, ScreenshotOptions, SessionId};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const MAX_BASELINES_PER_OWNER: usize = 64;
pub const MAX_BASELINE_PNG_BYTES: usize = 16 * 1024 * 1024;
const MAX_BASELINE_FILE_BYTES: usize = 24 * 1024 * 1024;
pub const MAX_DIMENSION_PX: u32 = 16384;
pub const MAX_PIXELS: u64 = 16 * 1024 * 1024;
pub const MAX_MASK_SELECTORS: usize = 32;
pub const MAX_REGIONS: usize = 20;
pub const MAX_DIFF_IMAGE_B64: usize = 8 * 1024 * 1024;
pub const DEFAULT_THRESHOLD: u64 = 16;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Options for one visual diff, validated before any page work.
#[derive(Debug, Clone)]
pub struct VisualDiffOptions {
    /// Per-channel tolerance 0..=255; a pixel is changed when any
    /// channel differs by more than this.
    pub threshold: u64,
    /// Optional pass bound: `passed` is diff_ratio <= this.
    pub max_diff_ratio: Option<f64>,
    /// CSS selectors whose rects are excluded from the comparison.
    pub mask_selectors: Vec<String>,
    /// Return a bounded PNG highlighting changed pixels.
    pub include_diff_image: bool,
}

impl Default for VisualDiffOptions {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            max_diff_ratio: None,
            mask_selectors: Vec::new(),
            include_diff_image: false,
        }
    }
}

impl VisualDiffOptions {
    pub fn validate(&self) -> JxResult<()> {
        if self.threshold > 255 {
            return Err(JxError::invalid_argument("threshold must be 0..=255"));
        }
        if let Some(r) = self.max_diff_ratio {
            if !r.is_finite() || !(0.0..=1.0).contains(&r) {
                return Err(JxError::invalid_argument(
                    "max_diff_ratio must be a number in 0..=1",
                ));
            }
        }
        if self.mask_selectors.len() > MAX_MASK_SELECTORS {
            return Err(JxError::invalid_argument(format!(
                "at most {MAX_MASK_SELECTORS} mask_selectors"
            )));
        }
        for sel in &self.mask_selectors {
            if sel.is_empty() || sel.len() > 512 {
                return Err(JxError::invalid_argument(
                    "mask selector must be 1..=512 chars",
                ));
            }
        }
        Ok(())
    }
}

/// PNG dimensions from the IHDR chunk (no decoder needed).
fn png_dimensions(bytes: &[u8]) -> JxResult<(u32, u32)> {
    const SIG: &[u8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 24 || &bytes[..8] != SIG || &bytes[12..16] != b"IHDR" {
        return Err(JxError::new(
            ErrorKind::Protocol,
            "screenshot is not a PNG with an IHDR header",
        ));
    }
    let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if w == 0 || h == 0 || w > MAX_DIMENSION_PX || h > MAX_DIMENSION_PX {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("screenshot dimensions {w}x{h} outside 1..={MAX_DIMENSION_PX}"),
        ));
    }
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(JxError::new(
            ErrorKind::ResourceExhausted,
            format!("screenshot {w}x{h} exceeds {MAX_PIXELS} pixels; use a smaller viewport"),
        ));
    }
    Ok((w, h))
}

fn owner_dir(root: &Path, owner: &str) -> JxResult<PathBuf> {
    validate_component("owner", owner)?;
    Ok(root.join(owner))
}

fn baseline_path(root: &Path, owner: &str, name: &str) -> JxResult<PathBuf> {
    validate_component("baseline name", name)?;
    Ok(owner_dir(root, owner)?.join(format!("{name}.json")))
}

/// Atomic 0600 write (same contract as checkpoints).
fn write_atomic(path: &Path, bytes: &[u8]) -> JxResult<()> {
    let dir = path
        .parent()
        .ok_or_else(|| JxError::new(ErrorKind::Io, "baseline path has no parent directory"))?;
    std::fs::create_dir_all(dir)?;
    jx_platform::restrict_permissions(dir);
    let tmp = dir.join(format!(".tmp-{}-{}.json", std::process::id(), now_ms()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        use std::io::Write;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    jx_platform::restrict_file_permissions(&tmp);
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    jx_platform::restrict_file_permissions(path);
    Ok(())
}

fn corrupt(what: &str) -> JxError {
    JxError::invalid_argument(format!("corrupt visual baseline: {what}"))
}

fn read_baseline(path: &Path) -> JxResult<Value> {
    let meta = std::fs::metadata(path)
        .map_err(|_| JxError::not_found("no such baseline for this owner"))?;
    if meta.len() as usize > MAX_BASELINE_FILE_BYTES {
        return Err(corrupt("file exceeds size cap"));
    }
    let raw = std::fs::read_to_string(path)?;
    let v: Value = serde_json::from_str(&raw).map_err(|e| corrupt(&e.to_string()))?;
    if v.get("version").and_then(Value::as_u64) != Some(1) {
        return Err(corrupt("unsupported version"));
    }
    let b64 = v
        .get("png_base64")
        .and_then(Value::as_str)
        .ok_or_else(|| corrupt("missing png_base64"))?;
    if b64.len() > MAX_BASELINE_PNG_BYTES * 4 / 3 + 4 {
        return Err(corrupt("png exceeds size cap"));
    }
    Ok(v)
}

fn meta_view(v: &Value, file_bytes: u64) -> Value {
    json!({
        "name": v.get("name"),
        "owner": v.get("owner"),
        "width": v.get("width"),
        "height": v.get("height"),
        "png_bytes": v.get("png_bytes"),
        "file_bytes": file_bytes,
        "url": v.get("url"),
        "created_at_ms": v.get("created_at_ms"),
        "updated_at_ms": v.get("updated_at_ms"),
    })
}

impl Browser {
    fn baselines_root(&self) -> PathBuf {
        self.handle.paths.visual_baselines.clone()
    }

    /// Capture the active tab's viewport as a named baseline for
    /// `owner` (overwrites an existing baseline of the same name).
    /// Caller authorizes the operation; ownership re-checked here.
    pub fn capture_baseline(&self, id: &SessionId, owner: &str, name: &str) -> JxResult<Value> {
        let root = self.baselines_root();
        let path = baseline_path(&root, owner, name)?;
        let is_new = !path.exists();
        if is_new {
            let count = std::fs::read_dir(owner_dir(&root, owner)?)
                .map(|d| {
                    d.filter(|e| {
                        e.as_ref()
                            .map(|e| e.path().extension().is_some_and(|x| x == "json"))
                            .unwrap_or(false)
                    })
                    .count()
                })
                .unwrap_or(0);
            if count >= MAX_BASELINES_PER_OWNER {
                return Err(JxError::new(
                    ErrorKind::ResourceExhausted,
                    format!(
                        "baseline limit reached ({MAX_BASELINES_PER_OWNER} per owner); delete one first"
                    ),
                ));
            }
        }
        let handle = self
            .handle_of(id)
            .ok_or_else(|| JxError::not_found(format!("no session {id}")))?;
        let (png, url) = {
            let mut session = lock(&handle);
            if session.owner != owner {
                return Err(JxError::permission_denied(format!(
                    "session {id} belongs to {}, not {owner}",
                    session.owner
                )));
            }
            let page = session.active()?;
            let url = page.url().unwrap_or_default();
            let (png, _mime) = page.screenshot(&ScreenshotOptions::default())?;
            (png, url)
        };
        if png.len() > MAX_BASELINE_PNG_BYTES {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                format!(
                    "baseline PNG is {} bytes, cap is {MAX_BASELINE_PNG_BYTES}; use a smaller viewport",
                    png.len()
                ),
            ));
        }
        let (width, height) = png_dimensions(&png)?;
        let now = now_ms();
        let created = if is_new {
            now
        } else {
            read_baseline(&path)
                .ok()
                .and_then(|v| v.get("created_at_ms").and_then(Value::as_u64))
                .unwrap_or(now)
        };
        let value = json!({
            "version": 1,
            "name": name,
            "owner": owner,
            "width": width,
            "height": height,
            "png_bytes": png.len(),
            "url": jx_network::redact::redact_url(&url),
            "created_at_ms": created,
            "updated_at_ms": now,
            "png_base64": jx_core::hash::base64(&png),
        });
        let bytes = serde_json::to_vec(&value)?;
        write_atomic(&path, &bytes)?;
        Ok(meta_view(&value, bytes.len() as u64))
    }

    /// List an owner's baselines (metadata only, never image data).
    pub fn list_baselines(&self, owner: &str) -> JxResult<Value> {
        let dir = owner_dir(&self.baselines_root(), owner)?;
        let mut baselines = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&dir) {
            let mut paths: Vec<PathBuf> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.extension().is_some_and(|x| x == "json"))
                .collect();
            paths.sort();
            for path in paths.iter().take(MAX_BASELINES_PER_OWNER * 2) {
                let name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match read_baseline(path) {
                    Ok(v) => {
                        let bytes = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                        baselines.push(meta_view(&v, bytes));
                    }
                    Err(e) => baselines.push(json!({
                        "name": name, "owner": owner, "corrupt": true,
                        "error": e.to_string(),
                    })),
                }
            }
        }
        Ok(json!({ "owner": owner, "baselines": baselines }))
    }

    /// Delete one of an owner's baselines.
    pub fn delete_baseline(&self, owner: &str, name: &str) -> JxResult<Value> {
        let path = baseline_path(&self.baselines_root(), owner, name)?;
        std::fs::remove_file(&path)
            .map_err(|_| JxError::not_found("no such baseline for this owner"))?;
        Ok(json!({ "deleted": name, "owner": owner }))
    }

    /// Compare the active tab's current viewport against a named
    /// baseline. Caller authorizes; ownership re-checked here.
    pub fn visual_diff(
        &self,
        id: &SessionId,
        owner: &str,
        name: &str,
        opts: &VisualDiffOptions,
    ) -> JxResult<Value> {
        opts.validate()?;
        let path = baseline_path(&self.baselines_root(), owner, name)?;
        let baseline = read_baseline(&path)?;
        if baseline.get("owner").and_then(Value::as_str) != Some(owner) {
            return Err(JxError::permission_denied(
                "baseline belongs to another owner",
            ));
        }
        let baseline_b64 = baseline
            .get("png_base64")
            .and_then(Value::as_str)
            .ok_or_else(|| corrupt("missing png_base64"))?
            .to_string();
        let handle = self
            .handle_of(id)
            .ok_or_else(|| JxError::not_found(format!("no session {id}")))?;
        let mut session = lock(&handle);
        if session.owner != owner {
            return Err(JxError::permission_denied(format!(
                "session {id} belongs to {}, not {owner}",
                session.owner
            )));
        }
        let page = session.active()?;
        let (current_png, _mime) = page.screenshot(&ScreenshotOptions::default())?;
        if current_png.len() > MAX_BASELINE_PNG_BYTES {
            return Err(JxError::new(
                ErrorKind::ResourceExhausted,
                "current screenshot exceeds baseline size cap; use a smaller viewport",
            ));
        }
        let (cw, ch) = png_dimensions(&current_png)?;
        let (bw, bh) = (
            baseline.get("width").and_then(Value::as_u64).unwrap_or(0) as u32,
            baseline.get("height").and_then(Value::as_u64).unwrap_or(0) as u32,
        );
        if (cw, ch) != (bw, bh) {
            return Err(JxError::invalid_argument(format!(
                "dimension mismatch: baseline {name} is {bw}x{bh}, current viewport is {cw}x{ch}; resize the viewport or re-capture the baseline"
            )));
        }
        let current_b64 = jx_core::hash::base64(&current_png);
        let result = diff_in_page(page, &baseline_b64, &current_b64, opts)?;
        let mut out = result;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("name".into(), json!(name));
            obj.insert("owner".into(), json!(owner));
            obj.insert("width".into(), json!(cw));
            obj.insert("height".into(), json!(ch));
            obj.insert("threshold".into(), json!(opts.threshold));
            let ratio = obj.get("diff_ratio").and_then(Value::as_f64).unwrap_or(0.0);
            obj.insert("identical".into(), json!(ratio == 0.0));
            if let Some(max) = opts.max_diff_ratio {
                obj.insert("max_diff_ratio".into(), json!(max));
                obj.insert("passed".into(), json!(ratio <= max));
            }
            // Bound the optional diff image; drop (flagged) past cap.
            if let Some(img) = obj.get("diff_image_base64").and_then(Value::as_str) {
                if img.len() > MAX_DIFF_IMAGE_B64 {
                    obj.remove("diff_image_base64");
                    obj.insert("diff_image_dropped".into(), json!(true));
                }
            }
        }
        Ok(out)
    }
}

/// Fixed in-page diff program. Images/options arrive as JSON data;
/// mask rects are resolved against the live DOM (open shadow roots
/// pierced via the shared deep helpers) and scaled from CSS pixels
/// to screenshot pixels.
fn diff_in_page(
    page: &mut crate::page::Page,
    baseline_b64: &str,
    current_b64: &str,
    opts: &VisualDiffOptions,
) -> JxResult<Value> {
    let payload = json!({
        "baseline": baseline_b64,
        "current": current_b64,
        "threshold": opts.threshold,
        "masks": opts.mask_selectors,
        "include_diff_image": opts.include_diff_image,
        "max_regions": MAX_REGIONS,
        "max_pixels": MAX_PIXELS,
    });
    let expr = format!(
        r#"(async () => {{
  const P = {payload};
  {deep}
  const load = (b64) => new Promise((res, rej) => {{
    const img = new Image();
    img.onload = () => res(img);
    img.onerror = () => rej(new Error('image decode failed'));
    img.src = 'data:image/png;base64,' + b64;
  }});
  const [a, b] = await Promise.all([load(P.baseline), load(P.current)]);
  const w = a.naturalWidth, h = a.naturalHeight;
  if (w !== b.naturalWidth || h !== b.naturalHeight) throw new Error('dimension mismatch in page');
  if (w * h > P.max_pixels) throw new Error('image exceeds pixel cap');
  const mk = () => {{ const c = document.createElement('canvas'); c.width = w; c.height = h; return c; }};
  const ca = mk(), cb = mk();
  ca.getContext('2d').drawImage(a, 0, 0);
  const ctxB = cb.getContext('2d');
  ctxB.drawImage(b, 0, 0);
  const da = ca.getContext('2d').getImageData(0, 0, w, h).data;
  const db = ctxB.getImageData(0, 0, w, h).data;
  // Mask rects: CSS px -> screenshot px.
  const sx = w / Math.max(1, window.innerWidth), sy = h / Math.max(1, window.innerHeight);
  const rects = [];
  const maskNotFound = [];
  for (const sel of P.masks) {{
    let els;
    try {{ els = deepQueryAll(sel); }} catch (e) {{ throw new Error('invalid mask selector: ' + sel); }}
    if (!els.length) {{ maskNotFound.push(sel); continue; }}
    for (const el of els.slice(0, 100)) {{
      const r = el.getBoundingClientRect();
      if (r.width > 0 && r.height > 0) rects.push([r.x * sx, r.y * sy, (r.x + r.width) * sx, (r.y + r.height) * sy]);
    }}
  }}
  const masked = (x, y) => rects.some(r => x >= r[0] && x < r[2] && y >= r[1] && y < r[3]);
  const CELL = 32, cols = Math.ceil(w / CELL), rows = Math.ceil(h / CELL);
  const cells = new Uint32Array(cols * rows);
  let changed = 0, compared = 0, maskedPx = 0;
  let out = null;
  if (P.include_diff_image) out = ctxB.getImageData(0, 0, w, h);
  for (let y = 0; y < h; y++) {{
    for (let x = 0; x < w; x++) {{
      const i = (y * w + x) * 4;
      if (rects.length && masked(x, y)) {{ maskedPx++; continue; }}
      compared++;
      const d = Math.max(
        Math.abs(da[i] - db[i]), Math.abs(da[i+1] - db[i+1]),
        Math.abs(da[i+2] - db[i+2]), Math.abs(da[i+3] - db[i+3]));
      if (d > P.threshold) {{
        changed++;
        cells[Math.floor(y / CELL) * cols + Math.floor(x / CELL)]++;
        if (out) {{ out.data[i] = 255; out.data[i+1] = 0; out.data[i+2] = 0; out.data[i+3] = 255; }}
      }} else if (out) {{
        const g = Math.round((db[i] + db[i+1] + db[i+2]) / 12);
        out.data[i] = g; out.data[i+1] = g; out.data[i+2] = g; out.data[i+3] = 255;
      }}
    }}
  }}
  // Merge adjacent changed cells (4-connectivity) into region boxes.
  const seen = new Uint8Array(cols * rows);
  const regions = [];
  for (let c = 0; c < cells.length; c++) {{
    if (!cells[c] || seen[c]) continue;
    let minX = cols, minY = rows, maxX = 0, maxY = 0, px = 0;
    const stack = [c]; seen[c] = 1;
    while (stack.length) {{
      const cur = stack.pop(), cx = cur % cols, cy = Math.floor(cur / cols);
      px += cells[cur];
      if (cx < minX) minX = cx; if (cx > maxX) maxX = cx;
      if (cy < minY) minY = cy; if (cy > maxY) maxY = cy;
      for (const n of [cur-1, cur+1, cur-cols, cur+cols]) {{
        if (n < 0 || n >= cells.length || seen[n] || !cells[n]) continue;
        const nx = n % cols;
        if (Math.abs(nx - cx) > 1) continue;
        seen[n] = 1; stack.push(n);
      }}
    }}
    regions.push({{
      x: minX * CELL, y: minY * CELL,
      width: Math.min(w, (maxX + 1) * CELL) - minX * CELL,
      height: Math.min(h, (maxY + 1) * CELL) - minY * CELL,
      changed_pixels: px,
    }});
  }}
  regions.sort((p, q) => q.changed_pixels - p.changed_pixels);
  const result = {{
    changed_pixels: changed,
    compared_pixels: compared,
    masked_pixels: maskedPx,
    diff_ratio: compared ? changed / compared : 0,
    regions: regions.slice(0, P.max_regions),
    regions_total: regions.length,
    mask_not_found: maskNotFound,
  }};
  if (out) {{
    ctxB.putImageData(out, 0, 0);
    result.diff_image_base64 = cb.toDataURL('image/png').split(',')[1];
    result.diff_image_mime = 'image/png';
  }}
  return result;
}})()"#,
        payload = serde_json::to_string(&payload)?,
        deep = jx_dom::dom::DEEP_JS,
    );
    jx_dom::dom::evaluate(&mut page.conn, &expr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_dimensions_and_caps() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&[0, 0, 0, 13]);
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&800u32.to_be_bytes());
        png.extend_from_slice(&600u32.to_be_bytes());
        assert_eq!(png_dimensions(&png).unwrap(), (800, 600));
        assert!(png_dimensions(b"not a png at all......").is_err());
        let mut big = png.clone();
        big[16..20].copy_from_slice(&20000u32.to_be_bytes());
        assert!(png_dimensions(&big).is_err());
    }

    #[test]
    fn options_validation() {
        assert!(VisualDiffOptions::default().validate().is_ok());
        let mut o = VisualDiffOptions {
            threshold: 256,
            ..Default::default()
        };
        assert!(o.validate().is_err());
        o.threshold = 0;
        o.max_diff_ratio = Some(1.5);
        assert!(o.validate().is_err());
        o.max_diff_ratio = Some(0.01);
        o.mask_selectors = vec!["#x".into(); MAX_MASK_SELECTORS + 1];
        assert!(o.validate().is_err());
    }
}
