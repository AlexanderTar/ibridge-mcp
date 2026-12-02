# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `ibridge admin smtp-check` checks that the host can reach iCloud SMTP, with no account and no database: it connects to `smtp.mail.me.com:587`, upgrades with STARTTLS (certificate verified), says `EHLO` and quits, never sending `AUTH`. It prints `ok` or exits non-zero naming the step that failed (`connect_refused`, `timed_out`, `connect_failed`, `greeting`, `starttls_unsupported`, `starttls`, `tls`). Run it on the host after every deploy; see "Outbound SMTP" in `docs/self-host.md`.
- Every failed tool call now logs one `warn` event, `tool call failed`, with the tool name and the kind of failure (for example `send_unconfirmed`, `rate_limited`, `invalid_params`, `no_plan`). It carries no address, password, body or server text. Failures that stop a call before it reaches a tool (no grant, no free slot, no plan) are logged too.
- On the hosted server, `mail_get_attachment` returns a one-time download link with the first page of a file over 1 MiB: `download_url` and `download_expires_in_seconds` in the structured content, and the link in the summary text. A GET on it sends the whole file in one request, so a client with a shell no longer needs about 1,300 calls for a 20 MB file. The link works once and for five minutes. Opening it needs no token: the server seals one extra copy of your password under a random link secret, bound to your account, the grant, the message, the part and the expiry, and stores only its hash and ciphertext (a new `download_links` table, schema version 5). It is deleted when it opens, expires, or its grant is revoked. A reused, expired, tampered or revoked link gets an empty 404. The route has the hosted limits (30 requests a minute per client address, four downloads at once, the 60-second response-header timeout), always sends the file as `application/octet-stream` with `Cache-Control: no-store`, `Referrer-Policy: no-referrer` and a safe file name, and never logs the link. A local server offers no link. The URL is a bearer credential for that one file and lands in the client's transcript; see "Download links" in `docs/security-model.md` for the residual risk.

### Fixed

