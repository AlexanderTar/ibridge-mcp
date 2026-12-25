# Self-hosting iBridge

The hosted server lets Claude.ai and other remote MCP clients reach your iCloud Mail, Calendar and Contacts. It speaks OAuth 2.1 and MCP over HTTPS. You run it, so you decide who may sign in. Read [security-model.md](security-model.md) first: it says what the server can and cannot see.

## The image

iBridge publishes no prebuilt image: you build it from source. The image is `gcr.io/distroless/cc-debian12:debug-nonroot` (pinned by digest in the `Dockerfile`) plus one binary, so it has a busybox shell for `docker exec`. It runs as the `nonroot` user (uid 65532; a platform that mounts volumes as root, such as Railway, needs the root override in its section below) and keeps its database in `/data`. Build it from a checkout:

```sh
docker build -t ibridge:src .
```

The image's default command prints `ibridge --help`. Start the server with:

```sh
docker run --rm --name ibridge -p 8080:8080 -v ibridge-data:/data \
  -e IBRIDGE_ALLOWED_APPLE_IDS=you@icloud.com \
  ibridge:src serve --hosted --http 0.0.0.0:8080 \
  --public-url https://ibridge.example.com --data-dir /data
```

`--public-url` is the https origin clients reach. It becomes the OAuth issuer, so it must be `https://` and match the address in the client's connector settings. A named volume starts out owned by uid 65532. A bind mount or a platform volume must be writable by that user.

## Settings

