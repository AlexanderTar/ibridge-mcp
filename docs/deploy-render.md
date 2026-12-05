# Deploying the public instance on Render

This is the runbook for the public instance at `https://mcp.ibridge.fyi`, the hosted connector (`https://mcp.ibridge.fyi/mcp`). The product site `https://ibridge.fyi` is a separate site with its own `/privacy` and `/terms`, and this server does not serve it. It is static files in `site/public`, published with GitHub Pages (`.github/workflows/pages.yml`, see `site/README.md`). Every step that changes something comes after the account checks in step 1. Do not skip them: the Cloudflare token must be the personal one, not a work one.

Never print the Render API key, a Cloudflare token or an app-specific password. Do not paste any of them into a command line, a log, an issue or a commit. Steps that read a secret say how to do it without echoing it.

**History.** The public instance ran on Railway from the first deploy (2026-11-18). It moved to Render on 2026-11-29, and the Railway project was deleted on 2026-12-02. There is no Railway rollback any more: the way back from a bad deploy is Render's own rollback (see Operating).

**Tested and untested.** The facts in step 3 were read from the Render API on 2026-12-02. Commands marked *untested* were not run against the live service, because running them would change production or needs the dashboard. Check them on a throwaway service first, or do the same thing in the dashboard.

## What runs where

- **Service.** Render workspace "Alexander's workspace" (`tea-dc648tmq1p3s73co58l0`, the personal login). Web service `ibridge` (`srv-dc64bop7lnhs73dvjhc0`), Docker runtime (`./Dockerfile`, context `.`), repository `AlexanderTar/ibridge-mcp`, branch `main`, region `oregon`, plan `starter`, one instance. Default URL `https://ibridge-ggoy.onrender.com`. These ids are not secrets.
- **Disk.** `data` (`dsk-dc64bop7lnhs73dvjk00`), 1 GB, mounted at `/data`. The database, its `-wal` and `/data/backups` live there. There is no key file: see [security-model.md](security-model.md).
- **Host.** `mcp.ibridge.fyi`, a subdomain: a `CNAME` to `ibridge-ggoy.onrender.com` in the `ibridge.fyi` Cloudflare zone, DNS-only (step 6). The apex `ibridge.fyi` is the product site (GitHub Pages) and is not pointed at Render.
- **User.** The container runs as the image's `nonroot` user (uid 65532, in group 1000). `/data` is `root:1000` and group-writable, so no root override is needed.
- **Sign-in domains.** The Apple Services ID's return URL is `<public-url>/signin/apple/callback`, here `https://mcp.ibridge.fyi/signin/apple/callback`, and the Firebase project's authorized domains must include the server's host, `mcp.ibridge.fyi` (step 10).
- **Stripe.** The live objects were created through the Stripe API, and the sandbox stage (step 11) was skipped by the owner's choice. The ids are in step 12.

## 1. Check the accounts

**Render.** The Render CLI here is logged in to the personal workspace. Check it at the start of every new shell, and before any step that changes something:

```sh
render whoami -o json | jq -r .email      # the personal address, not a work one
render workspace current -o text          # Alexander's workspace
render services -o json --confirm | jq -r '.[].service | .id + " " + .name'   # srv-dc64bop7lnhs73dvjhc0 ibridge
```

Stop if the address is not the personal one, or if the list shows any other workspace's services. The CLI keeps its API key in `~/.render/cli.yaml`: never `cat` that file, and never put the key on a command line. For an API call that the CLI cannot make, read the key into a header without echoing it, as step 3 shows.

**Cloudflare.** DNS for `ibridge.fyi` is in a Cloudflare zone on the personal account; the domain is registered at Vercel, whose nameservers point at Cloudflare. Load the personal token (`set -a; . ~/.personal/cloudflare.env; set +a`, never printed) and check that the zone is there and active:

```sh
curl -fsS -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" "https://api.cloudflare.com/client/v4/zones?name=ibridge.fyi" | jq -r '.result[0] | .id + " " + .status'
```

It must print one zone id (`c6432b05b6f915a4933ab0deee71c257`) and `active`. Stop if it prints nothing, or if the token belongs to any other account.

## 2. Pick the commit

Render builds `main`, so the commit you deploy is the one you merge. Before merging, check out the approved sha in a clean worktree and confirm:

```sh
git rev-parse HEAD && git status --short   # the sha you approved, and no output
docker build -t ibridge:src .             # builds before it is merged
```

Write the sha in the deploy notes. `/privacy` tells users each deployment names its exact version, so keep a record.

Apple's Sign in with Apple logo (`crates/ibridge-hosted/assets/apple-logo-white.svg` and `apple-logo-black.svg`) is committed in the repository, unmodified, so any build from a clean clone shows it. There is no step to add it and no ignore file to keep it in the upload. It is Apple's artwork, not covered by the Apache-2.0 licence (see `crates/ibridge-hosted/assets/NOTICE`).

## 3. The service, disk and settings

