# ADR-053 — Dashboard local pages

Date: 2026-12-07
Status: accepted, implemented. Amended 2026-12-07: the sign-in cookies
have `__Host-` names over https, the old names are only expired, and the
operator signs in again once ("`__Host-` cookie names" below).
Amended 2026-12-09 (ADR-052, ninth round): the dashboard's operator unlock
was removed. The dashboard sets and reads no sign-in cookie, the read policy
(`[operator_auth] reads`) and the passkey origin are gone, and every read
route, the local pages' list included, refuses a request whose
`Sec-Fetch-Site` or `Origin` header shows that it is cross-site (over plain
http to a host that is not loopback, a browser may send neither; see "Links
that open a new tab"). The grants, the file route and the frame rules below
are unchanged; what this ADR says about the device and unlock cookies
describes the removed implementation.
Amended 2026-12-27: the setting `new_tab_links` lets the links of one static
page open a new browser tab ("Links that open a new tab" below). Every page
without the setting keeps the frame and the headers it had. In this ADR a
page "with the setting" has the value `true`; the value `false` is the same
as a missing key, "without the setting".

## Context

The operator wants pages in the dashboard whose content is his own: pages
that another, private repository builds. That content must not be in this
repository, which is public. This repository therefore holds only a generic
mechanism: a setting that names a folder of static files, a route that
serves them, and a sidebar entry that shows them. Which pages exist, what
they show and where their folders are is the operator's, in his untracked
`nucleus.toml` and in folders outside this repository.

The operator also has web apps of his own that run on other machines, load
live data and save what he changes. A folder of static files cannot do that,
and the static kind's frame can fetch nothing and store nothing. Local pages
therefore have a second kind, the live page: an address of such an app,
shown in a frame by the browser (see "Live pages" below).

## Decision

### Settings

`nucleus.toml` (untracked; `nucleus.toml.example` has a commented example):

```toml
[[dashboard.local_pages]]
slug = "example"          # /pages/example in the web app
title = "Example"         # the sidebar label
dir = "/absolute/path/to/a/folder/with/index.html"
new_tab_links = true      # optional, default false; true only with dir

[[dashboard.local_pages]]
slug = "example-app"
title = "Example app"
url = "https://app.example.test/"   # a live page: url instead of dir
```

`nucleus_core::config::LocalPageEntry` reads each entry without failing: a
missing field, a field of the wrong type, an unknown key or an entry that
is not a table is recorded, and the settings load. A `local_pages` value
that is not an array (`local_pages = "x"`, a single inline table) loads as
one entry that names the problem. The dashboard checks every entry when it
starts (`handlers::local_pages::check`):

- `slug`: 1 to 32 characters of `a-z`, `0-9` and `-`; not in
  `RESERVED_SLUGS`, the routes the dashboard already uses. A web test checks
  that every page of the web app is in that list.
- `title`: 1 to 40 characters, not only spaces, no control characters.
- `dir` or `url`: exactly one of the two. `dir` makes a static page, `url`
  a live page. The list reports an entry as `live` when it has `url` and
  no `dir`, else as `static`.
- `url` (`handlers::local_pages::check_live_url`): an absolute URL with
  scheme `https`; a host name or an IPv4 address whose name has only
  letters, digits, `.` and `-` (a Content-Security-Policy source cannot
  name an IPv6 address); no user name or password; no fragment; and no
  conflict with the dashboard's own origins, which refuses every loopback
  address (`localhost`, `127.0.0.0/8`) because the dashboard is served on
  one (see "Live pages"). `http`, and a loopback address at all, only under
  the test-only setting `live_pages_on_loopback_for_tests` (see "Loopback
  addresses").
- A reason never contains the address: it names the entry by its slug
  (`the url of "<slug>"`) and the rule that failed. An address can hold a
  user name and password, a path or a query; none of them is written to
  the log or to the list.
- `dir`: an absolute path to a directory with an `index.html` that the file
  route would serve (checked with the file route's own routine, below: a
  symlink `index.html` that leaves the folder or reaches a dotfile is
  refused). It is resolved once (symlinks included); files are served from
  the resolved folder.
- `new_tab_links`: a boolean, false when it is missing. `true` is only for
  an entry with `dir`; an entry with `url` and `true` is not available. What
  it gives the page is in "Links that open a new tab".
- Duplicates, one rule: the first entry that passes every other check takes
  its slug and, for a static page, its folder. A later entry with that slug
  (of either kind), or a static page with a folder that is the same as,
  inside or around a taken folder, is not available. Two live pages may
  have the same origin.
  An entry that fails a check takes nothing, so it cannot hide a later
  valid entry with the same slug. Without the folder rule, a grant for the
  outer page could read the inner page's files.

A wrong entry is logged once and listed as not available with the reason. It
never stops the dashboard. The list checks again, at each request, that
`index.html` is still there.

A build from before 2026-12-27 does not know the key `new_tab_links`, and an
unknown key makes an entry wrong, so that build lists the page as not
available. Install the new build before the key is written into
`nucleus.toml`, and remove the key before an older build is put back.

### Routes

- 2026-12-09 (ADR-052, ninth round): the read policy below was removed; the
  list answers every same-origin request and refuses one whose
  `Sec-Fetch-Site` or `Origin` header shows that it is cross-site ("Links
  that open a new tab" says when a browser sends neither).
- `GET /api/local-pages`, class read: under the dashboard's read policy
  (`[operator_auth] reads`), the same as every other read route. Every
  entry with `slug`, `title`, `kind` (`static` or `live`), `available`,
  `reason`, and for an available page `frame_url`: for a static page the
  URL of its `index.html` with a grant, for a live page its address; and for
  an available static page `sandbox`, the whole value of the frame's
  `sandbox` attribute (`null` for every other entry). The wire types
  `LocalPageView` and `LocalPageKind` are generated by ts-rs.

  Consequence: anyone who can read the dashboard can read the local pages.
  With `reads = "open"` (the default) that is every browser on the tailnet
  that can reach the dashboard, without a sign-in; with `reads = "device"`
  it is an unlocked device. No separate sign-in is required for the local
  pages; this was decided on review, so that the local pages follow the
  same policy as every other read page.
- `GET /local-pages/{slug}/{grant}/{*path}`, class grant: one file of that
  page's folder. Every other path under `/local-pages` (`/local-pages`, a
  path without a grant or without a file, any method) is answered with 404
  and the route's headers: by the file router's own fallback, and for
  `/local-pages/`, which the nest does not take, by the web app's fallback
  (`handlers::local_pages::prefix_not_found`). No path of the prefix gets
  the web app's `index.html`.

### Why the file route has its own class

The page is shown in `<iframe sandbox="allow-scripts">` (with two more flags
for a page with `new_tab_links`), always without `allow-same-origin`, so the
frame's document has an opaque origin. The browser does not send the
dashboard's cookies, which are `SameSite=Strict`, with the requests of that
document (its stylesheet, scripts, images, fonts, links to other pages of the
folder). When the dashboard is opened over https or at a loopback address,
it sends each of them as `Sec-Fetch-Site: cross-site`; over plain http to
another host it does not send that header. The read check refuses a request
with `Sec-Fetch-Site: cross-site` and needs the device cookie in device mode,
so the file route cannot use it.

The file route therefore checks a grant in the path
(`route_policy::Class::Grant`, `route_policy::Grants`): the expiry and an
HMAC-SHA256 over the route prefix, the slug and the expiry, under a random key
the process makes when it starts. Only the list route issues grants, so only
a browser that passed the read check gets one. A grant opens only the folder
of the page it was issued for, lasts 12 hours, and ends when the dashboard
restarts; the web app reads the list again at every visit of a local page, so
the frame URL is fresh. A refusal is 401 without `needs_confirmation`,
because an unlock does not give a grant. Neither the device cookie nor the
unlock cookie replaces the grant. Relative links in the page keep the grant,
since it is a path segment of the page's own URL.

#### What a grant allows, and for how long

A grant is a bearer credential: it is not bound to a browser, a device or a
sign-in. Whoever holds a copy of a frame URL can read every file the file
route serves from that page's folder until the grant expires, that is up to
12 hours after it was issued, or until the dashboard restarts (the key is
made at start and kept only in memory, so a restart ends every grant).
Signing out, locking the dashboard or removing a device does not end a
grant already issued. This 12-hour replay window is accepted: the content
is static pages the operator's own read policy already lets the holder
read through the list.

Where a grant URL can be found, and what the dashboard does about each:

- The dashboard's request log: the request span writes the path with the
  grant segment replaced by `<grant>` (`handlers::local_pages::redacted_uri`,
  used by the `TraceLayer` in `with_spa`); no warning of the route prints a
  path. A reverse proxy in front of the dashboard writes its own access log
  if one is configured; that log is outside this repository and holds the
  full path.
- The `Referer` header: every answer of the route carries `Referrer-Policy:
  no-referrer`, and the frame has `referrerpolicy="no-referrer"`. A page's
  own HTML can set another policy on its own links and requests (a
  `<meta name="referrer">`, a `referrerpolicy` attribute), and its scripts
  can read their own URL, so a page can give its grant away; only the
  operator's own pages are configured.
- Browser history: the address bar of the dashboard shows `/pages/<slug>`
  without a grant, but the frame's own session history, and the history of
  a tab where a frame URL was opened directly, hold the grant URL.

`tests/route_classes.rs` checks the class like the others: without a grant,
and with only the device cookie, the route is refused; the frame URL from the
list opens the page with a cross-site request and no cookie, and does not
open another page.

### What the file route serves

Regular files inside the page's folder only:

- the requested path is split into segments; an empty segment, `.`, `..`, a
  segment that starts with a dot, a backslash or a NUL is refused
  (percent-encoded forms are decoded first);
- the file is opened with directory descriptors only
  (`handlers::local_pages::open_in_root`): starting at `/`, every component
  of the folder's path and of the requested path is opened with
  `openat(O_NOFOLLOW | O_NONBLOCK)` from the descriptor of the directory
  before it. A symlink met on the way is read with `readlinkat` and its
  target resolved the same way (`..` returns to the descriptor before; at
  most 40 symlinks). The chain of names actually opened must start with the
  folder's path and have no name inside it that starts with a dot. A leaf,
  a parent or the folder replaced between two steps therefore cannot move
  the result out of the folder: no step opens a path, and a component
  replaced by a symlink is resolved again from descriptors already held;
- the type comes from a fixed table by extension, for the requested name and
  for the resolved file: `html`, `css`, `js`, `json`, `svg`, `png`,
  `jpg`/`jpeg`, `webp`, `woff2`; any other file is refused (415);
- the opened descriptor must be a regular file of at most 10 MiB (413
  above), checked with `fstat`; a FIFO or other special file is opened
  without blocking and refused by its type. At most 10 MiB is read even when
  the file grows meanwhile.

The settings check at start and the list at each request check `index.html`
with the same routine, so a page is listed as available only when the file
route would serve its `index.html`.

Not detected: a hard link inside the folder to a file elsewhere is a
regular file inside the folder. Creating one needs write access to the
folder.

Every answer of the route, refusals included, carries:

- `Content-Security-Policy: sandbox allow-scripts; default-src 'none';
  img-src 'self' data:; style-src 'self' 'unsafe-inline'; script-src 'self';
  font-src 'self'; connect-src 'none'; frame-ancestors 'self';
  base-uri 'none'; form-action 'none'` (`handlers::local_pages::CSP`). A
  served file of a page with `new_tab_links = true` has the same policy with
  `sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox`
  (`handlers::local_pages::NEW_TAB_FRAME`); a refusal has the first form
  whatever the page's setting is;
- `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`,
  `Referrer-Policy: no-referrer`;
- `Access-Control-Allow-Origin: null`, because a module script or a font
  requested by an opaque-origin document is a CORS request. It allows no
  cookie and no other route; the grant is still required.

A served file carries a second `Content-Security-Policy` header
(`handlers::local_pages::scoped_csp`), with `S` =
`<host>/local-pages/<slug>/<grant>/`: `default-src 'none'; img-src S data:;
style-src S 'unsafe-inline'; script-src S; font-src S`. A browser enforces
every policy it receives, so a resource must pass both: the first limits it
to the dashboard's origin, the second to the page's own grant path. A CSP
source with a path must name a host; `<host>` is the request's `Host`
header (`name` or `name:port`, letters, digits, `.` and `-` only), written
without a scheme so that it matches the page's own scheme. Chromium did not
match a page's own files with `*` as the host, which is why the header is
used. Without a usable `Host` (none, a bracketed IPv6 address, any other
character) the second policy is `default-src 'none'`: the page shows
without any resource. A page therefore cannot load a stylesheet, script,
image or font of another page or of the dashboard, even one it knows the
URL of.

The `sandbox` directive applies the frame's sandbox to the
response itself. A document of the route has an opaque origin wherever it
is shown: in the dashboard's frame, and also when its grant URL is opened
directly in a tab. Its scripts never run with the dashboard's origin, so
they cannot read the dashboard's `localStorage`, `sessionStorage`,
IndexedDB or cookies (reading `document.cookie` in an opaque origin throws
`SecurityError`), and cannot reach the DOM of a dashboard window. The
browser still sends the dashboard's cookies with the first request of a
directly opened grant URL (a top-level navigation); the file route ignores
them.

A page must therefore keep its scripts in files (inline scripts are refused
by `script-src`), may use inline styles, and cannot call any API
(`connect-src 'none'`) or load a resource from another site or another
path.

What remains possible, because neither CSP nor the sandbox can stop it:

- A directly opened page can navigate its own tab to any URL, by a link or
  by script (`location.href = …`). The URL can carry data the page's
  scripts can read, which is the page's own files and its own URL (with
  the grant). CSP had a directive for this (`navigate-to`); it was removed
  from CSP Level 3 and no browser implements it. The sandbox stops the
  frame from navigating the dashboard's page (no `allow-top-navigation`),
  opening a window (no `allow-popups`, except for a page with
  `new_tab_links`, next section) and posting a form (no `allow-forms`, and
  `form-action 'none'`).
- Inside the dashboard, the dashboard page's `frame-src` (see "The
  dashboard page's Content-Security-Policy" below) also applies to the
  frame's own navigations: a static page can navigate its frame only to
  another path under `/local-pages/` or to the origin of a configured live
  page. Checked in Chromium: a script of a static page that sets
  `location.href` to another origin is refused ("Framing … violates …
  frame-src"), and the other origin receives no request.

#### Links that open a new tab

Without `allow-popups` a link with `target="_blank"` does nothing. An entry
with `new_tab_links = true` gets `allow-scripts allow-popups
allow-popups-to-escape-sandbox` instead of `allow-scripts`, in the frame's
`sandbox` attribute and in the `sandbox` directive of its files. Both need
the flags, because a browser applies the restrictions of both. The flags are
written once on the server (`handlers::local_pages::static_frame!`), which
makes the header from them and sends them to the web app in the list.

`allow-popups-to-escape-sandbox` is needed because a new tab otherwise
inherits the page's sandbox: the site opened in it has an opaque origin and
the page's other restrictions, so its scripts cannot use its cookies or
storage and its forms do not work. With the flag the tab gets the cookies
that a link from another site gets: `SameSite=Lax` ones, and not
`SameSite=Strict` ones in the first request.

What the setting gives a page:

- After a click, the page can open any address in a new tab, the
  dashboard's own pages included. The new tab does not get the page's
  sandbox. A document in it is in a sandbox only when its own answer has a
  `sandbox` directive, for example a file under `/local-pages`. The address
  can carry data that the page's scripts can read: the page's own files and
  its own URL with the grant.
- The sandbox does not require a click. Only the browser's popup blocker
  does, and only with its default setting for the dashboard's site: when
  popups are allowed for that site, a script of the page can open tabs
  whenever the page is shown.
- A tab that a script opens without `noopener` leaves the page a handle to
  it. With the handle the page can navigate that tab again later, also after
  another site has loaded in it. A site that sends
  `Cross-Origin-Opener-Policy` can end that handle. A link with
  `target="_blank"` leaves no handle unless it has `rel="opener"`.

What stays refused, as for every static page: the dashboard's origin,
cookies, storage and page (no `allow-same-origin`), navigating the
dashboard's page (no `allow-top-navigation` of any form), forms (no
`allow-forms`), dialogs (no `allow-modals`), and `fetch` (`connect-src
'none'`).

A new tab that the page opens on a read route of the dashboard is a
cross-site request, which the route refuses with 403 when the browser sends
`Sec-Fetch-Site: cross-site`. Browsers send that header to https and loopback
addresses. Over plain http to another host there is no such header and the
route answers; the page still cannot read the answer.

The setting is per page because the other pages do not need it. A live
page's sandbox does not change; its line above the frame has a new-tab link
of its own.

### Live pages

A live page is a web app at another origin that the operator runs himself.
The browser loads it into a frame by its address. The dashboard does not
fetch the address, does not proxy it, does not serve any of its files and
gives it nothing: no cookie, no grant, no access to the API. The list
route returns the address as written in the settings (after the check).

#### Why the origin must differ

The frame has `allow-same-origin`, so the app runs with its own origin: its
own `localStorage`, IndexedDB and cookies, and `fetch` to its own server.
An app needs this to load and save data. If the address were on the
dashboard's own origin, the same flag would give the framed document the
dashboard's origin: it could read the dashboard's storage and page, remove
its own sandbox through the parent, and call the dashboard's API with the
dashboard's cookies. The settings check therefore refuses an address whose
origin is one of the dashboard's origins (`handlers::local_pages::conflict`):

- the configured ones: `NUCLEUS_PUBLIC_URL` (until 2026-12-09 also
  `[operator_auth] passkey_origin` when set), and the loopback address
  the dashboard listens on (`http://127.0.0.1:<port>` and
  `http://localhost:<port>`,
  `[ports] nucleus_dashboard`), `handlers::local_pages::dashboard_origins`;
- the one a request used, and the configured ones again: at every list
  request, and for the page's `Content-Security-Policy` below, the
  request's `Host` header read with the address's scheme (the request's own
  scheme is not known behind the proxy) and every configured origin above
  (`handlers::local_pages::live_now`, `LiveRules`). A page that conflicts
  with one of them is not available to that request and its origin is not
  allowed in that page's `frame-src`.

The same host on another port or scheme is refused as well: cookies are
kept per host, not per port, so an app there could set cookies that the
dashboard then receives. The dashboard's cookies are `HttpOnly` and its
API refuses `same-site` requests, so such an app could not read them or
use them, but it could replace them.

#### Loopback addresses

An address on a loopback host (`localhost`, `127.0.0.0/8`) is refused
whenever the dashboard is served on a loopback host, which it always is
(it listens on `127.0.0.1:<port>`, and `dashboard_origins` names that
address by number and by name). Cookies ignore ports, so the browser sends
the dashboard's cookies, `HttpOnly` ones included, with the frame's first
request to an app on another loopback port; `SameSite=Strict` does not
stop it, because that request is same-site. The rule is wider than the
cookie rule (`localhost` and `127.0.0.1` are different cookie hosts) so
that it is one check without exceptions by name.

The one exception is the setting `[dashboard]
live_pages_on_loopback_for_tests = true`. It is test-only: it is absent
from `nucleus.toml.example` (a core test checks that), the dashboard logs
a warning at start when it is on, and it allows a loopback address on
another port, and `http` for it; the dashboard's own loopback origin stays
refused. It is a setting and not a `cfg(test)` path because the browser
check below runs the real binary against a test app on another loopback
port; a `cfg(test)` path exists only in unit-test builds.

`http` is allowed only under the same exception, for a second reason: a
`frame-src` source with the scheme `http` also matches `https` on the same
host and port (CSP3 §6.7.2.9, scheme-part matching: "A is an ASCII
case-insensitive match for "http", and B is an ASCII case-insensitive
match for "https"" returns "Matches"; the specification's note calls this
"a secure upgrade from an explicitly insecure expression"). A source
without a scheme is upgraded the same way (§6.7.2.8). No source form names
`http` alone, so the operator's dashboard never puts an `http` source in
its policy. Under the test exception `http://127.0.0.1:<port>` in
`frame-src` also admits `https://127.0.0.1:<port>`; one port has one
listening program, so both name the same test app.

#### Behind a reverse proxy

2026-12-09 (ADR-052, ninth round): `[operator_auth] passkey_origin` is
gone, so the configured origins are `NUCLEUS_PUBLIC_URL` alone (with the
loopback addresses). Known limit: a dashboard alias that only
`passkey_origin` named, on a host that is neither the public URL's nor
loopback, is now such an unknown alias on every request that does not
carry it in `Host`, and no live page may use it (README "Remove round 9
settings and files"). An address on the public URL's host at another port
or scheme is still refused.

The check knows the dashboard's addresses from two places: the configured
origins (`NUCLEUS_PUBLIC_URL`; until 2026-12-09 also `[operator_auth]
passkey_origin`) and the request's `Host` header. A proxy that passes the
browser's `Host` (Caddy's `reverse_proxy` does by default) needs nothing
more. A proxy that rewrites
`Host` to the upstream address (`127.0.0.1:<port>`) hides the address the
browser used; the operator must then set `NUCLEUS_PUBLIC_URL` to that
address, and to the only address the proxy serves the dashboard at. An
alias that the proxy serves and that is neither configured nor passed in
`Host` is not known to the dashboard: a live page on that alias would be
accepted and allowed in `frame-src`.

An app on another host of the same site (`app.example.test` beside
`dash.example.test`) is a different origin: its requests to the dashboard
are `same-site`, which the dashboard's read check refuses, and it cannot
read the dashboard's host-only cookies.

#### What the frame may do

```html
<iframe src="<address>"
        sandbox="allow-scripts allow-same-origin allow-forms allow-downloads"
        referrerpolicy="no-referrer">
```

- `allow-scripts`, `allow-same-origin`: the app runs and keeps its own
  origin's storage and cookies (see above).
- `allow-forms`: the app can submit its forms to its own server.
- `allow-downloads`: the app can offer a file to download (an export).
- No `allow-top-navigation` (it cannot navigate the dashboard's page), no
  `allow-popups` (it cannot open windows), no `allow-modals`, and no
  `allow` attribute: no camera, microphone, geolocation, clipboard write,
  fullscreen or other permission-policy feature. No feature was needed for
  the app this was built for; one can be added here with its reason.
- `referrerpolicy="no-referrer"`: the app does not learn the dashboard's
  address from the first request.

#### The dashboard page's Content-Security-Policy

The web app's page (`index.html`, from the fallback in `with_spa`) carries
`Content-Security-Policy: frame-src <host>/local-pages/ <live origins>`
(`LocalPagesState::page_csp`, `handlers::local_pages::frame_src`). It names
only `frame-src`, so it limits frames and nothing else:

- `<host>/local-pages/`: the static pages' file route, with the request's
  `Host` and no scheme, as in `scoped_csp`; left out without a usable
  `Host`;
- each origin of an available live page once, without a path (an app
  moves between its own paths), sorted;
- `frame-src 'none'` when nothing is left.

A frame of any other origin, or of another path of the dashboard, is
refused by the browser. A redirect of the app to another origin (a sign-in
page of another site) is refused too; such an app is opened with the
new-tab link.

A redirect to the dashboard's own origin is not refused by `frame-src`:
after a redirect the path of a source is ignored (CSP3 §6.7.2.8, the path
is compared only when the redirect count is 0), so `<host>/local-pages/`
then matches every path of the dashboard. Without a second rule the frame
would show the real dashboard under the live page's title, with the
dashboard's origin, which can reach its parent through the
`allow-same-origin` flag.

#### The dashboard never renders in a frame

Every answer of the dashboard outside the static local-page route (the
page and its deep links, every API answer and refusal, `/assets`, the
404s and the page's errors) carries `X-Frame-Options: DENY` and
`frame-ancestors 'none'` (`deny_framing`, `forbid_framing` in `lib.rs`, a
layer over the whole app in `with_spa`). The directive is added to each
policy the answer already has (the page's `frame-src` becomes
`frame-src …; frame-ancestors 'none'`); a `frame-ancestors` already in a
policy is replaced, because a browser uses the first of two directives
with one name; an answer without a policy gets `frame-ancestors 'none'`
as its own. The browser therefore refuses to show any dashboard document
in any frame, the dashboard's own frames included, and a live page's
redirect to the dashboard ends in a refused frame.

Every answer under `/local-pages` keeps the route's own policy
(`frame-ancestors 'self'` with its `sandbox` directive): the dashboard
frames those files, and their documents have an opaque origin wherever
they are shown. `tests/route_classes.rs` checks both rules for every route
of the whole app, and `frame_policy_tests` in `lib.rs` checks each kind of
answer (the page, a deep link, an open and a read API answer, a refusal,
an unknown API path, an asset, a missing asset, the page's 500).

#### `__Host-` cookie names (changed 2026-12-07)

2026-12-09 (ADR-052, ninth round): removed with the operator unlock. The
dashboard sets no cookie under any of the names below, reads none, and no
longer expires the names from before 2026-12-07; a browser that still has
one sends it to no effect until it expires.

Until 2026-12-07 the dashboard's cookies (device, unlock, passkey
ceremony) omitted `Domain` and were `HttpOnly` and `SameSite=Strict`, but
had no `__Host-` prefix and were `Secure` only with `[operator_auth]
secure_cookie` (default false). An app on a sibling or parent host of the
dashboard (`app.example.test` beside `dash.example.test`) could not read
them, but could set cookies with the same names for `example.test`, and
the parser read the first match, so such a cookie could shadow the
dashboard's and sign the operator out (a token still had to be valid).

The names now depend on the request's transport class
(`handlers::operator_gate::Transport`, decided by
`OperatorGate::transport`). These inputs decide it, and nothing else:

1. **The listener.** The dashboard binds `127.0.0.1` only, so every
   request comes from this machine: its browser, or the bundled tailnet
   proxy (Caddy, written by `tools/caddy/install.sh`).
2. **`[operator_auth] secure_cookie = true`**: every request is https,
   whatever its headers say. For a proxy that serves https and does not
   send `X-Forwarded-Proto`.
3. **`X-Forwarded-Proto`**, the value the proxy sets. Exactly one header
   field whose whole value is `https` (case and surrounding spaces
   ignored) is https. Any other value (`http`, a list such as
   `https, http`, an empty value) or more than one field is the other
   class.
4. **The proxy's other forwarding headers.** Without `X-Forwarded-Proto`,
   a `Forwarded`, `X-Forwarded-For` or `X-Forwarded-Host` header gives the
   other class: the request came through a proxy that did not say it
   served https.
5. **The Host.** Otherwise exactly one Host header with a loopback name
   (`localhost`, `*.localhost`, `127.0.0.0/8`, `::1`) is loopback http for
   development. No Host, two Host headers, or any other name is the other
   class.

The classes:

- **https**: `__Host-nucleus_operator_unlock`, `__Host-nucleus_device` and
  `__Host-nucleus_passkey_ceremony`, each `Secure; HttpOnly;
  SameSite=Strict; Path=/` without `Domain`. A browser keeps a `__Host-`
  cookie only when the exact host set it over https with these
  attributes, so no sibling or parent host can set or replace one.
- **loopback http for development**: the development names
  `nucleus_dev_operator_unlock`, `nucleus_dev_device`,
  `nucleus_dev_passkey_ceremony`, the same attributes without `Secure`.
  These names are read and written only in this class. Development on this
  machine (the browser at `http://localhost:<port>`, or the Vite server,
  which passes the browser's Host and adds no forwarding header) works
  without https.
- **other**: no cookie name is read and no cookie is set, not even an
  expiry. A valid token under any name is not accepted, an unlock is
  refused with "open its https address", and a lock changes nothing.

Behind the bundled proxy a client cannot move a request into the
development class. Caddy's `reverse_proxy` sets `X-Forwarded-Proto` to the
scheme it served and `X-Forwarded-For` to the client's address, and
replaces any value the client sent for them, because the generated
configuration trusts no proxy in front of it (no `trusted_proxies`). The
tailnet sites serve only https, so every proxied request arrives with
`X-Forwarded-Proto: https` and is https whatever Host the client sent. A
proxy other than the bundled one must send `X-Forwarded-Proto: https`, or
the operator sets `secure_cookie = true`; a proxy that sends neither and
rewrites Host to a loopback name and adds no forwarding header would be
taken for development, so such a proxy is not supported.

Only the names of the request's class are read. A name that comes more
than once with a non-empty value (two `Cookie` pairs, or two `Cookie`
lines) is not read at all: the order of the browser's cookies does not say
which one is this host's, so reading the first match would let a planted
cookie win. An empty value (a cleared cookie) is skipped.

The passkey ceremony cookie's path was `/approvals/api/passkey` while the
passkey routes moved to `/operator/api/passkey`, so the browser did not
send it back and a passkey unlock failed with "no ceremony cookie"; it is
now `Path=/`, which `__Host-` requires.

**The old names are never a credential.** The names before 2026-12-07
(`nucleus_operator_unlock`, `nucleus_device`, `nucleus_passkey_ceremony`)
are not read as a credential and not carried over to the new names, even
when the value is a live unlock token or a device token that verifies. A
first version of this change carried a valid old cookie over to the new
name for one release; the review found that it could turn a valid token
planted under the old name by a sibling host into a `__Host-` cookie, and
that its 60-second window did not limit it to one use. It was removed
before it was installed. When a request of the https or development class
carries an old name, the layer `operator_gate::expire_old_cookies` adds
`Set-Cookie` values to the response that expire each old name at `Path=/`
and at `/approvals/api/passkey` (the old ceremony cookie's path), and does
nothing else; the request reaches its route unchanged.

**The operator signs in again once after the update.** Every browser,
phone included, loses its device and unlock cookie with the update and
confirms again with a TOTP code or a registered passkey; that gives the
new names. Reads stay available as the read policy says: with
`[operator_auth] reads = "open"` (the default) every read works without a
cookie, and with `reads = "device"` reads need the new confirmation. A
hard code lockout is undone with `nucleus operator-auth totp-unlock` in
the terminal.

**Lock, sign-out and device revocation.** The page's lock (also its
sign-out, `POST /operator/api/lock`) invalidates every unlock token the
request carries under any unlock name: the https name, the development
name and the old name, every copy of a duplicated name. Its response
expires the class's unlock name, and every old name at `Path=/` and at
the old ceremony path. "Lock all devices" (`POST
/operator/api/lock-devices`, class act) does the same, raises the device
epoch (every device cookie of every browser no longer verifies) and also
expires the class's device name. A request of the other class reads no
cookie, so its lock invalidates nothing and sets nothing.

#### What the other app must do

The frame shows the app only if the app allows it: an app that sends
`X-Frame-Options: DENY` or `SAMEORIGIN`, or a `frame-ancestors` that does
not name the dashboard's origin, is refused by the browser. This is set on
the other app's side, for example `Content-Security-Policy: frame-ancestors
https://dash.example.test`. Its cookies, if it needs them inside the frame,
must be `SameSite=None; Secure`, because the frame is a third-party context
on the dashboard's page; a browser that blocks third-party cookies or
partitions storage gives the frame a storage of its own, separate from the
same app opened in a tab.

The dashboard's page cannot tell that the browser refused the frame: a
refused frame and a shown frame give the parent the same signals (one
`load` event, no readable document, a resource-timing entry with status 0;
checked in Chromium with `X-Frame-Options: DENY` and `frame-ancestors
'none'`). The only other way would be to fetch the address on the server
and read its headers, which this design does not do. The line above the
frame therefore always says, in small text, that an empty frame, or one
that shows an error (Chromium shows an error icon), means the
app does not allow this dashboard to frame it, and gives the link.

### Web

The sidebar lists the available local pages of both kinds in one `local`
section after the built-in groups. `/pages/<slug>` shows a static page in an
`<iframe>` that fills the content area, with the dashboard's top bar and
sidebar kept. The frame's `sandbox` attribute is the list's `sandbox` value:
`allow-scripts`, or `allow-scripts allow-popups
allow-popups-to-escape-sandbox` for a page with `new_tab_links`. The web app
does not decide it, and shows no frame for a static page without the value,
because an `<iframe>` without the attribute has no restrictions. A live page
is shown below a line with its title, `outside address: <host>`, the link
"open in a new tab" (`target="_blank" rel="noopener noreferrer"`) and the
small hint about apps that refuse to be framed; the frame (above) fills the
rest. A page that is not available, an unknown slug and a list that cannot
be read are shown in the dashboard's empty state with the reason.

## What the mechanism must never do

- Run code from the folder in the dashboard process, or execute any file of
  it on the server. The files are only read and sent.
- Serve a file to a browser that the dashboard's read policy refuses: the
  grant comes only from a read route. (A grant already issued works until
  it expires; see above.)
- Give a page access to the dashboard, in the frame or opened directly: no
  `allow-same-origin` (and no other sandbox flag than `allow-scripts`) in the
  frame and in the response's own `sandbox` directive, no cookie, no
  credentials, and `connect-src 'none'`, so the page cannot call the
  dashboard's API or read its page, cookies or storage. The one exception is
  `new_tab_links = true`, which adds `allow-popups` and
  `allow-popups-to-escape-sandbox`, and no other flag, for that page only.
- Fetch, proxy or serve a live page's address, or give a live page any
  cookie, grant or credential of the dashboard. A live page on the
  dashboard's own origin or host, or on a loopback address, is refused
  (loopback only with the test-only setting).
- Render the dashboard itself in a frame: every answer outside
  `/local-pages` carries `X-Frame-Options: DENY` and `frame-ancestors
  'none'`.
- Write a refused address to the log or to the list's reason.
- Hold the operator's page content, page names, folder paths or addresses
  in this repository. Examples in tracked files are made up.

## Verification

- `cargo test -p nucleus-dashboard`, `operator_gate::cookie_tests`: the
  `__Host-` names and attributes over https, the development names over
  loopback http, no cookie over plain http to another host, the class
  decided only by the listed inputs (a client's loopback Host or own
  `X-Forwarded-Proto` behind the proxy stays https; any forwarding header
  without `https`, no Host or two Hosts is the other class), the other
  class reading and setting no cookie, a duplicate or planted cookie that
  cannot shadow the real one, an old name never accepted (a live unlock
  token, a verifying device token) and only expired at both paths, lock
  and device revocation invalidating every supplied unlock token and
  expiring the current and old names, and a valid cookie found after 16
  KiB of other cookies.
- `cargo test -p nucleus-dashboard`: the settings check (every rule), the list,
  the file route (traversal raw and encoded, symlinks out, dotfiles, types
  outside the table, folders, a file over the limit, unknown and unavailable
  slugs, another page's grant, no grant, POST), the headers, the read-policy
  refusals, the grant itself (scope, prefix, key, expiry) and the route
  classes of the whole app.
- `cargo test -p nucleus-core dashboard_config_tests`: a wrong entry loads;
  `new_tab_links` as true, false, missing and not a boolean.
- `npm test` in `nucleus-dashboard/web`: the sidebar entry, the frame's
  attributes, the empty states, the reserved slugs.
- `new_tab_links`: `cargo test -p nucleus-dashboard local_pages` compares the
  whole first policy of served files and the list's `sandbox` for a page with
  the setting and for pages without it, checks that a refusal keeps `CSP`,
  that `true` is refused on a live page, and that a value that is not a
  boolean is refused. `npm test` compares the whole `sandbox` attribute of a
  page with the setting, a page without it and a live page.
- A live run on a scratch workspace with a made-up page in Chromium, in the
  dashboard's frame and with its grant URL opened directly in the tab: the
  page's stylesheet, script file, module script and image load; the inline
  script, an image of the dashboard's own `/assets/` and a `fetch` to the
  dashboard's API are blocked by the policies; `document.cookie`,
  `localStorage`, `sessionStorage` and the parent page throw
  `SecurityError` while the dashboard's own cookie and storage hold values;
  the document's origin is `null` in both cases. The request log shows the
  file path with `<grant>`, and `/local-pages/` answers 404.
- Live pages: `cargo test -p nucleus-dashboard local_pages` checks the
  `url` rules (both keys, neither, a relative address, `http` off loopback,
  other schemes, credentials, a fragment, IPv6, a host a policy cannot name,
  the dashboard's own origin and host, every loopback address without the
  test exception and only another loopback port with it, a slug shared
  with a static page), that no reason contains the user name, password,
  path, query or fragment of the address and that it names the slug, the
  request check against the configured origins under a `Host` rewritten
  to the loopback address, that the page's policy has an `http` source only
  under the test exception, the dashboard's origins, the list's `kind` and
  address and its refusal for a request that reached the dashboard at the
  page's host, and the page's `frame-src` with zero, one and two live
  origins. `npm test` checks the live frame's attributes, the line above it
  and the hint. `frame_policy_tests` and `tests/route_classes.rs` check
  the framing headers of every answer (see "The dashboard never renders in
  a frame").
- A live run of a scratch dashboard on a loopback port with a test app on
  another loopback port in Chromium: in the dashboard's frame the app writes
  and reads its own `localStorage` (the value is kept across visits) and
  fetches a JSON file from its own server; reading the dashboard's
  `localStorage` through the parent throws `SecurityError`; an entry whose
  address is on the dashboard's own origin is logged and listed as not
  available; an app that sends `X-Frame-Options: DENY` shows the browser's
  error in the frame under the hint and the link; a static page's script
  that navigates its frame to another origin is refused by `frame-src`.
- A live run after the review fixes, on a scratch dashboard on a loopback
  port: without the test-only setting, a loopback address and an address
  with a user name and password are listed and logged as not available by
  slug and rule, and neither the log nor the list holds any part of either
  address. With the setting, in Chromium, a test app whose address answers
  with a redirect to the dashboard's own origin gives a refused frame
  ("Framing … violates … frame-ancestors 'none'"), while a static page and
  a normal live page still show in their frames.
- A live run of `new_tab_links` (2026-12-27) in headless Chromium 153, on a
  scratch dashboard with a static page with the setting, one without it and a
  live page, and two local servers as outside sites. In the page with the
  setting, a click on a `target="_blank" rel="noopener noreferrer"` link
  opens a tab where `window.origin` is the site's own, `window.opener` is
  `null`, and the request has the site's `SameSite=Lax` cookie and no
  `Referer`. In the page without it, the same click and a script's
  `window.open` open nothing. In both, the origin is `null`,
  `document.cookie`, `localStorage`, the parent page and `window.top.location
  = …` throw `SecurityError`. A new tab on `/api/local-pages`, by a link with
  `rel="noopener"` and by a script's `window.open`, arrives with
  `Sec-Fetch-Site: cross-site` and without `Origin`, and gets 403. A tab
  opened by a script without `noopener` was navigated again by the page after
  another site had loaded in it; that tab could not navigate the dashboard's
  page through its opener. A `window.open` while the page loads, without a
  click, is stopped by the default popup blocker and opens a tab with the
  blocker off. The live page loads with the same `sandbox` attribute as
  before.