| Setting | What it does |
|---|---|
| `--hosted` | Runs the hosted server. It needs `--http`, `--public-url` and `--data-dir`, and cannot be combined with `--stdio` or `--read-only`. |
| `--http ADDR` | Listen address. Inside a container use `0.0.0.0:8080`. |
| `--public-url URL` | The https origin clients reach. |
| `--data-dir DIR` | Holds the database `ibridge.db` and the `backups/` folder. |
| `--multi-tenant` | Lets any iCloud account sign in. Leave it off when you self-host. |
| `--behind-proxy` | Reads the client address from the last `X-Forwarded-For` entry. Same as `IBRIDGE_BEHIND_PROXY=true`. See [Behind a proxy](#behind-a-proxy). |
| `IBRIDGE_ALLOWED_APPLE_IDS` | Comma-separated iCloud addresses that may sign in. |
| `IBRIDGE_SIGNUPS` | `open` (default) or `closed`. `closed` needs the allowlist. |
| `IBRIDGE_SIGNUP_CAP` | Accounts an open public service holds. Default 50. Whole number, at least 1. |
| `IBRIDGE_CONTACT` | Contact address shown on the privacy and terms pages. One line, at most 200 characters. |
| `IBRIDGE_HOME_URL` | Optional. An https origin, such as your product's home page, with no path. While it is set, a browser that opens `/mcp` gets a `302` to it: a `GET` whose `Accept` includes `text/html` and not `text/event-stream`, with no `Authorization` header. MCP clients and every other request are answered as before. It also tells search engines where your own pages are: `/` names `<home>/` as its canonical address, `/terms` names `<home>/terms`, and `/privacy` is marked `noindex`, because the server's policy says more than a product site's usually does. Set it only if your home site has a `/terms` page. Unset, the three pages carry neither. A value that is not an https origin stops the server at startup. |
| `IBRIDGE_BEHIND_PROXY` | `true` or `false` (default). Turn it on behind Fly's or Railway's proxy. See [Behind a proxy](#behind-a-proxy). |
| `IBRIDGE_LOG` | Log level: `error`, `warn`, `info` (default), `debug` or `trace`. Logs are JSON on stdout. |

The server refuses to start with neither an allowlist nor `--multi-tenant`.

### Identity and billing (optional)

Both groups are off by default. A self-hosted or local server needs none of them and is never gated: with the groups unset, `/account` keeps its app-password login and every tool call works. Each group is all-or-nothing: setting some of a group's variables and not the rest stops the server at startup and names the missing ones.

**Sign in with Apple** (all six, or none):

| Setting | What it is |
|---|---|
| `IBRIDGE_APPLE_SERVICES_ID` | The Services ID (the Apple web client id). The public instance uses `fyi.ibridge.mcp`. Its return URL must be `<public url>/signin/apple/callback`; for the public instance that is `https://mcp.ibridge.fyi/signin/apple/callback`. |
| `IBRIDGE_APPLE_TEAM_ID` | The Apple developer team id (the public instance: `44CQ69ZSP6`). |
| `IBRIDGE_APPLE_KEY_ID` | The id of the Sign in with Apple key (the public instance: `2QKR8GY5WS`). |
| `IBRIDGE_APPLE_PRIVATE_KEY` | The `.p8` key, a P-256 key in PEM form. A secret. |
| `IBRIDGE_FIREBASE_PROJECT_ID` | The Firebase project, with its Apple provider enabled (the public instance: `ibridge-fyi`). It is the audience the server requires in Firebase ID tokens. |
| `IBRIDGE_FIREBASE_API_KEY` | The project's web API key. |

The Firebase project's authorized domains (Authentication, Settings) must include the server's host, the host of `--public-url` (for the public instance, `mcp.ibridge.fyi`).

With the group set, `/account` and `/authorize` sign people in with Apple, each user links exactly one iCloud address, and an app-specific password is still needed to connect it.

**Stripe billing** (the first four, or none; it also needs the identity group and `IBRIDGE_CONTACT`, or the server stops at startup):

| Setting | What it is |
|---|---|
| `IBRIDGE_STRIPE_SECRET_KEY` | The Stripe secret or restricted key. A secret. |
| `IBRIDGE_STRIPE_WEBHOOK_SECRET` | The signing secret (`whsec_…`) of the webhook endpoint for `<public url>/billing/webhook`. A secret. |
| `IBRIDGE_STRIPE_PRICE_MONTHLY` | The monthly price id (US$1.99). |
| `IBRIDGE_STRIPE_PRICE_YEARLY` | The yearly price id (US$19.99). |
| `IBRIDGE_STRIPE_TAX` | `managed` (default: Stripe's Managed Payments sells and files tax) or `automatic` (Stripe Tax: you register and file; Checkout also sends `customer_update[address]=auto`). Anything else stops the server. Setting only this variable also stops it. |

The webhook endpoint must use the API version the server pins (`STRIPE_API_VERSION`, in `crates/ibridge-hosted/src/billing/stripe.rs`) and send `checkout.session.completed`, `customer.subscription.created`, `customer.subscription.updated`, `customer.subscription.deleted`, `invoice.paid` and `invoice.payment_failed`. Without the billing group `/billing/webhook` answers 404.

Billing is for the multi-tenant service. With an allowlist and billing both on, a signed-in user with no linked address is not offered a plan and is told the service is private, so this combination does not support billing for such users. Give them a free plan with `ibridge admin comp` instead.

The server contacts `appleid.apple.com`, `identitytoolkit.googleapis.com` and `www.googleapis.com` when identity is on, and `api.stripe.com` when billing is on, and nothing else beyond iCloud.

## Allowlist or multi-tenant

- **Allowlist (self-host).** Set `IBRIDGE_ALLOWED_APPLE_IDS` and leave `--multi-tenant` off. Only those addresses can sign in, so the database holds as many accounts as you list. An allowlist restricts sign-in even when `--multi-tenant` is also set.
- **Multi-tenant (public service).** Pass `--multi-tenant` with no allowlist. Anyone with an iCloud address and an app-specific password can sign in, up to `IBRIDGE_SIGNUP_CAP` accounts. That makes you the operator of a service that holds strangers' sealed passwords, with a privacy policy and terms to match. [deploy-render.md](deploy-render.md) is the runbook for the public instance, which runs on Render.

Paid plans are for the multi-tenant service; see [Identity and billing](#identity-and-billing-optional).

Each person creates an app-specific password at account.apple.com under Sign-In and Security, and types it on the server's sign-in page. The server stores it sealed under a key made from the token the client holds.

## Check that it is running

```sh
curl -fsS http://localhost:8080/healthz   # prints ok: the process is up
curl -fsS http://localhost:8080/readyz    # prints ready: the database answers and has this build's schema
```

Point a platform health check at `/readyz` and an uptime monitor at `/healthz`. Neither needs a token.

## Outbound SMTP

Sending mail needs the host to reach `smtp.mail.me.com` on port 587. Reading mail, calendars and contacts does not, so a host that blocks outbound SMTP looks healthy: sign-in works, `account_status` answers and every send fails. This happened to the public instance while it ran on Railway's Hobby plan (it moved to Render on 2026-11-29), which blocks outbound TCP to ports 25, 465 and 587. The connection never reached Apple, and the failure stayed hidden until a user reported it. Some other platforms and plans block these ports too.

Check from the host, with no account and no login:

```sh
nc -v -w 10 smtp.mail.me.com 587          # should print "succeeded" and a 220 greeting
ibridge admin smtp-check                  # should print "ok: smtp.mail.me.com:587 answered ..."
```

`ibridge admin smtp-check` connects, upgrades with STARTTLS (the certificate is verified), says `EHLO` and quits. It sends no `AUTH`, needs no database and creates no `--data-dir`. It exits non-zero and names the step that failed:

| Class | Meaning |
| --- | --- |
| `connect_refused` | The port is closed or refused. |
| `timed_out` | No answer in 20 seconds. A host that silently drops outbound SMTP looks like this. |
| `connect_failed` | No route, or the name did not resolve. |
| `greeting` | The server accepted the connection but gave no usable greeting. |
| `starttls_unsupported`, `starttls` | The server did not offer, or refused, STARTTLS. |
| `tls` | The handshake failed: the certificate was not trusted or was for another host. |

On Render, run it as a one-off job (see [deploy-render.md](deploy-render.md#5-deploy-and-check)), since Render's SSH does not work with this image. Make this check part of every deploy: a deploy check that only signs in and reads mail never touches SMTP. When it fails, move to a host that allows outbound 587 or a plan that does. When a send fails in a client, the tool error says whether the message was not sent (a retry cannot send it twice), could not be taken by the server as written (do not retry), or unconfirmed (check before sending again; it still counts against the hourly send cap), and the server logs one `tool call failed` line with the tool, the failure kind (for example `send_not_sent`), a short stable reference to the account and the names of the arguments the caller set. The reference is the account's database id on a hosted server (a hash of the address could be checked against a guessed address) and never the address, and the log never holds argument values.

## Suspend or delete an account

Run the admin commands on the host, against the same data directory:

```sh
docker exec ibridge ibridge admin suspend you@icloud.com
docker exec ibridge ibridge admin delete you@icloud.com
```

Billing users have two more commands, which take the user's Apple email (a private relay address is fine) or Firebase uid, so they also work for a user with no linked address:

```sh
docker exec ibridge ibridge admin comp you@icloud.com     # the plan for free: the owner, test users
docker exec ibridge ibridge admin uncomp you@icloud.com   # a paid subscription still counts
```

`suspend` blocks the account's tokens, API keys and sign-in and deletes nothing. `delete` removes the account and every sealed copy of its password. `--data-dir` defaults to `/data`. The command runs in its own process and cannot reach the running server's pooled mail sessions. It does not need to: the server checks the database on every call, so the account's tokens and keys are refused from the next call and no pool is reached. Sessions the server already holds for that account sit idle and close within five minutes. Revoke the app-specific password at Apple as well: deleting the account here does not do that.

## Backups

The server writes a consistent snapshot of the database to `/data/backups/` once a day and keeps the newest 7. Snapshots hold only sealed passwords, so a snapshot cannot sign in to iCloud. Copy `/data/backups/` somewhere off the host if you want more than seven days. To restore, stop the server, replace `ibridge.db` with a snapshot, and start it. `/readyz` fails if the snapshot came from a build with a different schema.

## Fly.io

Run these in a checkout of the repository: Fly builds its `Dockerfile`.

```sh
fly launch --no-deploy
fly volumes create ibridge_data --size 1
fly secrets set IBRIDGE_ALLOWED_APPLE_IDS=you@icloud.com
```

Then edit `fly.toml`:

```toml
[mounts]
  source = "ibridge_data"
  destination = "/data"

[env]
  IBRIDGE_BEHIND_PROXY = "true"

[processes]
  app = "serve --hosted --http 0.0.0.0:8080 --public-url https://<app>.fly.dev --data-dir /data"

[http_service]
  internal_port = 8080
  force_https = true
  processes = ["app"]

  [[http_service.checks]]
    method = "GET"
    path = "/readyz"
    interval = "15s"
    timeout = "5s"
```

Fly runs the image's entrypoint (`ibridge`) and appends the `[processes]` command to it, which is why the `app` line above starts with `serve` and not `ibridge serve`. Replace `<app>` with your app's name. `IBRIDGE_BEHIND_PROXY` makes the server rate-limit each visitor separately; see [Behind a proxy](#behind-a-proxy). Run one machine only, then `fly deploy`. Fly mounts the volume as root, so if the server cannot write `/data`, chown the volume once with `fly ssh console -C "chown -R 65532:65532 /data"`. This section is not tested against a live Fly account.

## Railway

Create a service from your fork or clone of the repository (Railway builds the `Dockerfile`), attach a volume at `/data`, and set these variables:

```
IBRIDGE_ALLOWED_APPLE_IDS=you@icloud.com
IBRIDGE_BEHIND_PROXY=true
PORT=8080
RAILWAY_RUN_UID=0
```

Set the start command to `ibridge serve --hosted --http 0.0.0.0:8080 --public-url https://<your domain> --data-dir /data`, the health check path to `/readyz`, and generate a domain. Railway's start command replaces the image's entrypoint (the public instance's first deploy showed this), so the command names the program: it starts with `ibridge`, unlike Fly's `[processes]` line above. `RAILWAY_RUN_UID=0` is there because Railway mounts volumes as root. [deploy-render.md](deploy-render.md) is the runbook for the public instance (the public instance runs on Render), including the identity and billing variables and the Stripe setup.

## Behind a proxy

The server rate-limits sign-in, client lookups and client registration by client address. Behind Fly's or Railway's edge proxy every connection comes from the proxy, so without help all visitors share one budget, and one person's failed sign-ins can lock everyone out for a few minutes.

Set `IBRIDGE_BEHIND_PROXY=true` (or pass `--behind-proxy`) and the server takes the client address from the last `X-Forwarded-For` entry, which the proxy appends. It is off by default, and it must stay off when clients reach the server directly: with it on, a direct client could pick its own address by sending that header. Turn it on only when the proxy is the only way in. Any value other than `true`, `1`, `false` or `0` stops the server starting. The public instance's runbook sets it ([deploy-render.md](deploy-render.md)).

## Known limits

- **One instance only.** The database is one SQLite file, and the rate limits and session cache live in memory.
- **Passwords in memory.** See [security-model.md](security-model.md).

## Check it with Claude.ai from your laptop

Before you put it on a host, you can try the whole flow through a tunnel. Claude.ai connects from the internet, so it needs a public https address:

```sh
docker run --rm --name ibridge -p 8080:8080 -v ibridge-data:/data \
  -e IBRIDGE_ALLOWED_APPLE_IDS=you@icloud.com \
  ibridge:src serve --hosted --http 0.0.0.0:8080 \
  --public-url https://<tunnel-host> --data-dir /data
```

The tunnel host is only known after cloudflared starts, so start it first, in another terminal:

```sh
cloudflared tunnel --url http://localhost:8080
```

It prints a `https://<random>.trycloudflare.com` address. Stop the container, restart it with that address as `--public-url`, and confirm `curl https://<random>.trycloudflare.com/readyz` prints `ready`. Then, in Claude.ai, add a custom connector with the URL `https://<random>.trycloudflare.com/mcp`, sign in on the page that opens with your iCloud address and an app-specific password, and ask Claude to call `account_status`. Quick tunnels get a new address each time, so repeat the restart whenever cloudflared restarts. Revoke the app-specific password when you finish.

### Protocol version Claude.ai negotiated

Not recorded yet. After the first successful run, write here the MCP protocol version Claude.ai negotiated, the date and the iBridge version. The server does not log request bodies, so read the version from the `protocolVersion` field of the `initialize` exchange as the client shows it, or point an MCP inspector at the tunnel URL.