The service already exists. These are its settings as read from the Render API on 2026-12-02 (`GET /v1/services/srv-dc64bop7lnhs73dvjhc0`, `GET /v1/disks`). If you ever have to create it again, set the same values in the dashboard (New, Web Service, from the GitHub repository), then add the disk.

| Setting | Value |
|---|---|
| Runtime | Docker, `./Dockerfile`, context `.` |
| Branch | `main` |
| Region, plan, instances | `oregon`, `starter`, 1 |
| Docker command | `ibridge serve --hosted --multi-tenant --http 0.0.0.0:8080 --public-url https://mcp.ibridge.fyi --data-dir /data` |
| Health check path | `/readyz` |
| Disk | `data`, 1 GB, mount path `/data` |
| Auto-deploy | on, trigger `checksPass` (a push to `main` deploys after the repository's checks pass) |
| Build filter, ignored paths | `site/**`, `docs/**`, `**/*.md` |

Render's Docker command replaces the image's entrypoint, so it starts with the program, `ibridge serve ...`, not `serve ...`. The Dockerfile must not declare `VOLUME`. Check a setting without a dashboard:

```sh
KEY="$(awk '/^ *key:/ {print $2}' ~/.render/cli.yaml)"   # never echo it; if the file has another layout, use the dashboard
curl -fsS -H @<(printf 'Authorization: Bearer %s\n' "$KEY") https://api.render.com/v1/services/srv-dc64bop7lnhs73dvjhc0 | jq '{name, autoDeploy: .autoDeploy, trigger: .autoDeployTrigger, ignored: .buildFilter.ignoredPaths, cmd: .serviceDetails.envSpecificDetails.dockerCommand}'
```

Both commands were run read-only on 2026-12-02 and returned the values above.

**The build filter.** The ignored paths mean a merge that changes only `docs/**`, `site/**` or Markdown files does not redeploy production. Any other changed file does, including a comment in the `Dockerfile` or in a Rust source file, which costs the deploy gap below. Keep documentation-only pull requests to `*.md` files.

**The deploy gap (accepted 2026-12-02).** With a disk attached, Render stops the old instance before it starts the new one, so every deploy gives about 20 seconds of 502s (on 2026-12-02: 08:03:27 deploying, 08:03:46 listening, 08:03:49 live). Zero downtime would need the database off the disk; the owner chose not to. A deploy also ends open sessions; people reconnect without signing in again. Deploy outside busy hours when you can.

## 4. Set the variables

The service has 16 variables, by name: `IBRIDGE_APPLE_KEY_ID`, `IBRIDGE_APPLE_PRIVATE_KEY`, `IBRIDGE_APPLE_SERVICES_ID`, `IBRIDGE_APPLE_TEAM_ID`, `IBRIDGE_BEHIND_PROXY`, `IBRIDGE_CONTACT`, `IBRIDGE_FIREBASE_API_KEY`, `IBRIDGE_FIREBASE_PROJECT_ID`, `IBRIDGE_SIGNUPS`, `IBRIDGE_SIGNUP_CAP`, `IBRIDGE_STRIPE_PRICE_MONTHLY`, `IBRIDGE_STRIPE_PRICE_YEARLY`, `IBRIDGE_STRIPE_SECRET_KEY`, `IBRIDGE_STRIPE_TAX`, `IBRIDGE_STRIPE_WEBHOOK_SECRET` and `PORT`. There is no `RAILWAY_RUN_UID`: the container runs as `nonroot` and needs no root override. To set one on a fresh service, start closed, so only you can sign in while you run the datacenter check in step 7:

| Variable | Value |
|---|---|
| `PORT` | `8080` |
| `IBRIDGE_SIGNUPS` | `closed` |
| `IBRIDGE_SIGNUP_CAP` | `50` |
| `IBRIDGE_BEHIND_PROXY` | `true` |
| `IBRIDGE_ALLOWED_APPLE_IDS` | `<your iCloud address>,<test Apple ID>` |
| `IBRIDGE_CONTACT` | the contact address `/privacy` and `/terms` show; the legal review supplies it |

The allowlist holds your address and the test Apple ID the datacenter check in step 7 signs in with (`IBRIDGE_TEST_APPLE_ID` in `~/.config/ibridge/test-account.env`). The check refuses an address that is not on the list. For the first deploy the test account is the owner's own Apple ID, so both are the same address. If you use a different test Apple ID, step 14 removes its account before sign-ups open; with your own Apple ID that removal is skipped.

`IBRIDGE_BEHIND_PROXY=true` makes the server rate-limit by the client address the proxy forwards instead of the proxy's own, so visitors get separate sign-in budgets (see [Behind a proxy](self-host.md#behind-a-proxy)). It is set on the service, but this runbook has not checked how Render's proxy builds `X-Forwarded-For`: Render's documentation does not say, as far as the pages searched on 2026-12-02 show. If sign-in limits ever lock everyone out together, or one visitor can pick their own address, look at this first.

**Muse connector verification.** Muse's Verify MCP server step gives a file URL, `https://mcp.ibridge.fyi/.well-known/muse-challenge/<token>`, whose contents must be `muse-challenge=<token>`. Set `IBRIDGE_MUSE_CHALLENGE=<token>` on the service, wait for the deploy, check that `curl -sS https://mcp.ibridge.fyi/.well-known/muse-challenge/<token>` prints the contents, then choose Verify file in Muse. Once it is verified, delete the variable; that path then answers 404. It is optional and is not among the 16 above.

**Home page redirect.** Optional, and not among the 16 above. Set `IBRIDGE_HOME_URL=https://ibridge.fyi` on the public instance so that a person who opens `https://mcp.ibridge.fyi/mcp` in a browser lands on the product site instead of the `401` JSON. MCP clients still get the `401`. To check it, run `curl -sS -o /dev/null -D - -H 'Accept: text/html' https://mcp.ibridge.fyi/mcp` and look for the `302`.

**How to set a variable.** Use the service's Environment tab in the dashboard: paste the value there, so it is not on a command line or in shell history. Render applies a changed variable with a new deploy (so the deploy gap applies). The Apple private key goes in from `~/.config/ibridge/AuthKey_2QKR8GY5WS.p8` (copy the file's contents: `pbcopy < ~/.config/ibridge/AuthKey_2QKR8GY5WS.p8`, then paste). To check what is set without showing values, list names only:

