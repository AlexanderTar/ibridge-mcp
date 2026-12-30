# Agent instructions

The binary, crates, keychain service and env prefix are `ibridge`. The git repository is `ibridge-mcp`.

## BeautifulRust

Use `rust-best-practices` while writing Rust and `rust-review` while reviewing it. Install the skills at user scope, at commit `b9718436d77ee7bcf17cdcb6aa27628feb95d97a`, and do not commit them:

```sh
npx skills add morganlinton/BeautifulRust@b9718436d77ee7bcf17cdcb6aa27628feb95d97a
```

Never enable BeautifulRust's remote MCP server.

Workspace lints are that commit's `lints/lints.toml`, plus `unsafe_code = "forbid"`. Silence a lint with `#[expect(lint, reason = "...")]` on the narrowest item. Do not use `#[allow]` except in generated code. Do not put `#![deny(warnings)]` in source. CI passes `-D warnings`.

## Crate boundaries

Dependencies point one way:

`ibridge-core` ← `ibridge-auth` ← `ibridge-mail` and `ibridge-dav` ← `ibridge-calendar` and `ibridge-contacts` ← `ibridge-server` ← `ibridge-hosted` ← `ibridge`.

Provider crates never depend on `rmcp`. `anyhow` is allowed only in `crates/ibridge`. Every other crate uses `thiserror`, and its public error enum is `#[non_exhaustive]`. `ibridge-testkit` is `publish = false`.

Binary features: `mail`, `calendar`, `contacts`, `stdio` and `http` are on by default. `hosted` is off by default.

## Error mapping

Each provider crate maps protocol failures onto `Auth`, `Network`, `Protocol`, `NotFound`, `Conflict`, `Forbidden`, `RateLimited`, `Unsupported`, `HostNotAllowed` and `InvalidInput`. One conversion in `ibridge-server` turns those into MCP errors:

- Bad input becomes `invalid_params`.
- `NotFound` and `Conflict` become tool errors that say what to do next.
- `MailboxNotFound` is a tool error that lists the account's real mailbox paths and says a `role` can be named instead. A mailbox name resolves in `crates/ibridge-mail/src/imap/mailbox.rs`: the exact path, else the one path that differs only by case, else the mailbox a nickname stands for (`Sent`, `Trash`, `Spam`, ...). Resolution runs only after the server refuses a `SELECT` (or a `UID MOVE` and `UID COPY`) of the name as written, so an exact path costs no `LIST`. Role names are parsed case-insensitively in `handler.rs`.
- `Refused` is a clean tagged `NO` or `BAD` from IMAP (`map_command`, `done_status`): a tool error saying iCloud refused the request, with no server text because it can hold mail data. `Network` (a lost connection) is a tool error saying iBridge lost the connection and to try again shortly. That holds for every service, not only mail. The same `Network` also comes from the constructors that cannot load the system TLS root certificates (`IcloudConnect::new`, `DavClient::new`); those run at start-up, before any tool call, so no caller sees that message for a host fault. Neither changes the pool rules below: `Network` still discards the lease, `Refused` keeps it. `Protocol` stays for what nobody can act on, such as a reply that lacks `UIDVALIDITY`.
- `Auth` in local mode says to run `ibridge login`. Auth failures are never retried inside a call.
- `Forbidden` is a refused change (a write to a read-only shared calendar, or an item iCloud rejects). The password was accepted. DAV maps only a 401, or a bare 403 on a read, to `Auth`; a bare 403 on a write is `Forbidden` and never counts toward revoking a grant.
- A send has two failure classes, decided by the SMTP phase in `crates/ibridge-mail/src/smtp.rs` (lettre's `send_raw` hides the phase, so `SmtpClient` drives `MAIL`, `RCPT`, `DATA` itself). `SendNotSent` is any failure before the message body went out, or a 4xx/5xx refusal after it: nothing was delivered. `SendUnsupported` is the server lacking `SMTPUTF8` or `8BITMIME` for a message that needs it: nothing was delivered and a retry fails the same way, so its tool error says not to retry. `SendUnconfirmed` is a dropped connection after the body: the message may have been delivered, so the tool error tells the model not to send it again until it knows. Both are tool errors, for `mail_send` and for `mail_unsubscribe`'s mailto route. `Auth` stays `Auth`. Keep new SMTP code on the same split: a failure after the body is never `SendNotSent`, and an unconfirmed send keeps its slot of the hourly send cap (a refusal releases it).
- A send that SMTP accepted is never an error, whatever becomes of its copy in Sent Messages. `mail_send` and the mailto route of `mail_unsubscribe` answer with `delivery: accepted`, `sent_copy` (`saved`, `saved_without_id`, `not_saved` or `unknown`), `message_id`, `id` and `warning`, from one function (`send_out` in `handler.rs`). `id` is only ever the IMAP handle of the saved copy. `not_saved` is a failure before the message literal was written, or a tagged `NO` or `BAD`; `unknown` is a timeout or lost connection once the literal may have gone out (`ImapPool::save_sent` in `crates/ibridge-mail/src/imap/write.rs`). The `APPEND` is never retried: a second one can save a second copy. A copy that is not `saved` logs one `warn` event, `sent copy not confirmed`, with `tool`, `account`, `sent_copy`, `step` and `kind` (`timed_out` or `CoreError::kind()`) and nothing else.
- `RateLimited` is a tool error from every source (send cap, one-click cap, guest cap, DAV, IMAP pool). The message gives the wait in minutes, rounded up, when `retry_after` is known.
- Every other failure becomes an internal error. The message has no secrets and no raw server text.
- Every failed tool call logs one `warn` event, `tool call failed`, with `tool`, `kind`, `account` and `arguments` and nothing else (`crates/ibridge-server/src/failure_log.rs`). `kind` is `CoreError::kind()` when the error went through `mapped()`, else `invalid_params`, `internal`, `tool_error` or `no_plan`. `account` is the account's database id on the hosted server (`IbridgeServer::with_log_ref`; a hash of an address can be checked against a guessed one) and a stable 12-character hash of the Apple ID on a local server (`account_ref`; local logs are the user's own), never the address, a token or an id the caller chose. `arguments` lists the names, never the values, of the arguments the caller set, and only names the tool's schema declares (a caller picks any other key). Never add values, addresses, bodies or server text to that event. A call that stops before it reaches an account (no grant, no plan) logs `tool` and `kind` alone. New early-exit sites in `call_tool` paths log through `log_failure`.
- A host that blocks outbound port 587 fails every send while sign-in and reads keep working. See "Outbound SMTP" in `docs/self-host.md`: run `ibridge admin smtp-check` on the host after every deploy, because the sign-in check alone proves nothing about SMTP. The public instance runs on Render; its runbook, including the smtp-check one-off job, is `docs/deploy-render.md`.

