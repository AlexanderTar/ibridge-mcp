# Security model of the hosted server

This page describes what the hosted iBridge server (`ibridge serve --hosted`) protects, how, and where the protection ends. The local modes (`serve --stdio`, the loopback daemon) keep the password in your OS keychain and are not covered here. To report a vulnerability, see [SECURITY.md](../SECURITY.md).

## What is stored

The server needs your iCloud app-specific password to log in to iCloud for you. It keeps it only sealed:

- The database (`ibridge.db`) holds your iCloud address, one row per connected app or API key, and for each one a ciphertext of your password, a nonce, and a lookup hash of the token.
- It never stores a token. It stores a one-way lookup hash, so it can find the right row when a token arrives.
- There is no master key and no key file. Nothing in the server's settings or storage can decrypt a stored password.
- A download link adds a short-lived row with its own sealed copy of the password (see [Download links](#download-links)).

When Sign in with Apple is on (see [Identity and billing](#identity-and-billing)), the database also holds one row per user: the Firebase user id, Apple's user id, the Apple email (a private relay address is fine), a link to the one iCloud account the user connected, and, with billing on, the Stripe customer and subscription ids, the subscription status and its period end, and a complimentary flag. It never holds Apple's or Firebase's tokens or any card detail.

## Sealing

When you sign in, the server checks the password with iCloud, then seals one copy per token it issues:

1. The token (an access token `iba_…`, a refresh token `ibf_…`, or an API key `ibr_…`) is the secret input.
2. Two independent keys come out of it with HKDF-SHA-256 (`ibridge-seal-v1` for encryption, `ibridge-lookup-v1` for the lookup hash). The lookup hash is not the encryption key.
3. The password is encrypted with AES-256-GCM under a random 96-bit nonce. The associated data is the iCloud address and the grant it belongs to, so a ciphertext cannot be moved to another account or grant.
4. Each connected app or key has its own sealed copy. Revoking one removes only its copy.
5. A refresh re-seals the password under the new access and refresh tokens and deletes the old access copy, so the previous access token stops working at once. The refresh token it used keeps a sealed copy for two minutes, and a repeat refresh inside that window leaves the access token the first one issued in place. That is deliberate: two concurrent refreshes from one client must not invalidate each other's access token. That token expires an hour after it was issued. Spent sign-in codes and spent refresh tokens leave an empty marker for 90 days, so reusing one revokes the grant, and then the marker is deleted.

On each `/mcp` request the server derives the key from the bearer token the request carries, opens that copy, logs in to iCloud, and wipes its working copy of the password.

A copy of the database, the backups and every server setting is not enough to read a password: no key is ever stored. Each exists only in the token that the client holds or, for up to five minutes, in the secret of a [download link](#download-links).

## Limits of sealing

Sealing protects data at rest. It does not stop the running server from seeing the password:

- **The server sees the password at two moments**: when you type it on the sign-in page, and while a request runs. Anyone who controls the running process at those moments, such as an operator or an attacker who changes the code it runs, can capture it. The code is open source and a deployment names the exact commit it runs, which makes a change visible but does not prevent one.
- **Memory.** Working copies of the password are wiped after use, but the mail client library (lettre) keeps the SMTP password in a plain `String` until it sends `AUTH`, and that copy is not wiped. It lives until the send finishes and its memory is freed. A memory dump taken during a call could contain it.
- **Runs as nonroot on Render.** The public instance runs on Render as the image's unprivileged `nonroot` user (uid 65532), with no root override: its data disk is group-writable, so the server does not need root. A flaw in the server would have no more rights inside its container than that user.
- **Idle mail sessions.** Logged-in mail connections are kept for up to five minutes after a request to save logging in again. The password is not kept with them.
- **Mail, event and contact text** passes through the server in clear text while a request runs. Sealing covers only the password.
- **Tokens are bearer secrets.** Whoever holds a valid token can use the account until it expires or is revoked: access tokens last one hour, refresh tokens 90 days of non-use, API keys until revoked. Sign-in codes last 60 seconds.
- **The only complete revocation is at Apple.** Revoking the app-specific password at account.apple.com makes it useless everywhere, whatever anyone holds. Deleting an account on the server removes its sealed copies but cannot revoke the password for you. Backups keep deleted data for up to seven days, sealed.
- **Single point of trust in TLS.** The public URL is served by the hosting platform's TLS. The platform and anyone who controls the domain can read traffic. Self-hosting on your own domain moves that trust to you.
- **Rate limiting depends on client addresses.** Sign-in attempts are limited by client address. Behind a platform proxy the operator must set `IBRIDGE_BEHIND_PROXY=true`, so the server reads the forwarded address. Without it, every visitor shares the proxy's budget. With it on and no proxy in front, a client could choose its own address, so it is off by default (see [self-host.md](self-host.md#behind-a-proxy)).

## Identity and billing

Both are optional and off by default. A self-hosted or local server is never gated and needs none of these settings. Partial groups stop the server at startup (see [self-host.md](self-host.md#identity-and-billing-optional)).

- **Sign in with Apple** goes through Firebase. The server redirects the browser to Apple, receives Apple's form post at `/signin/apple/callback`, exchanges the code, and has Firebase turn the Apple identity into a Firebase ID token. It accepts that token only when it is RS256, signed by a key in Google's published set, has audience `ibridge-fyi` (the Firebase project id), the matching Firebase issuer, and is neither expired nor issued in the future. The Apple `client_secret` is an ES256 JWT signed with the Apple key, made per request. Neither the key nor any token is logged or stored.
- **The callback is bound to the browser that started it.** Apple posts it cross-site, so the binder cookie `__Host-ibridge_siwa` is `SameSite=None`. A callback with no cookie, the wrong cookie, a replayed or expired state (10 minutes) is refused. Pending sign-ins and pending authorize requests are capped in number, and `/signin/apple` is rate limited by client address.
- **Delete account** needs a fresh Apple sign-in. The asker's user id travels in the pending sign-in's return target, because the cross-site callback carries no session cookie; the Apple account that signs in must be that user's. The server then cancels every live Stripe subscription on the user's customer at once (and stops the deletion if one that gives access cannot be cancelled), removes the user's rows and sealed copies, ends the user's sessions, revokes the Apple authorization and deletes the Firebase user. Apple and Firebase come last: a failure there is reported, not retried.
- **Stripe** holds the card and the tax. The server never sees a card number. It sends the customer to Stripe-hosted Checkout and the customer portal, and learns the result from `POST /billing/webhook`. The webhook accepts a request only with a valid `Stripe-Signature` (HMAC-SHA-256 over the raw body with `IBRIDGE_STRIPE_WEBHOOK_SECRET`) whose timestamp is within five minutes, ignores an event id it has seen, and takes the subscription's status and period end from a fresh API read, not from the event body. `/billing/return` accepts only a Checkout Session that belongs to the signed-in user. Every Stripe request pins `Stripe-Version`.
- **The access gate** is on `tools/call` and `completion/complete` only. Without an active plan (or the complimentary flag) a call returns an MCP tool error that links to `/account`; `tools/list`, `prompts/list`, `prompts/get`, and sign-in still work. Prompts are static text and read nothing from the account. Without a plan, `completion/complete` reads nothing and returns no suggestions. `past_due` keeps access. When billing is on, a grant that belongs to no user is denied.
- **Allowlist and billing do not mix for users with no linked address.** A signed-in user who has not connected an iCloud address yet is told the service is private and is not offered a plan, because nobody should pay before the server knows they may join. Comp such a user by uid with `ibridge admin comp`.

## Download links

For a large attachment, the hosted server can hand out a one-time link that sends the whole file in one request, so a client with a shell does not need about 1,300 calls for a 20 MB file. `mail_get_attachment` returns it as `download_url` with the first page of any file over 1 MiB (the most a client shows whole), together with `download_expires_in_seconds`. A local server and a smaller file get none.

**Why it needs its own secret.** A plain request to the link has no bearer token, and every stored password opens only with the token that sealed it. So the server mints a random 256-bit secret for the link (`ibd_` and 43 characters), seals one more copy of the password under it with the same scheme as [Sealing](#sealing) (HKDF-SHA-256 for the key and the lookup hash, AES-256-GCM, a random nonce), and puts the secret in the URL only.

**What is stored**, in the `download_links` table: the lookup hash of the secret, the nonce and ciphertext, the grant id, the message id and part the link is for, and its expiry. The associated data is the iCloud address, the grant, the message id, the part and the expiry, so a row edited to name another message, part or expiry, or moved to another account, does not open. The database holds no plaintext password, no raw secret and no mail content. A database copy or a backup also holds links that were live when it was taken, which are sealed and expire after five minutes.

**Life of a link.**

- It lasts five minutes.
- It opens once: the row is deleted in the same transaction that reads it, whether the link then opens, has expired, or the fetch from iCloud fails. A failed download needs a new call to `mail_get_attachment`.
- Expired rows are deleted when any link is minted or opened and by the account cache's timer, so a quiet server does not keep them.
- Revoking a grant or deleting an account deletes its links. A link of a suspended account is refused.
- A request that matches no row takes no write lock and spends nothing, so guessing does not spend a real link.

**The route.** `GET /download/{secret}` is the only method that opens a link. `HEAD` and every other method get 405 before the link is looked at, so a scanner that probes with `HEAD` spends nothing. An unknown, used, expired, tampered or revoked link all get the same empty 404, with the same headers, so a caller learns nothing about which it was. The route sits behind the hosted limits:

- One body limit and the 60-second timeout to response headers that every route has. The server fetches the whole message from iCloud and then sends the part, so the 60 seconds bound the fetch. A fetch that does not finish in time gets a 504, and the link is spent.
- At most 30 requests a minute per client address (a 429, answered before the link is opened). The address is read as for sign-in: from `X-Forwarded-For` only when `IBRIDGE_BEHIND_PROXY` is on.
- At most four downloads at once on the whole server (a 503, answered before the link is opened), because each holds the message and the decoded part in memory.

A download answers with `Content-Disposition: attachment` and a file name that cannot name a path or break the header (control characters, `/`, `\` and invisible or bidirectional characters are removed or replaced, and the plain `filename` is ASCII), `Content-Type: application/octet-stream` whatever type the sender declared (the route shares its origin with the sign-in pages, so a declared `text/html` or `image/svg+xml` never reaches the browser), `X-Content-Type-Options: nosniff`, a sandboxing `Content-Security-Policy`, `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, and no cookie. The request log records the method and the path with the secret scrubbed (any `ibd_` value is replaced like a token), never the headers. No log line holds the secret, the password or the file. The password is wiped after the call, like any other, and the server contacts no new host: only iCloud's mail host, as for any attachment read.

**Threat: the URL is a bearer credential for one file.** Whoever holds the URL while it is live can download that one file once. The URL is in the tool result, so it lands in the client's transcript, in any log the client keeps, and in whatever model context the client sends it to. Limits that hold it: five minutes, one use, one file, and a read of that file the grant could already make by paging. A read-only grant gets links too, because they read what its pages read. The link opens no other message, part or tool.

**Residual risk.**

- The hosting platform's own request logs (Render, and any proxy or CDN in front of it) record the full `/download/{secret}` path, outside the server's scrubber. An unused link sits there, usable by anyone who can read those logs, until it is used or expires.
- A link in a transcript is usable by whoever reads that transcript first, until it is used or expires. A client that shares or syncs transcripts, or a link scanner or preview bot that sends `GET` before the caller, can use it or spend it. Using it spends it; a caller who finds it spent asks again.
- For five minutes a stolen copy of the database together with a leaked URL is enough to open that password. Either alone is not: the database holds no raw secret, and the URL holds no password. Without a link, sealing needs a token the client holds; with one, it also opens for the link's holder, for those five minutes.
- A password that Apple has revoked fails the download as a bad gateway. That failure is not counted toward revoking the grant, as a failed `/mcp` call is.
- The server holds the whole message and the decoded part in memory for a download. The cap of four at once bounds it, and iCloud's message size limit bounds one.
- The per-address rate limit shares the limits of the sign-in pages: clients behind one address share a budget.
- An operator or an attacker who controls the running server can read the password as always (see [Limits of sealing](#limits-of-sealing)); links do not change that.

## Completions

A client can ask for suggestions while someone fills in a prompt argument (`completion/complete`). This reads contact names, calendar names, or mailbox names of the signed-in account from iCloud, with the password the request carries, and only for a prompt that grant is offered.

- What was typed stays on the server: it matches the names itself and sends no typed text to iCloud.
- The names read (for contacts, up to 5,000 that match what was typed) are kept in the server's memory and used again for at most 60 seconds, so that typing does not read iCloud on every key. An older list is not used: it stays in memory until the next completion discards it, or the server drops the account's idle sessions. The names are never written to disk. Like idle mail sessions, they serve every grant of the account with the same scope, so a grant whose password was just revoked at Apple can still get them for up to that minute.
- Neither the typed text nor a suggestion is logged. A read that fails logs the prompt, the argument, the kind of failure, and the account's database id, and is not tried again for 60 seconds.
- A completion takes one of the account's four calls at once, and a refused login counts toward revoking the grant, as for a tool call. On the hosted server it also spends the account's budget of 60 a minute, which it shares with tool calls, whether or not it reads iCloud; past the budget the request gets a `429`.
- An error from iCloud returns no suggestions and no server text.

## Threat model

| Threat | What happens |
|---|---|
| Database or backup stolen | Ciphertexts and lookup hashes only. No password can be recovered without a token. |
| Logs read | One JSON line per request with the method, the path with any token removed, and the result. No bodies, headers, passwords, tokens or mail. Dependencies are held to `warn` so a tool result is never logged. |
| Token stolen from a client | Attacker can read and act on that account until the token is revoked on the `/account` page. Other tokens of the account are unaffected. Revoke the app-specific password at Apple to be certain. |
| Wrong host receives credentials | Credentials go only to the iCloud hosts allowed in `AGENTS.md`. A redirect to any other host drops the credentials and fails. |
| Malicious mail, event or contact text | Reaches Claude as plain JSON fields with hidden Unicode and hidden HTML (CSS-hidden elements, scripts, style sheets, comments) removed. Text hidden by a style sheet rule, by its colour or by its position is not detected. A model can still be tricked by visible text, so use a read-only connection (an API key or a connection created with read-only scope) where you do not need to send mail. |
| Hostile unsubscribe header | `List-Unsubscribe` is written by the sender, so `mail_unsubscribe` takes a message id and an optional `method` (`one_click` or `mailto`), and nothing else. The method only picks among the routes the header offers: the address, subject and body come from the header, and a method the header does not offer is an error that sends nothing. A mailto with more than one recipient, a control character (CR and LF included) or an oversized value is dropped whole, and only its `subject` and `body` fields are read: `cc`, `bcc` and `to` fields are ignored. The email goes through the normal send path, so the send limits apply. The tool is hidden in read-only mode. |
| Unsubscribe link aimed at an internal host (SSRF) | A sender can put any `https` link in `List-Unsubscribe`. The server POSTs to it only when the message also has `List-Unsubscribe-Post: List-Unsubscribe=One-Click` (RFC 8058), and only on a `mail_unsubscribe` call, which takes a message id and no link. The link must be `https` on port 443 with no user name or password and at most 2,048 characters. The host is resolved once, and every address it returns must be public: loopback, private (RFC 1918, unique local), link-local (cloud metadata at `169.254.169.254`), carrier-grade NAT, unspecified, multicast, broadcast, reserved and documentation ranges are refused, IPv4-mapped and IPv4-compatible IPv6 addresses are refused outright, and a NAT64 or 6to4 address is judged by the IPv4 address inside it. The server connects to that exact address, so a name that changes its answer later cannot reach another one, and checks the certificate for the host name. The request carries no credential, cookie or `Authorization` header. A redirect is a failure and is not followed. The whole exchange has a 10 second limit, only the status line of the answer is read, and nothing the server answers (body, headers, reason text) reaches the model: it sees success or one of a few failure classes. A failed POST never falls back to the mailto route: the caller can ask for the mailto with `method: "mailto"`, and it then goes through the send limits. Each account may make 10 one-click POSTs in a rolling hour, counted apart from the 20 sends an hour. Every attempt counts, including one that fails, and a call past the cap is refused before any connection is made. Residual risk: anyone who can put a message in a mailbox can choose the host, so the cap bounds the abuse but does not remove it. Each account can still make the server send 10 fixed-body POSTs an hour (`List-Unsubscribe=One-Click`, no credentials, the answer unread) to a public `https` host on port 443, from the server's own address, and many accounts add up. The counters are in memory and start again when the server restarts. In local mode each running iBridge process keeps its own counters, so two processes for one account each get 10 an hour. |
| Invitations emailed to third parties | `calendar_create_event` and `calendar_update_event` take an `attendees` list. iCloud, not iBridge, emails each guest: an invitation when a guest is added, an update when the event changes, and a cancellation when a guest is removed or the event is deleted (the delete tool does the same for any event that already has guests). iBridge sends no mail and contacts no host for this; it only writes `ORGANIZER` and `ATTENDEE` lines over CalDAV, with the account's own preferred calendar address as organizer. The mail goes out from iCloud's servers under the user's name, so a model that is tricked by event text, an email or a web page can make iCloud email arbitrary addresses on the user's behalf. Guard rails: a guest is one plain `name@domain` address (no line breaks, `;`, `:`, `,`, quotes, display names or `mailto:`), repeated addresses count once, and the account's own address is refused; an event has at most 50 guests; each account makes at most 20 writes that add or change guests in a rolling hour, counted in memory per account in hosted mode and per process in local mode (so two local processes for one account get 20 each), and a call past either cap fails before any request (a list over 50 as bad input, a write past the hourly cap like the send cap, as a tool error that gives the wait); only the organizer can change guests, so an event someone else organized is refused; guests cannot be changed on one occurrence of a repeating event. Read-only mode hides both tools. Residual risk: within those caps an account can still have iCloud email up to 20 events of 50 guests an hour, the text of the invitation is the event's title, time and notes, which the model chooses, and the counters start again when the server restarts. Updates and deletes of events that already have guests email them as well, and are not counted. Use a read-only connection when you do not want a model to send invitations. |
| Password guessing at sign-in | Apple's validation decides; the server also rate-limits attempts per address and per iCloud address. |
| Hostile operator or compromised server code | Can capture passwords at the two moments above. Self-host, or only connect to an instance whose operator you trust. |
| Sign-in callback replayed or sent from another browser | Refused: the state is single-use, expires in 10 minutes and must match the binder cookie. |
| Forged Stripe webhook | Refused: bad signature or a timestamp more than five minutes off. A valid event only triggers a re-read from Stripe. |
| Someone else's account on a shared instance | Each call builds its own session from its own token. An allowlist limits who can sign in on a private instance. |

## What the server does not do

It does not store mail, calendars or contacts, or send analytics. It contacts only these hosts:

- iCloud (the hosts in `AGENTS.md`), for the user's own mail, calendar and contacts.
- When a client identifies itself by a metadata URL, that URL (a three-second fetch).
- When Sign in with Apple is on: `appleid.apple.com` (code exchange, revocation), `identitytoolkit.googleapis.com` (Firebase sign-in and user deletion) and `www.googleapis.com` (Google's signing keys for Firebase tokens).
- When billing is on: `api.stripe.com`.
- When the user unsubscribes from a message whose sender offers one-click (RFC 8058): that sender's own `https` host, with one POST, no credentials and the guards in the threat table above. It is the only call to a host the sender chose.

It sends no credential to any of them except that service's own: the Apple key signs only Apple requests, and the Stripe key goes only to `api.stripe.com`. The one-click POST to a sender carries no credential at all.