```sh
curl -fsS -H @<(printf 'Authorization: Bearer %s\n' "$KEY") https://api.render.com/v1/services/srv-dc64bop7lnhs73dvjhc0/env-vars | jq -r '.[].envVar.key'   # names only, never print .value
```

*Untested:* setting a variable through the API or CLI. This runbook does not use them for secrets, since a value would pass through a command line or shell history.

## 5. Deploy and check

A push to `main` deploys once the repository's checks pass (auto-deploy, trigger `checksPass`). Whoever can push to `main` can deploy, so keep branch protection on `main` (pull requests with the checks required).

Watch the deploy and check the server:

```sh
render deploys list srv-dc64bop7lnhs73dvjhc0 -o text --confirm     # newest first; wait for "Live"
render logs --resources srv-dc64bop7lnhs73dvjhc0 --limit 50 -o text --confirm
curl -fsS https://mcp.ibridge.fyi/readyz     # ready
curl -fsS https://mcp.ibridge.fyi/healthz    # ok
```

The logs must show a line containing `serving MCP over HTTP, hosted`. If the server refuses to start, the message names the setting (for example, closed sign-ups need `IBRIDGE_ALLOWED_APPLE_IDS`). Do not go on until the deployment is live.

A manual deploy of the latest `main` (for example after a variable change) is `render deploys create srv-dc64bop7lnhs73dvjhc0 --confirm` (*untested*; "Manual Deploy" in the dashboard does the same). It causes the deploy gap.

An allowlist limits sign-in even with `--multi-tenant`, so the closed instance accepts only your address.

