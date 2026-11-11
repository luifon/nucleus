//! The functions the broker runs in a frame (ADR-045 §3).
//!
//! Every function runs in an **isolated world** the broker creates for the
//! frame (`Page.createIsolatedWorld`): the page's scripts share the DOM but
//! not the JavaScript globals, so a page that replaces
//! `HTMLFormElement.prototype.requestSubmit`, `URL` or a value setter in its
//! own world does not change what these functions call. Reads go through
//! prototype getters (`Element.prototype.getAttribute.call(form, …)`), never
//! through properties of the form element, because a form's named controls
//! shadow its properties in every world (`<input name="action">` makes
//! `form.action` that input).
//!
//! Each function starts with a marker comment so the tests' scripted
//! browser can tell them apart.

/// Find the field of `kind` (`username`, `password`, `otp`) in this frame:
/// visible, enabled, not read-only. Evaluated as an expression with
/// `__KIND__` replaced; returns the element or `null`.
pub const FIND: &str = r#"/*nucleus:find*/(() => {
  const kind = "__KIND__";
  const P = (proto, name) => Object.getOwnPropertyDescriptor(proto, name).get;
  const getAttr = (el, a) => Element.prototype.getAttribute.call(el, a);
  const typeOf = el => (getAttr(el, "type") || "text").toLowerCase();
  const visible = el => {
    const r = Element.prototype.getClientRects.call(el);
    return r.length > 0 && !P(HTMLInputElement.prototype, "disabled").call(el) && !P(HTMLInputElement.prototype, "readOnly").call(el);
  };
  const words = el => [getAttr(el, "name"), getAttr(el, "id"), getAttr(el, "autocomplete"), getAttr(el, "placeholder"), getAttr(el, "aria-label")]
    .filter(Boolean).join(" ").toLowerCase();
  const inputs = Array.prototype.filter.call(Document.prototype.querySelectorAll.call(document, "input"), visible);
  const otp = el => {
    const t = typeOf(el), w = words(el);
    return ["text", "tel", "number"].includes(t) &&
      (/one-time-code/.test(w) || /\b(otp|totp|mfa|2fa|two.?factor|verification|passcode|security.?code|auth.?code)\b/.test(w) || /(^|[_\-\s])code($|[_\-\s])/.test(w));
  };
  if (kind === "password") return inputs.find(el => typeOf(el) === "password") || null;
  if (kind === "otp") return inputs.find(otp) || null;
  // username: an e-mail field, or a text field named for the account,
  // that is not a code field.
  return inputs.find(el => {
    const t = typeOf(el), w = words(el);
    if (otp(el)) return false;
    if (t === "email") return true;
    return t === "text" && /(user|login|email|e-mail|account|identifier|username)/.test(w);
  }) || null;
})()"#;

/// Common part of the submit functions: the form's effective destination
/// and the element a submit would use. `this` is the field. Only the form
/// and the document can be clobbered by named elements, so only they are
/// read through prototype functions; other elements' properties are safe in
/// the isolated world (the page's expandos live in the page's own world).
const DESTINATION: &str = r#"
  const getAttr = (el, a) => Element.prototype.getAttribute.call(el, a);
  const all = (root, sel) => Array.prototype.slice.call(
    (root.nodeType === 9 ? Document.prototype.querySelectorAll : Element.prototype.querySelectorAll).call(root, sel));
  const form = this.form;
  const doc = this.ownerDocument;
  const isSubmit = b => {
    const t = (getAttr(b, "type") || "submit").toLowerCase();
    return b.localName === "button" ? t === "submit" : (t === "submit" || t === "image");
  };
  const shown = b => b.getClientRects().length > 0 && !b.disabled;
  const named = b => /(log ?in|sign ?in|next|continue|submit|entrar|acessar|continuar)/i.test(
    (b.textContent || "") + " " + (getAttr(b, "value") || "") + " " + (getAttr(b, "aria-label") || ""));
  const submitter = form
    ? (all(form, "button, input").find(b => isSubmit(b) && shown(b)) || null)
    : (all(doc, "button, input[type=submit], input[type=button], input[type=image]").find(b => shown(b) && named(b)) || null);
  let dest;
  if (form) {
    const a = submitter && Element.prototype.hasAttribute.call(submitter, "formaction") ? getAttr(submitter, "formaction") : getAttr(form, "action");
    dest = (a === null || a.trim() === "") ? location.href : new URL(a, Object.getOwnPropertyDescriptor(Node.prototype, "baseURI").get.call(form)).href;
  } else {
    dest = location.href;
  }
"#;