- `mail_move_messages` sends one `UID MOVE` for the whole set and never falls back to copy and delete. RFC 6851 lets a server fail partway through a set, so never tell the caller that a refused or unanswered bulk move changed nothing. An answer that cannot be read is `Network`, not a success.

## Mail backends

`MailApi` has two production backends: `SessionMail` in `crates/ibridge/src/mail.rs` (local) and `SessionMail` in `crates/ibridge-hosted/src/icloud.rs` (hosted). A method with a default body compiles without either, and the tool is then listed but always refuses. Implement a new method in both, with a test through each. Name a tool `<service>_<verb>` or `<service>_<verb>_<noun>`, with a plural noun when it takes or returns several (`calendar_list_events`, `mail_move_messages`).

## Secrets

Every secret is a `secrecy` type with no `Serialize` and no `Debug`. Secrets never appear in logs, errors or tool output. Never print, commit or put in a brief an Apple app-specific password, the Render API key or a Cloudflare token.

A hosted call's password is wiped after use (`Zeroizing` copies, sensitive headers). One known limit: lettre keeps the SMTP password in a plain `String` until it sends `AUTH` and does not wipe it, so that copy lives until the send finishes and its memory is freed.

The live test account lives outside the repo, in `~/.config/ibridge/test-account.env` (`IBRIDGE_TEST_APPLE_ID`, `IBRIDGE_TEST_APP_PASSWORD`). CI never reads it.

## Host allowlist

Credentials go only to these hosts: `imap.mail.me.com`, `smtp.mail.me.com`, `caldav.icloud.com`, `contacts.icloud.com`, `p*-caldav.icloud.com`, `p*-contacts.icloud.com`. A redirect to any other host drops the credentials and fails.

The one exception to "only these hosts" carries no credentials: `mail_unsubscribe` POSTs `List-Unsubscribe=One-Click` (RFC 8058) to the `https` link of a message that has `List-Unsubscribe-Post`, in local and hosted mode. It lives in `crates/ibridge-mail/src/oneclick/`. Keep every guard: `https` on port 443 only and no user info, a POST and never a GET, no account credential, cookie or `Authorization` header, no redirect followed (3xx is a failure), the host resolved once with every address checked by `is_public` (loopback, private, link-local, CGNAT, unspecified, multicast, reserved, documentation and mapped forms refused) and the connection made to that address with the certificate checked for the host name, a 10 second limit, at most 10 POSTs an hour per account (`SendLimits::max_one_click_per_hour`, counted in `SendWindow`, every attempt counts), only the status line read, and no server text in any result. Tests use `TlsFake` on loopback and swap the address policy and the resolver; the production policy is proven by `the_production_policy_refuses_loopback_and_private_hosts`. Never call a sender host for anything else, and never add a second route that fetches a link.