- A failed send is now a readable tool error instead of a bare internal error. A failure before the message body went out (connect, greeting, STARTTLS, `EHLO`, a refused sender or recipient) says the message was not sent and is safe to try again; a refused password is still the sign-in error that says to run `ibridge login`; a server that cannot take the message as written (it lacks SMTPUTF8 or 8BITMIME) says it was not sent and that retrying will not help; a connection that drops after the body says delivery is unconfirmed and not to send it again until it is known not to have arrived (a copy reaches Sent Messages only after a confirmed send). This covers `mail_send` and the mailto route of `mail_unsubscribe`. The SMTP connect timeout is now 20 seconds (was 60), so the error reaches the client before it gives up. The public instance's sends had failed for this reason with no explanation.
- A send no longer hangs when the SMTP server accepts the connection and then goes quiet. The whole exchange now has a 45 second deadline (the connect timeout only covered the TCP connect). A stall before the message body went out is the not-sent error, safe to try again; a stall after the body went out is the unconfirmed error, which keeps its slot of the hourly send cap. This covers `mail_send` and the mailto route of `mail_unsubscribe`.
- `calendar_create_event`, `reminders_create` and `contacts_create` now return the new item's `etag`. They returned `null`, so a model could not update or delete what it had just created without listing everything. When iCloud's reply to the write has no `ETag` header, iBridge reads it back with a `GET` on the new item first.
- Rate limits are tool errors, not internal errors, for every tool: the send cap, the one-click unsubscribe cap, the guest-write cap, iCloud's own throttling and the IMAP pool. The message gives the wait in minutes when it is known.
- Mail no longer fails for an account after one search runs into a message the IMAP reader cannot parse. The connection that hit it was kept in the pool although its stream had ended, so every later mail call failed at once with an internal error until the server restarted. The pool now drops such a connection, and a network failure drops it too. It also checks an idle connection with a `NOOP` it reads to the end, because the library's own `noop()` passes on a dead stream. The search that ran into the bad message still skips it, counted in `warnings`.
- `mail_search` no longer drops every hit after a message whose header the IMAP reader cannot parse. iCloud writes a `Message-ID` that holds raw double quotes into the ENVELOPE, and the parser stopped there. The search no longer asks for the ENVELOPE; the sender and subject come from the message's own headers. If a line of the date and flags reply is still unparsed, the search lists the hits read before it with an empty sender and subject (and counts a warning) instead of returning none.
- `calendar_list_events` and `reminders_list` no longer skip an item whose file name holds a colon or a percent escape: the name was decoded twice and then refused. A reminder list's own row is no longer counted as a skipped reminder. `warnings` still counts what was left out, and a new `skipped` list (up to 20) names each file and says why: no data, unreadable, unreadable name or incomplete recurrence.
- `mail_get_attachment` reads a binary attachment of any size in pages. It used to refuse a binary part over 64 KiB. Each call returns up to 16,384 decoded bytes as `bytes_base64`; while `next_offset` is set, call again with `offset` set to it (a byte offset for binary parts), then decode each page and join them in order. `size` is the whole file's size. A page asks the mail server for only the bytes it needs (an IMAP partial fetch of the encoded part) instead of the whole message, so a page costs the same however far into the file it is. iBridge stores no mail between calls. A page carries its data once, as base64 text in the result (`form: "auto"`, the default), or only in `structuredContent.bytes_base64` (`form: "bytes"`), and a result stays under 25,000 characters, below Claude Code's default 25,000-token cap on a tool result. A 20 MB file takes 1,280 pages, about 21 minutes at the 60 calls a minute limit; use `mail_save_attachment` (local stdio) to write a large file to disk in one call. `mail_save_attachment` is unchanged.
- `mail_get_attachment` returns a PNG, JPEG, GIF or WebP attachment of at most 1 MiB (1,048,576 bytes) as one MCP image block, and a PDF of at most 1 MiB as one embedded resource block (`application/pdf`, with a `ibridge://attachment/<message id>/<part>` uri), when `offset` is 0 and `form` is not `bytes`. The structured content then holds only the file's metadata (`name`, `content_type`, `size`), with no bytes. A larger file, any other type, a call with an offset and `form: "bytes"` all return pages as above. The new `form` parameter is `auto` (the default) or `bytes`; scripts that read `structuredContent.bytes_base64` pass `form: "bytes"`, which returns every file, whatever its type or size, as pages with the bytes only in that field.
- `calendar_list_events` given a reminders list (a calendar that holds only reminders) now says it is a reminders list and to use `reminders_list`. It used to answer "not found".
- The mail connection pool no longer takes mail text for a server refusal. A reply the parser rejected, whose text held the word `THROTTLED`, was reported as a rate limit; now only the server's own `NO` or `BAD` counts. A dead connection while listing mailbox counts now fails the listing (and drops the connection) instead of showing every folder as empty.

## [1.1.0] - 2026-11-30

### Added