/// The destination a submit of the field's form would send to.
pub fn submit_target() -> String {
    format!("/*nucleus:submit_target*/function() {{{DESTINATION}  return dest;\n}}")
}

/// Submit the field's form only when its destination, read in this same
/// call, is still `expected` (argument 0). Returns `{changed: <url>}` and
/// sends nothing otherwise; `{invalid: true}` when the form's own
/// constraint validation refuses the values (`requestSubmit` would cancel
/// the submit without a request, e.g. a username that is not an e-mail in
/// a `type=email` field); `{sent: true}` after the submit; `{sent: false}`
/// when there is neither a form nor a button to press.
pub fn submit() -> String {
    format!(
        r#"/*nucleus:submit*/function(expected) {{{DESTINATION}
  if (dest !== expected) return {{ changed: dest }};
  if (form) {{
    if (!(submitter && submitter.formNoValidate) && !Element.prototype.hasAttribute.call(form, "novalidate")
        && !HTMLFormElement.prototype.checkValidity.call(form)) return {{ invalid: true }};
    HTMLFormElement.prototype.requestSubmit.call(form, submitter || undefined);
    return {{ sent: true }};
  }}
  if (submitter) {{ submitter.click(); return {{ sent: true }}; }}
  return {{ sent: false }};
}}"#
    )
}

/// Type argument 0 into the field when the frame's origin (read in this
/// same call, from the unforgeable `location`) is one of argument 1. Uses
/// the prototype's value setter and fires `input` and `change`, as typing
/// would. Returns `ok`, `origin` or `detached`.
pub const FILL: &str = r#"/*nucleus:fill*/function(value, permitted) {
  if (!Object.getOwnPropertyDescriptor(Node.prototype, "isConnected").get.call(this)) return "detached";
  if (!permitted.includes(location.origin)) return "origin";
  HTMLElement.prototype.focus.call(this);
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value").set.call(this, value);
  EventTarget.prototype.dispatchEvent.call(this, new Event("input", { bubbles: true }));
  EventTarget.prototype.dispatchEvent.call(this, new Event("change", { bubbles: true }));
  return "ok";
}"#;

/// This frame's `localStorage` as `[[name, value], …]`, or `null` when it
/// cannot be read.
pub const LOCAL_STORAGE: &str = r#"/*nucleus:local_storage*/(() => {
  try {
    const s = window.localStorage, out = [];
    const n = Object.getOwnPropertyDescriptor(Storage.prototype, "length").get.call(s);
    for (let i = 0; i < n; i++) {
      const k = Storage.prototype.key.call(s, i);
      if (k !== null) out.push([k, Storage.prototype.getItem.call(s, k)]);
    }
    return out;
  } catch (e) { return null; }
})()"#;

/// Empty, before the live view shows the page (review M3), every password
/// field of this frame and every `input` or `textarea` whose value holds
/// `secret` whatever its type (a "show password" toggle switches the field
/// to `type="text"`; a server can write the value back into a field), and
/// tell the page (`input` and `change` events) so a framework that keeps
/// the value in its own state forgets it too. Run with
/// `Runtime.callFunctionOn` in the broker's isolated world. Returns the
/// number of such fields that are still not empty (the page put the value
/// back), plus one when the frame's rendered text shows `secret`: the
/// broker then refuses to show the page.
pub const CLEAR_PASSWORDS: &str = r#"/*nucleus:clear_passwords*/function(secret) {
  const getAttr = (el, a) => Element.prototype.getAttribute.call(el, a);
  const all = sel => Array.prototype.slice.call(Document.prototype.querySelectorAll.call(document, sel));
  const inputValue = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value");
  const areaValue = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value");
  const holds = v => typeof secret === "string" && secret !== "" && typeof v === "string" && v.includes(secret);
  const fields = all("input").map(el => [el, inputValue, (getAttr(el, "type") || "").toLowerCase() === "password"])
    .concat(all("textarea").map(el => [el, areaValue, false]));
  const shown = ([el, d, pw]) => { const v = d.get.call(el); return v !== "" && (pw || holds(v)); };
  for (const f of fields) {
    if (!shown(f)) continue;
    f[1].set.call(f[0], "");
    EventTarget.prototype.dispatchEvent.call(f[0], new Event("input", { bubbles: true }));
    EventTarget.prototype.dispatchEvent.call(f[0], new Event("change", { bubbles: true }));
  }
  let left = fields.filter(shown).length;
  const body = document.body;
  if (body && holds(Object.getOwnPropertyDescriptor(HTMLElement.prototype, "innerText").get.call(body))) left++;
  return left;
}"#;
