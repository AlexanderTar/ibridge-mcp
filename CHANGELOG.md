# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [1.3.0] - 2026-12-30

### Added

- `mail_move_messages` moves up to 200 messages of one mailbox in one step, to a mailbox or a role, with one IMAP command instead of one call per message. Messages that are already gone are skipped. It never copies and deletes, so a refused move cannot delete or duplicate a message; if a call fails, some messages may already have moved, and repeating the same call is safe. Contributed by Jean-Marc Eskdale.
- `mail_send` and the mailto route of `mail_unsubscribe` say what happened to an accepted message. `delivery` is `accepted`: iCloud's mail server took it, which is not proof that it reached the recipient's inbox. `sent_copy` says what became of the copy in Sent Messages: `saved`, `saved_without_id` (the server gave no id for it), `not_saved`, or `unknown` (the server went quiet or away once the message could have reached it). `message_id` is the `Message-ID` header of the message that was sent. `id` and `warning` keep their meaning, and `warning` now names the case and says not to send the message again. A `one_click` or `link_only` unsubscribe has null in the new fields.
- A Sent copy that is not confirmed logs one `warn` event, `sent copy not confirmed`, with the tool, the account reference, the outcome, the step that fell short (`mailbox_lookup`, `connection` or `append`) and the kind of failure. Nothing from the message is on it.

### Changed

- `mail_search` reads only the headers of the messages on a page, not the whole messages with their attachments. In the contributor's test, a search that returned 100 messages went from about 18 seconds to about 8.5. Contributed by Jean-Marc Eskdale.
- Saving the Sent copy of a sent message, saving a draft and moving a message to a role such as Trash now find that mailbox from the list of mailbox names alone. They used to count the messages in every mailbox first, one request each, and inside the 8 seconds a Sent copy has. `mail_list_mailboxes` still returns the counts.
- An idle iCloud mail connection is now given 2 seconds to answer its check before it is reused. A connection that had died without closing could leave the check waiting until the whole call ran out of time, including the 8 seconds for saving the Sent copy, although a fresh sign-in would have worked. It is now dropped and the server signs in again. This covers every mail tool.
- ibridge.fyi answers `/favicon.ico` with the iBridge icon instead of a 404.
- With `IBRIDGE_HOME_URL` set, the hosted server's `/` and `/terms` name the matching page on that site as their canonical address, and `/privacy` is marked `noindex`, so search engines do not list the same pages twice. Unset, the pages are unchanged.
- ibridge.fyi says it is an iCloud MCP server in its title and heading, lists the facts (tools, protocols, sign-in, read-only mode, install) and answers more questions in its FAQ, which the README repeats.

### Removed

- The Muse connector verification route, `/.well-known/muse-challenge/<token>`, and the `IBRIDGE_MUSE_CHALLENGE` setting. The path now answers 404 like any other unknown path, and the server no longer reads or checks that variable.

## [1.2.0] - 2026-12-05

### Added

- The server answers `completion/complete` for prompt arguments: contact names for `sender` and `name`, calendar names for `calendar`, and mailbox paths for `mailbox`, from your own account only. Names that start with what you typed come back, ignoring case, at most 100. An unknown prompt or argument, a prompt that is not listed, a service that is off, and an error from iCloud all give no suggestions. What was read is kept in memory and used again for at most 60 seconds, and neither what you type nor what is suggested is logged. On the hosted server a completion needs an active plan, counts against the account's four calls at once, and shares the budget of 60 a minute with tool calls.
- Three prompts take a new optional argument: `mailbox` on `summarize_recent_mail`, and `calendar` on `review_upcoming_week` and `schedule_event_with_guests`. Without it, their messages are unchanged.
- `initialize` reports the iBridge icon in `serverInfo.icons`. A local server points to `https://ibridge.fyi/favicon.svg` and `https://ibridge.fyi/icon-512.png`, which your client may fetch (the server never does). A hosted server keeps pointing to the icons at its own public URL, as before.
- The server offers six MCP prompts through `prompts/list` and `prompts/get`: `summarize_recent_mail`, `reply_to_message`, `review_upcoming_week`, `schedule_event_with_guests`, `look_up_contact`, and `update_contact`. Each returns one user message that names the tools to use and carries your arguments. A prompt is listed only when every tool it names is, so read-only mode hides the ones that send, create, or edit. Local and hosted servers both serve them.
- The README and ibridge.fyi list eight example prompts covering mail, calendar, and contacts.
- The hosted server can send a browser that opens `/mcp` to a home page instead of showing the `401` JSON. Set `IBRIDGE_HOME_URL` to an https origin to turn it on. Only a `GET` that asks for `text/html`, does not ask for `text/event-stream`, and carries no `Authorization` header gets the `302`. MCP clients, and a server with the variable unset, are unchanged.
- The hosted server can serve the Muse connector verification file. Set `IBRIDGE_MUSE_CHALLENGE` to the token Muse gives (16 to 128 lowercase hex characters), and `/.well-known/muse-challenge/<token>` answers `muse-challenge=<token>` as plain text, with no sign-in. Any other token, or none set, answers 404. Unset it after verifying.

