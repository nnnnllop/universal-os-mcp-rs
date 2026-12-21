//! Compact 5-check actionability auto-wait layer for direct CDP automation:
//! 1. Attached (`el.isConnected === true`)
//! 2. Visible (non-zero bounding box, not `display:none` / `visibility:hidden` / `opacity:0`)
//! 3. Enabled (not `disabled` or `aria-disabled="true"`)
//! 4. Unobstructed (`scrollIntoView` + `document.elementFromPoint` hits element or descendant)
//! 5. Stable (bounding box unchanged across two consecutive `requestAnimationFrame` ticks)
//!
//! Also produces clear stale-ref diagnostics when an `@eN` ref is invalidated by a DOM/SPA update.

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chromiumoxide::Page;
use chromiumoxide::cdp::browser_protocol::dom::{BackendNodeId, ResolveNodeParams};
use chromiumoxide::cdp::js_protocol::runtime::{
    CallArgument, CallFunctionOnParams, EvaluateParams, RemoteObjectId,
};
use serde::Deserialize;

use crate::ax_tree::AxIndex;

pub const STALE_REF_HINT: &str = "Call browser_snapshot to refresh element refs.";

#[derive(Debug, Clone)]
pub enum TargetSelector {
    Ref(String),
    Css(String),
}

impl TargetSelector {
    pub fn parse(raw: &str) -> Self {
        let s = raw.trim();
        if let Some(rest) = s.strip_prefix("@e")
            && !rest.is_empty()
            && rest.chars().all(|c| c.is_ascii_digit())
        {
            return Self::Ref(s.to_string());
        }
        Self::Css(s.to_string())
    }
}

#[derive(Debug, Clone)]
pub struct ActionablePoint {
    pub object_id: RemoteObjectId,
    pub x: f64,
    pub y: f64,
    pub tag: String,
}

#[derive(Debug, Deserialize)]
struct CheckOutcome {
    ok: bool,
    #[serde(default)]
    detached: bool,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default)]
    tag: String,
}

const ACTIONABILITY_FN: &str = r##"
async function() {
  const el = this;
  if (!el || !el.isConnected) {
    return { ok: false, detached: true, reason: "element detached from DOM" };
  }
  const style = window.getComputedStyle(el);
  if (style.display === "none") {
    return { ok: false, reason: "element has display:none" };
  }
  if (style.visibility === "hidden" || style.visibility === "collapse") {
    return { ok: false, reason: "element visibility is " + style.visibility };
  }
  if (parseFloat(style.opacity || "1") <= 0.01) {
    return { ok: false, reason: "element opacity is 0" };
  }
  if (el.disabled === true || el.getAttribute("aria-disabled") === "true") {
    return { ok: false, reason: "element is disabled" };
  }
  if (typeof el.scrollIntoView === "function") {
    el.scrollIntoView({ block: "center", inline: "center", behavior: "instant" });
  }
  const r1 = el.getBoundingClientRect();
  if (r1.width <= 0 || r1.height <= 0) {
    return { ok: false, reason: "element has zero bounding box" };
  }
  // Stability check across two animation frames
  await new Promise(res => requestAnimationFrame(() => requestAnimationFrame(res)));
  if (!el.isConnected) {
    return { ok: false, detached: true, reason: "element detached during stability check" };
  }
  const r2 = el.getBoundingClientRect();
  if (Math.abs(r1.x - r2.x) > 1.5 || Math.abs(r1.y - r2.y) > 1.5 ||
      Math.abs(r1.width - r2.width) > 1.5 || Math.abs(r1.height - r2.height) > 1.5) {
    return { ok: false, reason: "element layout is still animating/moving" };
  }
  const cx = Math.max(0, Math.min(window.innerWidth - 1, r2.left + r2.width / 2));
  const cy = Math.max(0, Math.min(window.innerHeight - 1, r2.top + r2.height / 2));
  const hit = document.elementFromPoint(cx, cy);
  if (!hit) {
    return { ok: false, reason: "element center is outside viewport" };
  }
  if (hit !== el && !el.contains(hit) && !hit.contains(el)) {
    const cls = (typeof hit.className === "string" && hit.className.trim())
      ? "." + hit.className.trim().split(/\s+/).slice(0, 2).join(".")
      : "";
    const id = hit.id ? "#" + hit.id : "";
    return { ok: false, reason: "occluded by <" + hit.tagName.toLowerCase() + id + cls + ">" };
  }
  return { ok: true, x: cx, y: cy, tag: el.tagName.toLowerCase() };
}
"##;

