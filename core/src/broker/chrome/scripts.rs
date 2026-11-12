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

/// The live view's guard of one frame (ADR-045 §6, review M3, H1, H2).
/// Run with `Runtime.callFunctionOn` in the broker's isolated world, which
/// the page's own scripts cannot reach; arguments: the item's password,
/// the mode, then every closed shadow root of the frame (found by the
/// broker through `DOM.getDocument` with `pierce`, since a script cannot
/// reach them).
///
/// It walks the frame's composed tree: the document and every shadow root,
/// open ones found while walking and the closed ones passed in. A place
/// "shows" the password when, compared without letter case:
/// - an `input` or `textarea` value, or a field's `value` attribute, holds
///   it, or a text field's value is a prefix of it (review L6: a
///   `maxlength` field keeps a prefix). The prefix counts from 1 character
///   (review round 2 N7: a page that fills the field one character at a
///   time would otherwise show the first 3), except for a value the
///   operator typed (the last trusted `input` event left it), which counts
///   from 4 characters so his own typing of a name does not end the view;
///   a textarea's default text holds it (`form.reset()` would put either
///   back);
/// - any other attribute holds it;
/// - the rendered text of the document, or the text of a shadow root,
///   holds it.
///
/// Field values and `value` attributes are emptied; the rest cannot be.
///
/// Mode `start` (before the first frame): every non-empty password field
/// is emptied as well, the page is told through `input` and `change`
/// events (a framework that keeps the value forgets it), and a monitor is
/// installed: a mutation observer and `input`/`change`/`reset` listeners
/// on every root, a check at the start of every rendered frame
/// (`requestAnimationFrame`), and a check after the page's own
/// animation-frame callbacks and layout, before the paint (review round 2
/// N4): a `ResizeObserver` created in each frame's animation-frame
/// callback reports its first observation in that frame's resize step,
/// which the browser runs after every animation-frame callback. A value a
/// page writes in its own animation-frame callback and removes in the next
/// task is found there and emptied before it is painted. Each later sighting is counted (and emptied
/// where it can be). Returns what a second pass still finds: the page put
/// a value back at once, or text shows it.
///
/// Mode `check` (before each frame the broker sends): installs the monitor
/// in a frame that has none (a new frame or document), empties what shows
/// the password, and returns that count plus every sighting since
/// `start`. Any number above 0 ends the live view.
pub const CLEAR_PASSWORDS: &str = r#"/*nucleus:clear_passwords*/function(secret, mode, ...closed) {
  const K = "__nucleusLiveGuard";
  let g = globalThis[K];
  if (!g) {
    g = globalThis[K] = { secret: "", sightings: 0, closed: [], watched: new WeakSet(), typed: new WeakMap() };
    const low = s => String(s).toLowerCase();
    // `min`: the shortest prefix of the password that counts (0: none).
    g.matches = (v, min) => {
      if (typeof v !== "string" || v === "" || typeof g.secret !== "string" || g.secret === "") return false;
      const a = low(v), s = low(g.secret);
      return a.includes(s) || (min > 0 && a.length >= min && s.startsWith(a));
    };
    const TEXT = ["text", "search", "email", "url", "tel", "password", "number"];
    g.textual = el => el instanceof HTMLTextAreaElement || (el instanceof HTMLInputElement && TEXT.includes(el.type));
    // A text field's value: from 1 character, or 4 when the operator typed it.
    g.fieldMin = el => (!g.textual(el) ? 0 : g.typed.get(el) === el.value ? 4 : 1);
    g.watch = root => {
      if (g.watched.has(root)) return;
      g.watched.add(root);
      new MutationObserver(() => g.sight()).observe(root, { subtree: true, childList: true, attributes: true, characterData: true });
      for (const t of ["input", "change", "reset"]) {
        root.addEventListener(t, e => {
          // Only the browser makes trusted events: the operator's input.
          if (t === "input" && e.isTrusted && e.target && typeof e.target.value === "string") g.typed.set(e.target, e.target.value);
          g.sight();
          setTimeout(() => g.sight(), 0);
        }, true);
      }
    };
    g.roots = () => {
      const out = [document], seen = new Set(out);
      const add = r => { if (r && !seen.has(r)) { seen.add(r); out.push(r); } };
      for (const r of g.closed) add(r);
      for (let i = 0; i < out.length; i++) {
        const w = document.createTreeWalker(out[i], NodeFilter.SHOW_ELEMENT);
        for (let n = w.nextNode(); n; n = w.nextNode()) add(n.shadowRoot);
      }
      for (const r of out) g.watch(r);
      return out;
    };
    // One pass over every root: { cleared, left }. `all`: empty every
    // non-empty password field too; `events`: tell the page.
    g.scan = (all, events) => {
      let cleared = 0, left = 0;
      g.busy = true;
      try {
      for (const root of g.roots()) {
        const w = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
        for (let el = w.nextNode(); el; el = w.nextNode()) {
          const isInput = el instanceof HTMLInputElement, isArea = el instanceof HTMLTextAreaElement;
          if (isInput || isArea) {
            const v = el.value;
            const hit = g.matches(v, g.fieldMin(el));
            if (v !== "" && (hit || (all && isInput && el.type === "password"))) {
              el.value = "";
              if (hit) cleared++;
              if (events) {
                el.dispatchEvent(new Event("input", { bubbles: true }));
                el.dispatchEvent(new Event("change", { bubbles: true }));
              }
              if (g.matches(el.value, g.fieldMin(el))) left++;
            }
            if (isArea && g.matches(el.defaultValue, 1)) {
              el.defaultValue = "";
              cleared++;
            }
          }
          for (const a of Array.from(el.attributes)) {
            const valueAttr = (isInput || isArea) && a.name === "value";
            if (!g.matches(a.value, valueAttr && g.textual(el) ? 1 : 0)) continue;
            if (valueAttr) {
              el.removeAttribute("value");
              cleared++;
            } else {
              left++;
            }
          }
        }
        let text = "";
        if (root === document) {
          if (document.body) text = document.body.innerText;
          else if (document.documentElement) text = document.documentElement.textContent;
        } else {
          text = root.textContent;
        }
        if (g.matches(text, 0)) left++;
      }
      } finally { g.busy = false; }
      return { cleared, left };
    };
    g.sight = () => {
      // Not inside a pass: its own events and changes are part of it.
      if (!g.secret || g.busy) return;
      const r = g.scan(false, false);
      g.sightings += r.cleared + r.left;
    };
    const tick = () => {
      g.sight();
      // The pass after the page's animation-frame callbacks (review round 2
      // N4): a new observer's first observation of the root element is
      // delivered in this frame's resize step, before the paint.
      if (g.ro) g.ro.disconnect();
      g.ro = new ResizeObserver(() => g.sight());
      g.ro.observe(document.documentElement);
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  }
  g.secret = secret;
  g.closed = closed;
  if (mode === "start") {
    g.scan(true, true);
    const r = g.scan(false, false);
    g.sightings = 0;
    return r.cleared + r.left;
  }
  const r = g.scan(false, false);
  return r.cleared + r.left + g.sightings;
}"#;