### Changed

- Every tool now states all four hints: read-only, destructive, idempotent, and open-world. `mail_create_draft`, `contacts_create`, `reminders_create`, and `mail_save_attachment` (which never overwrites a file) are no longer marked destructive, because they only add something. A client that asks before destructive tools may stop asking for these four. `calendar_create_event` stays destructive, because it can email invitations. Titles are unchanged.
- The privacy policy and terms on ibridge.fyi name Endurance Intelligence Ltd (company number 16803435, registered in England and Wales) as the operator. The privacy policy names it as the data controller, with privacy@ibridge.fyi as the contact. The terms name it as the provider, with support@ibridge.fyi for questions and refunds. Both are effective 4 December 2026. Every site footer now shows the company's registered name, number and registered office. The privacy policy gains a "Where your data is stored" section: data is hosted by Render in the US, and the transfer from the UK rests on the UK–US data bridge (Render, Google and Stripe are certified under the UK Extension to the EU–US Data Privacy Framework), with the UK Addendum in Render’s data processing agreement. A "Requests from public authorities" section says data is disclosed only where the law requires it, after checking the request is lawful, challenging or refusing one that is unlawful or too broad, disclosing the minimum, keeping a record, and telling the user where the law allows.

- New typeface: ibridge.fyi and the hosted server's pages are set in Outfit (SIL Open Font License 1.1), served from their own origin as one WOFF2 file. The pages' Content-Security-Policy now includes `font-src 'self'`. Apple's "Sign in with Apple" button keeps the system font.
- The logo's wordmark is Outfit SemiBold. The outlined logo files and their generator are in `site/design/logo/`, and the social card, README covers and a new GitHub social preview are drawn with them, using no installed font.

## [1.1.1] - 2026-12-03

### Added