- `mail_get_message` reports whether a message offers unsubscribe (`List-Unsubscribe`, RFC 2369) and by which methods: `one_click`, `mailto` or `link`.
- `mail_unsubscribe` unsubscribes from a sender by email. It takes a message id (and an optional method, below): the address, subject and body come from the message's own `mailto:` entry, and only `subject` and `body` are read from it. The email goes out through the normal send path, so the send limits apply and a copy is saved in Sent Messages. A message that offers only a web link returns the link and sends nothing. Read-only mode hides the tool.
- `mail_unsubscribe` uses RFC 8058 one-click when a message has `List-Unsubscribe-Post: List-Unsubscribe=One-Click` and an `https` link, in local and hosted mode. The server POSTs `List-Unsubscribe=One-Click` to that link, preferring it over the mailto, with no account credentials, cookies or redirects. It refuses links that are not `https` on port 443, and hosts that resolve to a loopback, private, link-local or other non-public address, and it connects to the address it checked. A failure names its class (blocked address, unreachable, certificate, timeout, redirect, refused, bad reply) and says whether a mailto exists, but sends nothing. Nothing the sender's server answers reaches the model.
- `mail_unsubscribe` takes an optional `method`, `one_click` or `mailto`. After a failed one-click, `method: "mailto"` sends the message's own unsubscribe email; it never takes an address or link from the caller. A method the message does not offer is a tool error and sends nothing. Omitted, the choice is unchanged: one-click first.
- One-click unsubscribe POSTs are capped at 10 an hour per account (`SendLimits::max_one_click_per_hour`), counted apart from sends. A call past the cap fails without making any request, as a tool error that gives the wait. See `docs/security-model.md` for the residual risk.
- `calendar_create_event` and `calendar_update_event` take `attendees`, a list of guest email addresses. iCloud emails the guests: an invitation for each added guest, an update when the event changes and a cancellation for each removed guest or when the event is deleted. The organizer is the account's preferred calendar address, read from the principal's `calendar-user-address-set`, which is not always the Apple ID. On update the list replaces the guests of the whole series: guests who stay keep their reply, an empty list removes every guest, and an event someone else organizes or a single occurrence is refused. A guest must be one plain address, never your own, at most 50 an event, and at most 20 guest-adding writes an hour per account (`GuestLimits`, local and hosted); a call past a cap fails without making any request: a list over 50 is bad input, and a write past the hourly cap is a tool error that gives the wait, like the send cap. `calendar_get_event` and `calendar_list_events` return plain addresses for guests iCloud stores as `EMAIL=` with a principal path. See `docs/security-model.md` for the residual risk.

## [1.0.1] - 2026-11-19

### Added

- `server.json` lists the iBridge icons (`icons`), and `cargo xtask registry check` verifies them.

## [1.0.0] - 2026-11-18

First release. iBridge is distributed as source: build it with Rust, or use the hosted connector.

### Added

- Mail tools over IMAP and SMTP: list mailboxes, search, read messages and attachments, create drafts, send, move and set flags.
- Calendar tools over CalDAV: list calendars, search and read events, create, update and delete them. Reminder tools read and change old-style reminder lists only.
- Contacts tools over CardDAV: search and read contacts, create, update and delete them.
- Local use: `ibridge serve --stdio` for Claude Code and other MCP clients, `ibridge login` to keep an app-specific password in the system keychain, `ibridge doctor`, and a loopback daemon (`ibridge daemon install`) with a bearer token.
- Read-only mode (`--read-only`), which hides and rejects every tool that changes anything.
- `cargo xtask mcpb` builds a Claude Desktop extension from your own build.
- Hosted server (`ibridge serve --hosted`) with OAuth 2.1, Sign in with Apple, paid plans through Stripe, sealed credential storage, daily database backups and operator commands. The public instance is at `https://mcp.ibridge.fyi/mcp`.
- A `Dockerfile` for self-hosting, and guides for Fly.io and Railway.

### Security

- Credentials are sent only to Apple's iCloud hosts; a redirect to any other host drops them and fails.
- Your Apple ID password is never used, only an app-specific password.
- Secrets are never logged and are wiped after use. The hosted server stores each password sealed with a key derived from the token that unlocks it, so nothing in its settings or storage can decrypt it.
- Mail, event, reminder and contact text reaches the client as plain JSON fields. Hidden Unicode (tag characters, bidirectional controls, zero-width characters) is stripped from it, and HTML mail loses text hidden with `display:none`, `visibility:hidden`, `font-size:0`, `opacity:0`, a zero height with `overflow:hidden` or the `hidden` attribute (CSS comments and character references in the style are resolved first), plus `<script>`, `<style>`, `<head>` and comments, before it becomes text. Each read tool's description says where its text comes from.

[Unreleased]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.1.0...HEAD
[1.1.0]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/AlexanderTar/ibridge-mcp/releases/tag/v1.0.0
