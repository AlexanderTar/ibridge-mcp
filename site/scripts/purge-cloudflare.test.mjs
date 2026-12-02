// Run: node --test site/scripts/purge-cloudflare.test.mjs. fetch is stubbed; nothing here reaches Cloudflare.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { dirname, join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { purge } from "./purge-cloudflare.mjs";

const TOKEN = "cf-secret-token-value";
const json = (body, status = 200) => ({ ok: status < 400, status, json: async () => body });

// A fetch stub that answers by route and records every call.
function stub(routes) {
  const calls = [];
  const fetchImpl = async (url, init = {}) => {
    calls.push({ url, method: init.method ?? "GET", headers: init.headers, body: init.body });
    const key = `${init.method ?? "GET"} ${new URL(url).pathname}${new URL(url).search}`;
    const answer = routes[key];
    if (!answer) throw new Error(`unexpected request ${key}`);
    return answer;
  };
  return { fetchImpl, calls };
}
const lines = [];
const run = (fetchImpl) => purge({ token: TOKEN, fetchImpl, log: (l) => lines.push(l) });
const LOOKUP = "GET /client/v4/zones?name=ibridge.fyi";
const PURGE = "POST /client/v4/zones/z1/purge_cache";

test("a missing zone logs a notice and succeeds without purging", async () => {
  lines.length = 0;
  const { fetchImpl, calls } = stub({ [LOOKUP]: json({ success: true, result: [] }) });
  assert.equal(await run(fetchImpl), "skipped");
  assert.equal(calls.length, 1);
  assert.match(lines.join("\n"), /::notice[^\n]*ibridge\.fyi is not on this Cloudflare account/);
});

test("a pending zone logs a notice and succeeds without purging", async () => {
  lines.length = 0;
  const { fetchImpl, calls } = stub({ [LOOKUP]: json({ success: true, result: [{ id: "z1", name: "ibridge.fyi", status: "pending" }] }) });
  assert.equal(await run(fetchImpl), "skipped");
  assert.equal(calls.length, 1);
  assert.match(lines.join("\n"), /::notice[^\n]*pending/);
});

test("an active zone is purged completely and the token is only sent as a bearer header", async () => {
  lines.length = 0;
  const { fetchImpl, calls } = stub({
    [LOOKUP]: json({ success: true, result: [{ id: "z1", name: "ibridge.fyi", status: "active" }] }),
    [PURGE]: json({ success: true, result: { id: "z1" } }),
  });
  assert.equal(await run(fetchImpl), "purged");
  assert.equal(calls[1].method, "POST");
  assert.deepEqual(JSON.parse(calls[1].body), { purge_everything: true });
  for (const c of calls) assert.equal(c.headers.authorization, `Bearer ${TOKEN}`);
  assert.ok(calls.every((c) => !c.url.includes(TOKEN)));
  assert.ok(!lines.join("\n").includes(TOKEN), "the token must never be logged");
});

test("an active zone whose purge answers success:false fails the job", async () => {
  const { fetchImpl } = stub({
    [LOOKUP]: json({ success: true, result: [{ id: "z1", name: "ibridge.fyi", status: "active" }] }),
    [PURGE]: json({ success: false, errors: [{ code: 1000, message: "not allowed" }] }),
  });
  await assert.rejects(run(fetchImpl), (e) => /not allowed/.test(e.message) && !e.message.includes(TOKEN));
});

test("a failed zone lookup fails the job instead of skipping", async () => {
  const { fetchImpl } = stub({ [LOOKUP]: json({ success: false, errors: [{ code: 9109, message: "Invalid access token" }] }, 403) });
  await assert.rejects(run(fetchImpl), /Invalid access token/);
});

test("the command line refuses to run without a token", () => {
  const script = join(dirname(fileURLToPath(import.meta.url)), "purge-cloudflare.mjs");
  const r = spawnSync(process.execPath, [script], { env: { PATH: process.env.PATH }, encoding: "utf8" });
  assert.equal(r.status, 1);
  assert.match(r.stderr, /CLOUDFLARE_API_TOKEN is not set/);
});