- `ibridge admin smtp-check` checks that the host can reach iCloud SMTP, with no account and no database: it connects to `smtp.mail.me.com:587`, upgrades with STARTTLS (certificate verified), says `EHLO` and quits, never sending `AUTH`. It prints `ok` or exits non-zero naming the step that failed (`connect_refused`, `timed_out`, `connect_failed`, `greeting`, `starttls_unsupported`, `starttls`, `tls`). Run it on the host after every deploy; see "Outbound SMTP" in `docs/self-host.md`.
- Every failed tool call now logs one `warn` event, `tool call failed`, with the tool name and the kind of failure (for example `send_unconfirmed`, `rate_limited`, `refused`, `invalid_params`, `no_plan`), a stable short reference to the account (the account's database id on the hosted server, a hash of the Apple ID on a local one; never the address) and the names of the arguments the caller set (never their values). It carries no address, password, body or server text. Failures that stop a call before it reaches a tool (no grant, no free slot, no plan) are logged too.
- On the hosted server, `mail_get_attachment` returns a one-time download link with the first page of a file over 1 MiB: `download_url` and `download_expires_in_seconds` in the structured content, and the link in the summary text. A GET on it sends the whole file in one request, so a client with a shell no longer needs about 1,300 calls for a 20 MB file. The link works once and for five minutes. Opening it needs no token: the server seals one extra copy of your password under a random link secret, bound to your account, the grant, the message, the part and the expiry, and stores only its hash and ciphertext (a new `download_links` table, schema version 5). It is deleted when it opens, expires, or its grant is revoked. A reused, expired, tampered or revoked link gets an empty 404. The route has the hosted limits (30 requests a minute per client address, four downloads at once, the 60-second response-header timeout), always sends the file as `application/octet-stream` with `Cache-Control: no-store`, `Referrer-Policy: no-referrer` and a safe file name, and never logs the link. A local server offers no link. The URL is a bearer credential for that one file and lands in the client's transcript; see "Download links" in `docs/security-model.md` for the residual risk.

### Fixed

- A send no longer waits on a stalled save to Sent Messages. The copy is now cut off after 8 seconds, so a delivered message cannot turn into a failure at the client's 60-second timeout (SMTP can take up to 48 seconds), which would invite a second send. The send still succeeds, with no `id` and a `warning` that the copy may not have been saved and the message should not be sent again; the connection that stalled is dropped, not reused. This covers `mail_send` and the mailto route of `mail_unsubscribe`.
- `mail_search` and `mail_move` no longer fail with a bare internal error when a mailbox name is not exact. iCloud's folders are `Sent Messages`, `Deleted Messages` and so on, and a caller who wrote `Sent` or `Trash` got `-32603`. A name now resolves to the one mailbox that differs only by case, or to the mailbox a common nickname stands for (Sent, Sent Items, Sent Mail, Trash, Bin, Deleted, Junk, Spam, Drafts, Archive, Inbox, Notes). A name that matches nothing is a tool error that lists the account's real mailbox paths and says a `role` can be used instead. Role names are case-insensitive (`SENT` works). An exact path costs no extra mailbox listing.
- A refusal from iCloud on any mail call (a tagged `NO` or `BAD`) is now a tool error saying iCloud refused the request, and a lost connection is a tool error saying iBridge lost the connection and to try again shortly. Both were a bare internal error. Neither repeats the server's text, which can hold mail data. Internal error is left for failures nobody can act on.
- `mail_search` `since` and `before` accept an RFC 3339 timestamp such as `2026-11-01T00:00:00Z` as well as `YYYY-MM-DD`. The date as written is used, so a clock time or an offset never moves it to another day.
- A failed send is now a readable tool error instead of a bare internal error. A failure before the message body went out (connect, greeting, STARTTLS, `EHLO`, a refused sender or recipient) says the message was not sent and is safe to try again; a refused password is still the sign-in error that says to run `ibridge login`; a server that cannot take the message as written (it lacks SMTPUTF8 or 8BITMIME) says it was not sent and that retrying will not help; a connection that drops after the body says delivery is unconfirmed and not to send it again until it is known not to have arrived (a copy reaches Sent Messages only after a confirmed send). The deadline ends when the server answers to the message body: a server that accepts the message and then stalls on `QUIT` is still a confirmed send, with its copy saved to Sent Messages (the goodbye gets 3 seconds, and its failure changes nothing). This covers `mail_send` and the mailto route of `mail_unsubscribe`. The SMTP connect timeout is now 20 seconds (was 60), so the error reaches the client before it gives up. The public instance's sends had failed for this reason with no explanation.
- A send no longer hangs when the SMTP server accepts the connection and then goes quiet. The whole exchange now has a 45 second deadline (the connect timeout only covered the TCP connect). A stall before the message body went out is the not-sent error, safe to try again; a stall after the body went out is the unconfirmed error, which keeps its slot of the hourly send cap. This covers `mail_send` and the mailto route of `mail_unsubscribe`.
- `calendar_create_event`, `reminders_create` and `contacts_create` now return the new item's `etag`. They returned `null`, so a model could not update or delete what it had just created without listing everything. When iCloud's reply to the write has no `ETag` header, iBridge reads it back with a `GET` on the new item first. If that read-back fails too, the item exists, so the call still succeeds with the new `id` and `etag: null`, and the summary says to list the item for an etag instead of creating it again; a retry would have duplicated it.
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

[Unreleased]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.3.0...HEAD
[1.3.0]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.1.1...v1.2.0
[1.1.1]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.1.0...v1.1.1
[1.1.0]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/AlexanderTar/ibridge-mcp/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/AlexanderTar/ibridge-mcp/releases/tag/v1.0.0