pub fn stale_ref_error(target: &str, detail: &str) -> anyhow::Error {
    anyhow::anyhow!("Stale or invalid element ref '{target}' ({detail}). {STALE_REF_HINT}")
}

/// Resolve either an `@eN` AX-Tree ref or a CSS selector into a CDP `RemoteObjectId`.
pub async fn resolve_target_object(
    page: &Page,
    ax_index: &AxIndex,
    target: &str,
) -> Result<RemoteObjectId> {
    match TargetSelector::parse(target) {
        TargetSelector::Ref(ref_id) => {
            let Some(node) = ax_index.get(&ref_id) else {
                return Err(stale_ref_error(
                    &ref_id,
                    "ref not found in current snapshot",
                ));
            };
            let params = ResolveNodeParams::builder()
                .backend_node_id(BackendNodeId::new(node.backend_node_id))
                .build();
            let resp = page
                .execute(params)
                .await
                .map_err(|e| stale_ref_error(&ref_id, &format!("DOM changed: {e}")))?;
            resp.result
                .object
                .object_id
                .ok_or_else(|| stale_ref_error(&ref_id, "node no longer exists in DOM"))
        }
        TargetSelector::Css(css) => {
            let escaped = serde_json::to_string(&css)?;
            let expr = format!("document.querySelector({escaped})");
            let params = EvaluateParams::builder()
                .expression(expr)
                .return_by_value(false)
                .build()
                .map_err(|e| anyhow::anyhow!("EvaluateParams build error: {e}"))?;
            let resp = page.execute(params).await?;
            if let Some(id) = resp.result.result.object_id {
                Ok(id)
            } else {
                bail!("CSS selector did not match any element: {css}")
            }
        }
    }
}

/// Wait until `target` passes all 5 actionability checks (or fail immediately on stale `@eN`).
pub async fn wait_until_actionable(
    page: &Page,
    ax_index: &AxIndex,
    target: &str,
    timeout_ms: u64,
) -> Result<ActionablePoint> {
    let is_ref = matches!(TargetSelector::parse(target), TargetSelector::Ref(_));
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 30_000));
    let mut last_reason = "element not found".to_string();

    loop {
        let obj_id = match resolve_target_object(page, ax_index, target).await {
            Ok(id) => id,
            Err(err) => {
                // Stale @eN refs cannot recover by polling — fail fast with refresh hint.
                if is_ref {
                    return Err(err);
                }
                last_reason = err.to_string();
                if Instant::now() >= deadline {
                    bail!("Timed out after {timeout_ms}ms waiting for '{target}': {last_reason}");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        let call = CallFunctionOnParams::builder()
            .object_id(obj_id.clone())
            .function_declaration(ACTIONABILITY_FN)
            .await_promise(true)
            .return_by_value(true)
            .build()
            .map_err(|e| anyhow::anyhow!("CallFunctionOnParams error: {e}"))?;

        match page.execute(call).await {
            Ok(resp) => {
                if let Some(val) = resp.result.result.value
                    && let Ok(outcome) = serde_json::from_value::<CheckOutcome>(val)
                {
                    if outcome.ok {
                        return Ok(ActionablePoint {
                            object_id: obj_id,
                            x: outcome.x,
                            y: outcome.y,
                            tag: outcome.tag,
                        });
                    }
                    if outcome.detached && is_ref {
                        return Err(stale_ref_error(target, &outcome.reason));
                    }
                    last_reason = outcome.reason;
                }
            }
            Err(err) => {
                if is_ref {
                    return Err(stale_ref_error(target, &err.to_string()));
                }
                last_reason = err.to_string();
            }
        }

        if Instant::now() >= deadline {
            bail!(
                "Timed out after {timeout_ms}ms waiting for '{target}' to become actionable: {last_reason}"
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Helper to run a small synchronous JS function against a resolved `RemoteObjectId`.
pub async fn call_on_object(
    page: &Page,
    object_id: RemoteObjectId,
    fn_decl: &str,
    args: Vec<serde_json::Value>,
) -> Result<serde_json::Value> {
    let mut builder = CallFunctionOnParams::builder()
        .object_id(object_id)
        .function_declaration(fn_decl)
        .await_promise(true)
        .return_by_value(true);
    for a in args {
        builder = builder.argument(CallArgument::builder().value(a).build());
    }
    let params = builder
        .build()
        .map_err(|e| anyhow::anyhow!("CallFunctionOnParams build error: {e}"))?;
    let resp = page.execute(params).await?;
    if let Some(exc) = resp.result.exception_details {
        bail!("JS exception: {}", exc.text);
    }
    Ok(resp.result.result.value.unwrap_or(serde_json::Value::Null))
}