The hosted server also calls, with their own credentials only: when Sign in with Apple is on, `appleid.apple.com`, `identitytoolkit.googleapis.com` and `www.googleapis.com`; when billing is on, `api.stripe.com`. Add no other outbound host without updating `docs/security-model.md`.

## Fakes and the Stripe sandbox test

Tests never reach Apple, Firebase or Stripe: `identity/fakes.rs` (`FakeApple`, `FakeFirebase`) and `billing/fakes.rs` (`FakeStripe`, built from real payloads in `billing/fixtures/` at the pinned `STRIPE_API_VERSION`) run on loopback. The one exception is the ignored `stripe_sandbox_round_trip` test in `billing/stripe.rs`. It talks to the Stripe sandbox, refuses a non-test key, and reads `IBRIDGE_TEST_STRIPE_SECRET_KEY`, `IBRIDGE_TEST_STRIPE_API_VERSION`, `IBRIDGE_TEST_STRIPE_TAX`, `IBRIDGE_TEST_STRIPE_PRICE_MONTHLY` and `IBRIDGE_TEST_STRIPE_PRICE_YEARLY` from `~/.config/ibridge/stripe-sandbox.env` (outside the repo, mode 0600). Run it with `set -a; . ~/.config/ibridge/stripe-sandbox.env; set +a; cargo nextest run -p ibridge-hosted --run-ignored only -E 'test(stripe_sandbox_round_trip)'`. CI never runs it. Raise `STRIPE_API_VERSION` only after re-recording the fixtures and re-running this test.

## Prose

The product is "iBridge" in README and docs prose; lowercase `ibridge` is only for identifiers (the binary and its commands, crates, environment variables, domains and paths), in backticks. The hosted connector is `https://mcp.ibridge.fyi/mcp`, and `https://ibridge.fyi` is the product site with no server routes, static files in `site/public` published by GitHub Pages (`site/README.md`). The README mentions Reminders only in its `## Reminders` section, which states the limit. `cargo xtask check-docs` (also a test in the default nextest run) checks all of this over README.md, CONTRIBUTING.md, SECURITY.md and `docs/*.md`.

## IMAP pool

Never put an IMAP session back in the pool after a reply the parser rejected or a `Network` error: async-imap ends the stream for good, and `Session::noop()` still returns `Ok`. End every leased call with `lease.settle(result)`, run commands with `lease.run`, and never print the parse error text (it holds mail content). The `NOOP` probe of an idle session has a 2 s limit; never wait on an idle session without one. Find a mailbox by role with one `LIST` (`lease_with_role_path`), never with a listing that counts messages. See "IMAP pool" in `docs/local-development.md`.

## Temporary files in tests

Never name a temporary path by the time or the process id; nextest runs tests in parallel processes and they collide. Use `tempfile`. See "Temporary files in tests" in `docs/local-development.md`.

## Platform code

All `cfg(target_os)` code lives under a `platform/` module path.

## CI

Run tests with `cargo nextest run`, never `cargo test`: the log-capturing tests (`nothing_typed_or_suggested_reaches_the_log`) need a process each. See "Use nextest, not cargo test" in `docs/local-development.md`.

Run each of these once, on a clean tree, before pushing:

- `cargo fmt --all --check`
- `cargo clippy --workspace --all-targets --all-features -- -D warnings`
- `cargo nextest run --workspace`
- `cargo +1.98 check --workspace --all-features`
- `cargo hack check --each-feature --no-dev-deps`
- `cargo deny check`
- `cargo shear`
- `cargo xtask check-headers`

Docker tests match `test(/(^|::)integration::/)`: a crate-root `mod integration` (the name is `integration::…`, with no leading `::`) or any `…::integration::…`. A top-level test in `tests/integration.rs` has no module prefix, so it runs in the default profile; put it in `mod integration` in that file. The filter does not use `binary(integration)`, because nextest rejects a binary predicate that matches no binary and this repo has none until a Docker suite lands. The default nextest profile excludes the set. Run them with `cargo nextest run --workspace --profile integration`. CI adds `--no-tests=pass` so an empty group does not fail the build; a failing test still does.

Tests that use `#[tokio::test(start_paused = true)]` must wait for something the code does, never for a fixed number of `yield_now()` calls: `tokio::fs` runs on the blocking pool, outside the paused clock, and a loaded runner finishes it late. Never raise the yield count, retry or loosen the assertion. Reproduce with `cargo nextest run -p <crate> -E 'test(/<module>::tests/)' --stress-count 300` under CPU load. See "Tests with a paused clock" in `docs/local-development.md`.

Every `.rs` file starts with `// SPDX-License-Identifier: Apache-2.0`. Sign off commits with `git commit -s` and leave GPG signing on. See `docs/local-development.md` for the toolchain and the tool install.
