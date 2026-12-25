# iBridge site

The product site at https://ibridge.fyi: static files in `public/`, no build step.

## Hosting: GitHub Pages

`.github/workflows/pages.yml` publishes `site/public` on every push to `main` that touches `site/**` (and on manual runs). It runs `node site/scripts/check.mjs` first and deploys only if that passes. `public/CNAME` holds the custom domain `ibridge.fyi`; keep it, or Pages drops the domain on the next deploy. The domain is registered at Vercel, but its DNS is a Cloudflare zone on the personal account; the apex and `www` point at GitHub Pages through the Cloudflare proxy, while `mcp` (the hosted server on Render, see `docs/deploy-render.md`) stays DNS-only. The site itself is not on Vercel.

After a successful deploy the workflow runs `node site/scripts/purge-cloudflare.mjs`, which clears Cloudflare's cache for `ibridge.fyi` with the `CLOUDFLARE_API_TOKEN` repo secret (Zone Read and Cache Purge only). It looks the zone up by name; a missing or not yet active zone (it stays pending until the nameserver switch) logs a notice and passes, and an active zone whose purge fails fails the job. Its tests (`node --test site/scripts/purge-cloudflare.test.mjs`, fetch stubbed) run in the check job. Never print the token. The purge runs in the deploy job after `deploy-pages`, so a red deploy job after a green `deploy-pages` step means the site is live and only the cache purge failed (check the token and the zone).

Pages behaviour the site relies on:

- `/privacy` and `/terms` are served from `privacy.html` and `terms.html`. Link to the extension-less paths.
- A trailing slash is not redirected: `/privacy/` and `/terms/` answer 404 (Vercel used to redirect them). Internal links never use one.
- Unknown paths get `404.html` with status 404, at any depth, so `404.html` uses root-absolute asset paths (`/assets/...`).
- Pages cannot send custom headers. The Content-Security-Policy is a `<meta http-equiv="Content-Security-Policy">` tag in every HTML page, placed before any script, link or image, together with `<meta name="referrer" content="strict-origin-when-cross-origin">`. A meta CSP ignores `frame-ancestors` and `report-*`, so the site cannot forbid framing. Keep the policy identical on all four pages. The other headers the old Vercel config sent (HSTS, nosniff, Permissions-Policy, X-Frame-Options, Cache-Control) are no longer set by the site; Pages decides them.
- SVG files carry no CSP (their inline style needs none).

## Checks

```
cd site && npm ci && node scripts/check.mjs
```

The check covers page copy, links, metadata, the meta CSP on every page, `CNAME`, the Pages workflow, and a rendered pass (axe, layout, console and CSP violations) against a local server that mimics Pages (`/privacy` → `privacy.html`, `404.html` for unknown paths). It needs Chrome (`CHROME_PATH` to override).

Design files in `design/` are the source for `public/assets/`; run `node scripts/sync-design.mjs` after changing them. That includes the font, `outfit.woff2`: the check fails when a page uses a character it lacks (see `design/README.md`, Typeface). The server's copies in `crates/ibridge-hosted/assets/design/` are copied by hand; a test there fails when one drifts.

## Crawl files, JSON-LD and the effective date

- `public/robots.txt`, `sitemap.xml` and `llms.txt` list the three pages (`/`, `/privacy`, `/terms`). Add a page to the sitemap and `llms.txt` when you add one; `check.mjs` pins all three files and every URL in them.
- The homepage carries a JSON-LD `@graph` (SoftwareApplication with three Offers, SoftwareSourceCode). It is a data block, so the CSP stays `script-src 'self'`. `check.mjs` compares the Offer prices with the visible prices: change both together.
- `privacy.html` and `terms.html` show "Effective <date>", the date of the last change to the legal wording. Update the date in both pages and in `EFFECTIVE` in `check.mjs` when the wording changes (not for link or markup changes).
- The footer's "Listed on" row links crates.io, the MCP Registry and Glama; each URL is in `ALLOWED_EXTERNAL` by name.