**Check outbound SMTP after every deploy.** Sign-in and reading mail never touch SMTP, so a host that blocks outbound port 587 looks healthy while every send fails (this is how the Railway instance failed: see [self-host.md](self-host.md#outbound-smtp)). Run `ibridge admin smtp-check` on Render as a one-off job. A job runs the service's image with its environment variables in its own container, starts in seconds, bills per second, and does not restart or redeploy the service, so it causes no deploy gap. It cannot reach the persistent disk, which the check does not need: it opens no database and creates no `--data-dir`.

```sh
SRV=srv-dc64bop7lnhs73dvjhc0
T0="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
JOB="$(curl -fsS -X POST -H @<(printf 'Authorization: Bearer %s\n' "$KEY") -H 'Content-Type: application/json' \
  -d '{"startCommand":"ibridge admin smtp-check"}' "https://api.render.com/v1/services/$SRV/jobs" | jq -r .id)"
# poll until .status is succeeded or failed (.finishedAt is set):
curl -fsS -H @<(printf 'Authorization: Bearer %s\n' "$KEY") "https://api.render.com/v1/services/$SRV/jobs/$JOB" | jq '{status, startedAt, finishedAt}'
render logs --resources "$JOB" --start "$T0" --end "$(date -u +%Y-%m-%dT%H:%M:%SZ)" -o text --confirm
```

`KEY` is read as in step 3. A pass prints `ok: smtp.mail.me.com:587 answered, offered STARTTLS and presented a valid certificate. No credentials were sent.` and the job ends `succeeded`. A failure prints `smtp-check failed: <class> (...)`, ends `failed`, and the classes are in [self-host.md](self-host.md#outbound-smtp); `timed_out` is what a host that silently drops port 587 looks like. If it fails, do not open or keep sign-ups open: sends fail from this host. The job mechanism was proven on 2026-12-02 with `ibridge --version` (201 on creation, then `succeeded`). The first `smtp-check` job ran on 2026-12-02 at 13:02 UTC against the deploy of `6434d1a`: it ended `succeeded` and printed the `ok` line.

## 6. DNS for mcp.ibridge.fyi

The custom domain `mcp.ibridge.fyi` (`cdm-dc64ldeq1p3s73cp95t0`) is verified on the service, with a Let's Encrypt certificate that Render issues. In the `ibridge.fyi` zone the record is a `CNAME` named `mcp` pointing at `ibridge-ggoy.onrender.com`, with `proxied` set to `false` (DNS-only) and TTL 60. Render issues its own certificate and must see its own address, so never turn on the Cloudflare proxy for this record. Check it without changing anything:

```sh
curl -fsS -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" "https://api.cloudflare.com/client/v4/zones/c6432b05b6f915a4933ab0deee71c257/dns_records?name=mcp.ibridge.fyi" | jq -r '.result[] | .type + " " + .content + " proxied=" + (.proxied|tostring)'
curl -fsS https://mcp.ibridge.fyi/readyz     # ready
curl -fsS https://mcp.ibridge.fyi/healthz    # ok
```

To set it up on a new service, add the custom domain in the Render dashboard (Settings, Custom Domains) and add the `CNAME` it shows in the zone with `proxied` set to `false`:

```sh
curl -fsS -X POST -H "Authorization: Bearer $CLOUDFLARE_API_TOKEN" -H 'Content-Type: application/json' "https://api.cloudflare.com/client/v4/zones/<zone id>/dns_records" --data '{"type":"CNAME","name":"mcp","content":"<render default host>","proxied":false,"ttl":60}'
```

Add nothing else and do not touch existing records, above all the apex, which points at GitHub Pages for the product site. Render verified the domain within a minute on 2026-11-29.

## 7. Datacenter check

Apple may refuse sign-ins that come from a datacenter address. The server makes the call to Apple when you sign in, so a successful sign-in through the deployed server shows Apple accepts the host's egress. Run the check from a checkout of the approved commit, with the live test account file in `~/.config/ibridge/test-account.env` (mode `0600`, never printed):

```sh
cargo xtask live-hosted-check --url https://mcp.ibridge.fyi
```

It signs in as a client does, calls `account_status`, and prints one line per step with no password, token or code. The account address must be one of the addresses in `IBRIDGE_ALLOWED_APPLE_IDS`. The test account is the owner's own Apple ID, so the sign-in creates the owner's real account on the host. Record the result with the sha and the date. If Apple refuses the sign-in, stop: the public launch cannot go on from this host. Say so, do not retry in a loop, and do not open sign-ups.

**Result on Railway, the first deploy:** passed on 2026-11-18 at `9c1e17a` against `https://mcp.ibridge.fyi`: discovery, registration, sign-in, token and `account_status` all ok, with mail, calendar and contacts on. **On Render:** the owner sent a real mail from their own MCP client through `mcp.ibridge.fyi` on 2026-11-29, after the move, and it arrived in Sent Messages; a full `live-hosted-check` against Render has not been recorded. Outbound port 587 to `smtp.mail.me.com` answered from Render at 15:53 UTC the same day.

## 8. Uptime monitor (you create it)

You create the monitor in your own monitoring service; the runbook does not hold its credentials. Watch `https://mcp.ibridge.fyi/healthz` every minute, expect `200` with the body `ok`, and send alerts to yourself. Use `/healthz`, not `/readyz`: Render already restarts the service on `/readyz`. Expect a short run of 502s on every deploy (step 3), so alert only after a few failed checks in a row.

## 9. Backups and restore

There are two independent copies of the database:

- **App snapshots.** The server writes its first snapshot as soon as it starts, then one a day, and keeps seven, in `/data/backups` (`ibridge-<UTC time>.db`). The schedule is based on the newest file, so a deploy does not reset it. Only a failure is logged: `backup failed; trying again in an hour`. Search the logs for it.
- **Render disk snapshots.** Render snapshots the disk daily (about 00:10 UTC). List them (read-only):

```sh
curl -fsS -H @<(printf 'Authorization: Bearer %s\n' "$KEY") https://api.render.com/v1/disks/dsk-dc64bop7lnhs73dvjk00/snapshots | jq .
```

The dashboard (the service's Disk tab) lists the same snapshots and restores one. Restoring a disk snapshot replaces the whole disk and is a deploy-sized interruption; *untested* on this service, so read Render's disk documentation (https://render.com/docs/disks) before the first real restore, and take a manual snapshot first.

**Check an app snapshot.** Render SSH does not work with this image (see Operating), so look at the snapshots through the one-off boot script described there: have it print `ls -l /data/backups` and nothing else, then read the output in the logs. Expect up to seven `ibridge-<UTC time>.db` files, the newest less than a day old, each about the size of the live database. Do not have the script print a snapshot's contents (for example as `base64` to copy out through the logs): Render keeps deploy logs, so that would leave a full copy of the database, with every address, sealed password and lookup hash, in Render's log retention. The image has no `sqlite3`, so an integrity check of a snapshot happens only on a restore, where `/readyz` checks the schema. *Untested on Render:* the `ls -l` boot script.

**Restore an app snapshot.** The database is forward-only: `/readyz` fails if a snapshot meets a different schema, so restore a snapshot taken by the same or an older build, and never one from a newer build than the one running. With the one-off boot script (Operating): stop nothing by hand, set the start command to the script, which copies `/data/backups/<name>` over `/data/ibridge.db` (remove any `-wal` and `-shm` files next to it first), then restore the start command. Writes since the snapshot are lost. *Untested on Render.*

## Launch order

The paid-plan launch goes in this order. Each stage must pass before the next starts:

1. Steps 1 to 9: deploy **without** the identity and billing variables, so the instance is the closed app-password server. The datacenter check (step 7) uses that login, and `cargo xtask live-hosted-check` cannot complete a Sign in with Apple, so it must run before step 10.
2. Step 10: set the Sign in with Apple variables.
3. Step 11: the sandbox stage, on the deployed host, with sandbox Stripe keys. The owner skipped it for the first launch.
4. Step 12: create the live Stripe objects and swap to live keys. The objects exist; the key swap is not done.
5. Step 13: the live checks, then link and comp the owner and test user. Do this before you connect Claude.ai and call `account_status`: a grant made before billing was on, such as the datacenter check's, belongs to no user, so it gets the no-plan error. After billing is on, comp the owner first, then link the owner's address (create an API key on `/account`; with billing on a key for a new address needs a plan or a comp), or disconnect and reconnect Claude.ai so the new grant is tied to the user.
6. Step 14: open sign-ups.

**Status after the first deploy (2026-11-18, on Railway):** the service was deployed and `mcp.ibridge.fyi` pointed at it; the datacenter check (step 7) passed; the first backup was downloaded and `pragma integrity_check` printed `ok` (step 9); Sign in with Apple is on and the owner signed in with it (step 10); the live Stripe objects and keys are in place (step 12); the live checkout in step 13 ran on 2026-11-18 with a single-use 100%-off-forever promotion code on a session copied from the server's own with `allow_promotion_codes` (the server does not offer a code field), and the webhooks `checkout.session.completed`, `customer.subscription.created` and `invoice.paid` were handled; the owner now has a US$0 subscription instead of a comp. Step 11 was skipped by the owner's choice, so nothing has proved the restricted key's permission list against Stripe; the live Stripe objects in step 12 exist. This runbook does not record the live checks in step 13 or the swap to live keys as done, so treat the commands in steps 10 to 13 as untested against the real services. The move to Render (2026-11-29) kept the same variables and the same database.

## 10. Turn on Sign in with Apple

Needs the datacenter check (step 7) to have passed. Values and where they come from:

| Variable | Value | Read in |
|---|---|---|
| `IBRIDGE_APPLE_SERVICES_ID` | `fyi.ibridge.mcp` (App ID `fyi.ibridge`; the Services ID's return URL is `<public-url>/signin/apple/callback`, here `https://mcp.ibridge.fyi/signin/apple/callback`) | `crates/ibridge-hosted/src/identity/mod.rs` |
| `IBRIDGE_APPLE_TEAM_ID` | `44CQ69ZSP6` | same |
| `IBRIDGE_APPLE_KEY_ID` | `2QKR8GY5WS` | same |
| `IBRIDGE_APPLE_PRIVATE_KEY` | the key file `~/.config/ibridge/AuthKey_2QKR8GY5WS.p8` | same |
| `IBRIDGE_FIREBASE_PROJECT_ID` | `ibridge-fyi` | same |
| `IBRIDGE_FIREBASE_API_KEY` | the Firebase project's web API key (Firebase console, Project settings) | same |

Two things outside Render must match the host before sign-in works. In the Apple Developer account, the Services ID's return URL must be exactly `https://mcp.ibridge.fyi/signin/apple/callback`, which is the server's `--public-url` plus `/signin/apple/callback`. In the Firebase console (Authentication, Settings, Authorized domains), the project's authorized domains must include `mcp.ibridge.fyi`. A change of `--public-url` means changing both.

Set every new variable in the service's Environment tab (step 4), pasting each value there so none is on a command line or in shell history. The Apple key goes in from its file, copied with `pbcopy < ~/.config/ibridge/AuthKey_2QKR8GY5WS.p8`, never printed. The server refuses to start with half of this group. Save them all together, so Render makes one deploy: step 11 sets the Stripe variables, and billing without identity or `IBRIDGE_CONTACT` (step 4) also stops the server. Keep `IBRIDGE_SIGNUPS=closed` and the allowlist. With billing on, a signed-in person who has not connected an allowlisted iCloud address is told the service is private and is not offered a plan, so everyone who tests must first link an address on the list. Linking takes a sign-up slot, so with billing on it needs access: a person with no plan cannot link by creating a key (they are told to choose a plan, and none is offered). Sign in with Apple once, run `ibridge admin comp <Apple email or Firebase uid>` (step 13) for that person, then on `/account` create an API key with the address (this links it). For a tester who should pay, run `ibridge admin uncomp <...>` afterwards; the Subscribe button appears once the address is linked.

## 11. Sandbox stage (deployed host, sandbox Stripe keys)

**Skipped for the first launch, by the owner's choice.** The live objects of step 12 were created without it, so the restricted key's permission list and Managed Payments Checkout have not been proven against Stripe's sandbox. Keep the section for the next change to billing.

Do this before any live key goes in. It proves the real Sign in with Apple, a Managed Payments Checkout, the portal and the webhook on the deployed host, none of which a local server or an API-only test can.

| Variable | Sandbox value | Read in |
|---|---|---|
| `IBRIDGE_STRIPE_SECRET_KEY` | a restricted test key (below) | `crates/ibridge-hosted/src/billing/mod.rs` |
| `IBRIDGE_STRIPE_WEBHOOK_SECRET` | the sandbox endpoint's signing secret (below) | same |
| `IBRIDGE_STRIPE_PRICE_MONTHLY`, `IBRIDGE_STRIPE_PRICE_YEARLY` | the sandbox price ids | same |
| `IBRIDGE_STRIPE_TAX` | `managed` | same |

**Keys.** Sandbox account `acct_1UcrvDK0opCePIM6` (Stripe CLI project `ibridge`). Its objects are in `~/.config/ibridge/stripe-sandbox.env`: `IBRIDGE_TEST_STRIPE_SECRET_KEY`, `IBRIDGE_TEST_STRIPE_PRICE_MONTHLY`, `IBRIDGE_TEST_STRIPE_PRICE_YEARLY`, `IBRIDGE_TEST_STRIPE_TAX` and `IBRIDGE_TEST_STRIPE_API_VERSION`. The key in that file is a full `sk_test` key, so it proves nothing about a restricted key. For the server, create a **restricted** test key with exactly the live key's permissions (step 12) in the sandbox Dashboard and use that on the host. If a check below fails with a Stripe permission error, step 12's list is wrong: fix it before going live.

**Webhook endpoint.** Create it on the sandbox with `api_version` equal to the version the server pins (`STRIPE_API_VERSION`, `2026-10-28.endive`, in `crates/ibridge-hosted/src/billing/stripe.rs`), so events carry the shapes the server reads. Stripe returns the signing secret once. It needs the full test key (a restricted key without Webhook Endpoints permission is refused). Create the endpoint, and copy the secret straight to the clipboard, never to the screen:

```sh
(set -eo pipefail; set -a; . ~/.config/ibridge/stripe-sandbox.env; set +a
 curl -fsS https://api.stripe.com/v1/webhook_endpoints -u "$IBRIDGE_TEST_STRIPE_SECRET_KEY:" \
   -d url=https://mcp.ibridge.fyi/billing/webhook -d api_version=2026-10-28.endive \
   -d 'enabled_events[]=checkout.session.completed' \
   -d 'enabled_events[]=customer.subscription.created' \
   -d 'enabled_events[]=customer.subscription.updated' \
   -d 'enabled_events[]=customer.subscription.deleted' \
   -d 'enabled_events[]=invoice.paid' \
   -d 'enabled_events[]=invoice.payment_failed' \
 | jq -er .secret | pbcopy)
```

Paste it into `IBRIDGE_STRIPE_WEBHOOK_SECRET` in the Environment tab, then clear the clipboard (`pbcopy < /dev/null`). Set the other four the same way: the restricted test key from the Dashboard (the env file holds only the full key and must not go on the host), and the two price ids and `managed` from the env file. Save them together, which deploys, and check:

```sh
curl -fsS https://mcp.ibridge.fyi/readyz
curl -sS -o /dev/null -w '%{http_code}\n' -X POST https://mcp.ibridge.fyi/billing/webhook -d '{}'   # 400: the route exists and rejects an unsigned body (404 means billing is off)
```

**Checks.** Use a browser, a real Apple ID whose iCloud address is on the allowlist, and Stripe's test card `4242 4242 4242 4242`. Record each result with the sha and the date:

1. `/account` offers Sign in with Apple. Sign in: Apple posts to `/signin/apple/callback` and you land on `/account`.
2. Link the address, then connect. Have the test user comped first (`ibridge admin comp`, step 13), because a key for a new address needs access. On `/account`, create an API key with the allowlisted iCloud address; this links it. Then `ibridge admin uncomp` the user, and Subscribe appears. Connect Claude.ai (`/authorize`): with no plan you are asked to choose one and sent to checkout. Without a linked address the closed host shows "service is private" and offers no checkout.
3. Checkout (Managed Payments): pay with the test card. `/billing/return` returns you to `/account` (or resumes `/authorize`), the status is active and `tools/call` works. A completed Managed Payments Checkout has never been captured, so open the sandbox webhook deliveries, find `checkout.session.completed` and confirm the server answered 2xx.
4. Portal: `/account` opens the customer portal; switch monthly to yearly. The status stays active and a `customer.subscription.updated` delivery arrives.
5. Cancel in the portal. The status stays active until the period end, then access turns off.
6. Renewal and failure. The server creates its customers without a test clock and Stripe cannot move an existing customer onto one, so a test clock cannot advance a Checkout-made subscription. Force a renewal with `stripe subscriptions update <sub id> --billing-cycle-anchor=now --proration-behavior=none --project-name ibridge` (an invoice and `invoice.paid` follow). For a failure, first switch the portal's card to `4000 0000 0000 0341`, then force the renewal: `invoice.payment_failed`, status `past_due`, and access stays on. The test-clock lifecycle itself is covered by `stripe_sandbox_round_trip` (below).
7. Delete: `/account`, delete account, sign in with Apple again. Every live Stripe subscription on the customer is cancelled at once, `tools/call` is refused, the user and its sealed copies are gone, and the Apple authorization and Firebase user are removed (Firebase console, Authentication, Users).
8. An unsigned or stale webhook gets 400.

**The API-only test.** The ignored `stripe_sandbox_round_trip` test runs the Stripe client against the sandbox: customer, Checkout Sessions in both tax modes, a test-clock subscription, portal session, subscription read and delete. It reads `~/.config/ibridge/stripe-sandbox.env` and refuses a key that is not a test key. It cannot complete a Checkout page, so it does not replace the checks above, and CI does not run it:

```sh
(set -a; . ~/.config/ibridge/stripe-sandbox.env; set +a
 cargo nextest run -p ibridge-hosted --run-ignored only -E 'test(stripe_sandbox_round_trip)')
```

## 12. Live Stripe and the swap to live keys

Only after step 11 passes. The live account is `acct_1UcveBK7W1ABbSCm`. The owner reports country GB, charges enabled and Managed Payments activated; the Stripe CLI here cannot read it, so confirm those in the Dashboard first.

The live objects were created through the Stripe API (sandbox stage skipped, see step 11), mirroring the sandbox. Their ids, which are not secrets:

| Object | Id |
|---|---|
| Product (tax code `txcd_10103000`, SaaS, personal use) | `prod_VeTQJWSFlbuWDm` |
| Monthly price, US$1.99 (`IBRIDGE_STRIPE_PRICE_MONTHLY`) | `price_1UdATsK7W1ABbSCmQllObfNX` |
| Yearly price, US$19.99 (`IBRIDGE_STRIPE_PRICE_YEARLY`) | `price_1UdATsK7W1ABbSCmn1p14S1B` |
| Customer portal configuration | `bpc_1UdATsK7W1ABbSCmxHvxhzH7` |
| Webhook endpoint `https://mcp.ibridge.fyi/billing/webhook` | `we_1UdAU7K7W1ABbSCmIshZolTF` |

If you have to create them again (in the **live** Dashboard, the API, or the Stripe CLI logged in to the live account by the owner):

- Product with tax code `txcd_10103000` (SaaS, personal use).
- Monthly price US$1.99 and yearly price US$19.99, both `tax_behavior` exclusive.
- Customer portal configuration: cancel at period end; switch between the two prices (proration `create_prorations`); update payment method; invoice history; default return URL `https://mcp.ibridge.fyi/account`.
- Webhook endpoint `https://mcp.ibridge.fyi/billing/webhook` with `api_version` `2026-10-28.endive` and the six events from step 11. Stripe shows the signing secret only when the endpoint is created, and this runbook does not hold it.
- Restricted key `ibridge-server-live`, with exactly the permissions the client's calls need and everything else None. The calls are `POST /v1/customers`, `POST` and `GET /v1/checkout/sessions`, `POST /v1/billing_portal/sessions`, `GET /v1/subscriptions?customer=...&status=all`, and `GET` and `DELETE /v1/subscriptions/{id}`. So **Write**: Customers, Checkout Sessions, Customer portal, Subscriptions; **Read**: Prices. The server makes no call to `/v1/prices`, so Prices read is a precaution for Checkout naming a price. **This list is unproven**: the sandbox key used so far is a full `sk_test` key. Step 11's restricted test key is the proof; if it needed more or less, change this list to match.

Then swap. Delete the sandbox webhook endpoint (the server holds one secret) and, in the Environment tab, set `IBRIDGE_STRIPE_SECRET_KEY` (the live restricted key), `IBRIDGE_STRIPE_WEBHOOK_SECRET` (the live endpoint's signing secret), `IBRIDGE_STRIPE_PRICE_MONTHLY` and `IBRIDGE_STRIPE_PRICE_YEARLY` (the ids in the table above), pasting each value from the clipboard, never typing it on a command line. Saving them deploys the service (the deploy gap applies).

## 13. Live checks and comps

None of these has been run. Tick each with the sha and the date when done:

- [ ] Real Sign in with Apple on `https://mcp.ibridge.fyi` with the Services ID `fyi.ibridge.mcp`.
- [ ] The live webhook endpoint exists with the pinned `api_version` and the six events, and its first delivery is answered 2xx.
- [ ] One live Checkout with a user who is **not** comped (the host is closed, so first comp them, link an allowlisted address on `/account` by creating an API key, then uncomp them: a key for a new address needs access when billing is on), US$1.99 on a real card: `/billing/return` shows an active plan and `tools/call` works. Then cancel from the portal and refund the charge in the Dashboard.
- [ ] Comp the owner and the test user, so they are never charged. Each must have signed in with Apple once, because comp matches a user row; comp them before they link their iCloud address (an API key on `/account`, which needs access when billing is on), because a grant only counts once it belongs to that user. `ibridge admin comp` takes the Apple email (a private relay address is fine) or the Firebase uid. Run it as a one-off command (see Operating):

```sh
ibridge admin comp <owner's Apple email>
ibridge admin comp <test user's Apple email>
```

  Each prints `<email> now has the plan for free.`, or fails with `no user has the email or uid …` if that person has not signed in yet. `ibridge admin uncomp <email or uid>` takes the free access away; a subscription the person pays for still counts.
- [ ] The comped owner's `tools/call` works with no subscription; an uncomped user with none gets the tool error that links to `/account`.

## 14. Open sign-ups at 50

Only after steps 5 to 13 pass and you have connected Claude.ai to `https://mcp.ibridge.fyi/mcp` and called `account_status` yourself, after the owner's address is linked and comped (step 13); a connection made earlier gets the no-plan error until you reconnect. **Skip the delete below for the first launch:** the datacenter test account is the owner's own Apple ID, and `delete` would remove the owner's real account. The owner's account counts toward the cap like any other. If the datacenter check used a test Apple ID that is not the owner's, first remove that account, so it does not use up one of the 50 places (it holds a sealed password for the test Apple ID until you do). Run it as a one-off command (see Operating):

```sh
ibridge admin delete <test Apple ID>
```

It prints how many accounts it deleted; `1` is expected. Then, in the Environment tab, delete `IBRIDGE_ALLOWED_APPLE_IDS` and set `IBRIDGE_SIGNUPS=open` and `IBRIDGE_SIGNUP_CAP=50` in one save, so Render makes one deploy.

Your own account was created while the instance was closed, so it counts toward the cap. Check `/` and `/account`, then watch the logs (`render logs --resources srv-dc64bop7lnhs73dvjhc0 --tail -o text --confirm`) for the first sign-ups. To close again, set `IBRIDGE_SIGNUPS=closed` and `IBRIDGE_ALLOWED_APPLE_IDS` back to your address (and the test Apple ID, if you will run the datacenter check again). To raise the cap, change `IBRIDGE_SIGNUP_CAP`.

## Operating

- **One-off commands (`ibridge admin ...`, looking in `/data/backups`).** `render ssh` does not work with this image: the key registers, but the distroless `nonroot` user has no login shell, so the connection closes at once. Instead, run the command from a boot script:
  1. Add a secret file `boot.sh` to the service (Environment tab, Secret Files). It is a busybox shell script that runs your command, for example `ibridge admin suspend <address>` or `ls -l /data/backups`, and then starts the server with `exec ibridge serve ...` using the Docker command from step 3, so the service still comes up. The `ibridge` binary is on the image's path; `/data/ibridge.db` is the database.
  2. Set the Docker command to `/busybox/sh /etc/secrets/boot.sh` and save. Inline `$(...)` and quotes in the command field get mangled, which is why the script is a file.
  3. Read the command's output in the deploy logs.
  4. Restore the Docker command from step 3 and delete the secret file. Make a command that must run only once guard itself with a marker file in `/data` (the 2026-11-29 import used `/data/.imported-spike97`).

  Setting the command and restoring it are two deploys, so one-off commands cost the deploy gap twice and a start that fails leaves the instance down: check the script before you save. *Untested here* as a recipe: the same method did the 2026-11-29 database import. Never put a secret in the script itself.
- **Check outbound SMTP:** `ibridge admin smtp-check` as a one-off job through the Render API (step 5). Unlike the boot script above, it needs no secret file and no second deploy.
- **Suspend or delete an account:** `ibridge admin suspend <address>` or `ibridge admin delete <address>`, run as above. The command runs outside the server process, so the server refuses the account's tokens from the next call but its idle mail sessions close on their own within five minutes. Then tell the person to revoke the app-specific password at Apple.
- **Comp or uncomp a user:** `ibridge admin comp <Apple email or Firebase uid>` and `ibridge admin uncomp <...>`, run the same way (step 13).
- **Deploy a new version:** merge the approved pull request into `main`. Render builds that commit and deploys it once checks pass (step 3); watch `render deploys list` or the Events tab and `/readyz`. A change that touches only `*.md`, `docs/**` or `site/**` does not deploy. Any other change causes the deploy gap (step 3), which the owner accepted. A deploy restarts the service and ends open sessions; people reconnect without signing in again.
- **Rate limits behind Render's proxy:** `IBRIDGE_BEHIND_PROXY=true` is part of the variables in step 4. If sign-in limits ever lock everyone out together, check it is set (names only, step 4), and see [Behind a proxy](self-host.md#behind-a-proxy).
- **Roll back:** in the service's Events tab, open the previous live deploy and use Rollback (*untested* on this service; it redeploys that deploy's build, so it does not follow `main`). Then land a revert pull request on `main`, or the next push deploys the bad commit again. The database is forward-only: `/readyz` fails if a snapshot or a rollback meets a different schema, so restore a snapshot taken by the older build (step 9). There is no Railway fallback.
