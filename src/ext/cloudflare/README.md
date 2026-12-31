# Cloudflare workflows

Notes for maintainers. Users read the rustdoc of the client methods in
`workflow.rs`, which is the public documentation.

The `cf` feature adds three methods to `AsyncEzCapSolverClient`, all in
`workflow.rs`:

| Client method                            | Does                                                |
| ---------------------------------------- | --------------------------------------------------- |
| `cloudflare_browser()`                   | Returns the browser to present; runs step 1 once    |
| `solve_cloudflare_challenge()`           | Clears a challenge page, or a JSD or precursor page |
| `solve_cloudflare_turnstile_challenge()` | Gets the token of a standalone Turnstile widget     |

## Layout

The flows follow the reference flow, `CloudFlare.py` (v0.2), which is one
class in one file. `workflow.rs` is the same flow as functions, under the same
names and in the same order, so the two can be read side by side:

- The patterns and `replace_precursor_btoa` (`_replace_precursor_btoa`) at
  the top are the reference flow's, and so are the structs after them, but for
  four. Three of those are models in `src/tasks/cloudflare.rs`, because steps
  take them back, and `EncodedPayloadResponse` is the `String` it wraps; a
  comment stands where each one would be.
- Where the reference flow sets up its instance, `workflow.rs` has what the SDK
  adds: `CloudflareVersions` (what steps 1 and 10 named), `BrowserSession`
  (the caller's session, and the browser every request presents), the
  `headers!` macro, which writes a header dict as the reference flow does, and
  the client methods that keep and renew the answers of steps 1 and 10.
- Then come the reference methods, from `get_support_ua_version` to
  `solve_turnstile_challenge`, with `required()`, `has_error_code()`,
  `page_error()` and `is_site_path()` after `post_to_ez`. The client methods
  `solve_cloudflare_challenge` and `solve_cloudflare_turnstile_challenge` stand
  where the reference flow's `solve_cloudflare_challenge` and `solve_turnstile`
  do, and `gen_turnstile_random_value` is `GenTurnstileRandomValue`.

Two modules stand in for the Python libraries the reference flow calls, so the
flow reads the same:

- `options.rs`: `json5.parse(script, consume_trailing=False)` and
  `json.dumps(options, separators=(",", ":"), allow_nan=False)`, with the keys
  of the options object in source order at every depth.
- `urllib.rs`: `urlsplit`, `urljoin`, `urlencode` and `.encode("idna")`,
  ported from CPython 3.12, so every address, `websiteURL` and `origin` or
  `referer` header comes out as the reference flow builds it.

`mod.rs` holds the public results: `CloudflareBrowser`, `CloudflareClearance`,
`CloudflareOutcome` and `CloudflareTurnstileToken`.

## Flows

Every step is a `CloudFlareTaskProxyless` task on the synchronous endpoint.
Between steps, the caller's session fetches or posts what the last step named.

- **Challenge page** (`solve_normal_challenge`), in rounds: read
  `window._cf_chl_opt` (`scrape_5s_first_page`), then step 2 (challenge
  script) and step 3 (first flow). When step 3 names a Turnstile page, steps 4
  to 8 work through it; when it names none, step 8 runs on its own. Then step 9
  (final form) and the form posted back to the page (`send_hash`). When that
  post answers with a precursor challenge, a second round runs on it; a second
  precursor challenge ends the run.
- **JSD or precursor page** (`solve_jsd`): read `window.__CF$cv$params`,
  follow the `main.js` redirect to the script (`scrawl_jsd_page`), step 11,
  and post the submission.
- **Standalone Turnstile** (`solve_turnstile_challenge`): the kept Turnstile
  version builds the widget's page address, then steps 4 to 8.

The doc comments of those three functions list their steps in order.

The payloads of steps 2, 4, 6, 7 and 8 are base64 on the wire; they are posted
as the bytes they stand for, as `application/octet-stream`. Step 9's form and
step 11's submission go as text.

Step 7 runs only when the reply to the big-array payload is at least 12000
characters long, which asks for a click. The waits are literals, where the
reference flow has them:

- A challenge page counts them from the start of the round. With a click, it
  waits 900 to 1000 ms before step 7, and after the click post tops the round
  up to 4000 ms before step 8. Without one, it tops the round up to 3000 ms,
  then waits 30 to 50 ms more.
- A standalone Turnstile waits 1 s before step 7, and nothing else.

## Steps 1 and 10

Their answers hold until the service retires them, so `CloudflareVersions`
keeps them on the client, shared with its clones: each runs once per client,
and concurrent runs wait for one answer instead of paying for their own. When a
step answers:

- `Cloudflare_UA_NOT_SUPPORTED` at step 2 or 11: step 1 runs again at once and
  its browser is kept, then the error is returned. The caller built the session
  for the old browser, so only the caller can start over: build a session for
  `cloudflare_browser()`, fetch the page again and call again.
- `Cloudflare_TURNSTILE_VERSION_NOT_SUPPORTED` at step 4 of a standalone
  Turnstile: step 10 runs again at once, then the error is returned; the next
  run loads the widget at the new version.

Any other refusal, from any step, is returned as it is.

## Differences from the reference flow

These are kept on purpose. Any other difference from the reference flow is a
bug.

- Steps 1 and 10 run on first use and are kept per client; the reference flow
  runs both when it is built. When a renewal fails, nothing is kept and the
  next run asks again; the reference flow keeps the old answer.
- Failures are returned as errors, and a page without a challenge returns
  `CloudflareOutcome::NotTriggered`; the reference flow returns
  `{"errorId": 1, ...}` for both.
- Only the fields a flow reads are checked, with `required()`, and a null
  field counts as missing. The reference flow passes a null on to the next
  step, also needs `socket` from step 5, and fails when step 11 returns more
  fields than it reads.
- Retired answers are recognised by their error code; the reference flow
  matches the error description.
- Steps run through the client's `sync_solve_cloudflare_task_proxyless`. A step
  may take the client's `sync_timeout` (240 s by default) instead of 30 s, the
  API's TLS certificate is checked, and any `errorId` other than 0, or an
  answer that is not ready, fails the step. The reference flow posts with
  `verify=False` and only treats `errorId` 1 as a failure.
- `get_iframe_token` is not ported: the reference flow never calls it.
- Requests stay on the page's site. The script address and the history path a
  challenge page names must be paths on the site (`is_site_path()`), and the
  `main.js` redirect of a JSD page is followed only when it leads to the
  page's own `scheme://netloc`; anything else fails the run before the request
  is sent. The reference flow appends the script address to the site as text
  and follows the redirect anywhere, so a hostile page can aim the caller's
  session at another host, an internal one included, and the reply goes on to
  step 2 or 11. Keep these checks when you follow a new reference version.
- Error messages are the SDK's own. Task fields go out in `CloudflareTask`
  order, which JSON ignores.

Where Rust's libraries differ from Python's:

- A non-ASCII host is encoded through UTS #46 (the `idna` crate) rather than
  Python's IDNA 2003, so `ß.de` becomes `xn--zca.de` instead of `ss.de`.
  ASCII hosts come out the same.
- `urlsplit` does not reject a non-ASCII netloc that NFKC normalization would
  turn into a `/`, `?`, `#`, `@` or `:`.
- `replace_precursor_btoa` leaves `btoa(String(n))` as it is when `n` is
  written in digits other than ASCII ones; Python reads those too.
- The options object may nest at most 512 levels deep, so a deeper one fails
  the run instead of overflowing the stack; the reference flow fails at
  Python's recursion limit.
- A response is read as UTF-8, leniently; the Python lkrequest decodes it with
  the charset its `Content-Type` declares. Cloudflare answers in UTF-8.
- lkrequest reports a failed proxy as an error, never as a response with the
  status 0, so the reference flow's checks for that status stay only to follow
  it.

## Making changes

| Change                                | Where                                                                     |
| ------------------------------------- | ------------------------------------------------------------------------- |
| A new reference version               | Compare it with `workflow.rs` section by section, in the order they share |
| A step sends or returns another field | `CloudflareTask` in `src/tasks/cloudflare.rs` or `CloudflareSolution` in `src/solution.rs`, then the function that runs the step |
| A header set changes                  | The `headers!` of that request's function, in the reference flow's order  |
| A wait or the click threshold changes | The literal in `solve_normal_challenge` or `solve_turnstile_challenge`    |
| Another error code needs handling     | The step that answers it, as `Cloudflare_UA_NOT_SUPPORTED` is at step 2   |
| A page changes shape                  | `scrape_5s_first_page` or `scrawl_jsd_page`                               |

Keep to these rules:

- Keep code where the reference flow keeps it: name a function after the
  reference method it follows, keep the reference flow's order, and write
  inline what the reference flow writes inline, such as a retry loop or a
  base64 decode.
- A flow runs each step with `post_to_ez()` and checks the fields the next step
  needs with `required()`. Keep the order of those checks: the first missing
  field names the error. The log event `cloudflare step failed` carries the
  step.
- Leave a field a step does not take unset: `CloudflareTask` leaves `None`
  out of the request.
- Send every browser-side request through `BrowserSession`, which sends the
  headers in exactly their order.
- Call Python's URL functions through `urllib.rs`, not the `url` crate, which
  reads some addresses differently.
- Behavior a caller sees goes into the rustdoc of the client methods too.
- The Python, Go and JavaScript SDKs implement the same flows; a behavior
  change here usually needs the same change there.

## Checking a change

The workflows have no tests: they follow the reference flow, which changes
often, and tests of its headers, steps and waits would fail with every new
version. `tests/ext_cloudflare_workflow.rs` only checks what the SDK adds: that
requests stay on the page's site.

CI still formats, lints, documents, tests and builds this directory with the
`cf` feature, so a change must pass:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo doc --no-deps --all-features
cargo nextest run --all-features --no-tests pass
cargo check --lib --no-default-features --features cf
```

Then run `examples/cloudflare_challenge.rs` and
`examples/cloudflare_turnstile_challenge.rs` against real pages with your API
key:

```bash
cargo run --example cloudflare_challenge --features cf
```
