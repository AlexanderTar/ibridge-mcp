// Clears Cloudflare's cache for ibridge.fyi after a deploy. Run: node site/scripts/purge-cloudflare.mjs
// Reads the CLOUDFLARE_API_TOKEN repo secret (Zone Read + Cache Purge only). The token is only ever sent as a bearer header.
// The zone stays pending until the nameserver switch: a missing or non-active zone is a notice, not a failure.
import { pathToFileURL } from "node:url";

const API = "https://api.cloudflare.com/client/v4";
const ZONE = "ibridge.fyi";

// Cloudflare's own messages carry no secrets, so they are safe to put in an error.
const failure = (what, res, body) => {
  const detail = (body?.errors ?? []).map((e) => e.message).join("; ") || `HTTP ${res.status}`;
  return new Error(`${what}: ${detail}`);
};

export async function purge({ token, fetchImpl = fetch, log = console.log }) {
  const call = async (path, init = {}) => {
    const res = await fetchImpl(`${API}${path}`, { ...init, headers: { authorization: `Bearer ${token}`, "content-type": "application/json" } });
    return [res, await res.json().catch(() => null)];
  };

  const [res, body] = await call(`/zones?name=${ZONE}`);
  if (!res.ok || body?.success !== true) throw failure("Cloudflare zone lookup failed", res, body);
  const zone = body.result.find((z) => z.name === ZONE);
  if (!zone) {
    log(`::notice title=Cloudflare purge skipped::${ZONE} is not on this Cloudflare account yet.`);
    return "skipped";
  }
  if (zone.status !== "active") {
    log(`::notice title=Cloudflare purge skipped::the ${ZONE} zone is ${zone.status}, not active, until the nameserver switch.`);
    return "skipped";
  }

  const [purged, result] = await call(`/zones/${zone.id}/purge_cache`, { method: "POST", body: JSON.stringify({ purge_everything: true }) });
  if (!purged.ok || result?.success !== true) throw failure("Cloudflare cache purge failed", purged, result);
  log(`Purged the Cloudflare cache for ${ZONE}.`);
  return "purged";
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? "").href) {
  const token = process.env.CLOUDFLARE_API_TOKEN;
  if (!token) {
    console.error("CLOUDFLARE_API_TOKEN is not set");
    process.exit(1);
  }
  purge({ token }).catch((e) => {
    console.error(e.message);
    process.exit(1);
  });
}
