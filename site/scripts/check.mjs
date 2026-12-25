// Checks for the iBridge marketing site. Run: node site/scripts/check.mjs
// Static checks read site/public; each section reports its own failures.
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { createServer } from "node:http";
import { dirname, extname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";

const SITE = join(dirname(fileURLToPath(import.meta.url)), "..");
const PUBLIC = join(SITE, "public");
const failures = [];
const fail = (msg) => failures.push(msg);
const assert = (cond, msg) => { if (!cond) fail(msg); };

const read = (p) => (existsSync(p) ? readFileSync(p, "utf8") : "");
const walk = (dir) => !existsSync(dir) ? [] : readdirSync(dir).flatMap((n) => {
  const p = join(dir, n);
  return statSync(p).isDirectory() ? walk(p) : [p];
});

// Visible text: drop script/style/svg, tags become nothing (inline) or a space (block).
const BLOCK = /<\/?(p|div|li|ul|ol|h[1-6]|section|header|footer|nav|main|details|summary|figure|figcaption|br|button|a|time|label)\b[^>]*>/gi;
function visibleText(html) {
  return html
    .replace(/<(script|style|svg)\b[\s\S]*?<\/\1>/gi, " ")
    .replace(/<!--[\s\S]*?-->/g, " ")
    .replace(/<wbr\s*\/?>/gi, "")
    .replace(BLOCK, " ")
    .replace(/<[^>]+>/g, "")
    .replace(/&nbsp;/g, " ").replace(/&amp;/g, "&").replace(/&lt;/g, "<").replace(/&gt;/g, ">")
    .replace(/&quot;/g, '"').replace(/&#39;|&apos;/g, "'").replace(/&rarr;/g, "→")
    .replace(/\s+/g, " ").trim();
}
// Copy is compared ignoring spacing and quote style; curly quotes are checked separately.
const squash = (s) => s.replace(/[‘’]/g, "'").replace(/[“”]/g, '"').replace(/\s+/g, "");
// Visible prose (not code, which keeps its identifiers as typed) uses curly quotes and apostrophes.
function assertCurly(name, html) {
  const prose = visibleText(html.replace(/<code\b[^>]*>[\s\S]*?<\/code>/gi, " "));
  for (const m of prose.matchAll(/['"]/g)) fail(`${name}: straight quote in visible text near "${prose.slice(Math.max(0, m.index - 15), m.index + 15)}"`);
}

// ---------- Unit 1: page copy, naming, links ----------
const CONNECTOR = "https://mcp.ibridge.fyi/mcp";
const GITHUB = "https://github.com/AlexanderTar/ibridge-mcp";
const ACCOUNT = "https://mcp.ibridge.fyi/account";
const CRATES = "https://crates.io/crates/ibridge";
// The registry's HTML home page, filtered to this server (the /v0 API URLs return raw JSON, not a page).
const REGISTRY = "https://registry.modelcontextprotocol.io/?q=io.github.AlexanderTar/ibridge";
const LICENSE_URL = "https://www.apache.org/licenses/LICENSE-2.0";
const GLAMA = "https://glama.ai/mcp/servers/AlexanderTar/ibridge-mcp";
const SECURITY_MODEL = `${GITHUB}/blob/main/docs/security-model.md`;
// Primary source for the ChatGPT answer: OpenAI's release notes, entry "October 27, 2026: iCloud Mail and Calendar plugins in ChatGPT" (read 2026-12-01).
const OPENAI_NOTES = "https://help.openai.com/en/articles/6825453-chatgpt-release-notes";
// Links to other sites. Privacy and Terms are pages of this site (/privacy, /terms), not links to mcp.ibridge.fyi.
const ALLOWED_EXTERNAL = new Set([
  CONNECTOR, ACCOUNT, GITHUB,
  SECURITY_MODEL, OPENAI_NOTES,
  "https://support.apple.com/102654",
  "https://schema.org", // the JSON-LD @context: a vocabulary name, never fetched
  // The "Listed on" row: each URL was fetched and resolves (crates.io API, registry search page, Glama page) on 2026-11-27.
  CRATES, REGISTRY, GLAMA,
  LICENSE_URL, // JSON-LD license, the full Apache-2.0 text
]);
const LOCAL_PAGES = ["/privacy", "/terms"];
// A local href names a shipped file, the way GitHub Pages serves it (/privacy serves privacy.html).
const resolvesLocally = (href) => {
  const path = href.split("#")[0].replace(/^\//, "");
  return path === "" || existsSync(join(PUBLIC, path)) || existsSync(join(PUBLIC, `${path}.html`));
};
// GEO I2: the title and the h1 say what iBridge is, and the definition sentence leads the page.
const HOME_TITLE = "iBridge · iCloud MCP server and connector for Claude";
const H1 = "An iCloud MCP server for your AI assistant.";
const DEFINITION = "iBridge is an open-source MCP server for iCloud Mail, Calendar and Contacts.";
// Facts from README.md (tools, protocols, app-specific password, read-only mode, cargo install). Each row is pinned by its label and text.
const FACTS = [
  ["Tools", ["Mail: list mailboxes, search, read messages and attachments, create drafts, send, unsubscribe, move and set flags.",
    "Calendar: list calendars, search and read events, create, update and delete them.",
    "Contacts: search and read contacts, create, update and delete them.",
    "An account status tool reports which services are reachable."]],
  ["Protocols", ["iBridge talks to iCloud over IMAP, SMTP, CalDAV and CardDAV."]],
  ["Sign-in", ["An app-specific password from your Apple Account. Your Apple ID password is never used."]],
  ["Read-only mode", ["Run ibridge serve --stdio --read-only and every tool that changes anything is hidden and rejected. Drop the flag once you trust the setup."]],
  ["Install", ["cargo install ibridge. You need Rust 1.98 or newer. There are no prebuilt binaries, so it builds with Rust."]],
];
const FACT_CODE = ["ibridge serve --stdio --read-only", "cargo install ibridge"];
// GEO I2: the FAQ, in page order. Answers come from README.md and docs/security-model.md, except the ChatGPT answer (OpenAI release notes, 2026-10-27)
// and the cancel answer (this site's terms). The user approved this wording on 2026-12-01. Each entry: question, answer paragraphs, links the answer must carry.
const FAQ = [
  ["Is iBridge made by Apple?", ["No. It's an independent, unofficial service."], []],
  ["Which assistants can use it?", ["Claude, ChatGPT, Grok, Muse and any assistant that supports MCP connectors."], []],
  ["Which password do I give it?", ["An app-specific password from your Apple Account, never your main one."], []],
  ["Is iBridge safe to use with my iCloud account?", [
    "iBridge never uses your Apple ID password. You give it an app-specific password, which you can revoke at account.apple.com. It stores that password encrypted with AES-256-GCM, under a key that exists only in the token your assistant holds, so a copy of its database can't reveal it. The limit: the server sees the password while you sign in and while a request runs, so connect only to a server whose operator you trust, or run iBridge yourself.",
    "Read the security model."], [SECURITY_MODEL]],
  ["What can iBridge see in my iCloud?", [
    "While a request runs, iBridge reads the mail, events and contacts that request asks for and passes them to your assistant, along with any attachment you ask for. It doesn't store mail, calendars or contacts, and it sends no analytics. It contacts only iCloud; Apple, Google and Stripe for sign-in and billing; the web address a connecting app gives to identify itself; and a sender's own address when you unsubscribe with one click.",
    "Text in mail, events and contacts arrives with hidden characters and hidden HTML removed, but a model can still be misled by visible text. In read-only mode every tool that changes anything is hidden and rejected."], []],
  ["How much does it cost?", ["US$1.99/month or US$19.99/year. Running it yourself is free."], []],
  ["How do I cancel?", ["Open your account page and choose Manage billing. A cancellation takes effect at the end of the period you've paid for, and you keep access until then. Running iBridge yourself has no subscription."], [ACCOUNT]],
  ["Can I run it myself?", ["Yes. It's open source. Run it in Claude Desktop or Claude Code, or self-host it with Docker."], []],
  ["Doesn't ChatGPT already have its own iCloud plugins?", [
    "Yes. OpenAI added iCloud Mail and Calendar plugins to ChatGPT on 27 October 2026, on all ChatGPT plans on the web, the desktop app and iOS. iBridge is a separate MCP server that covers Mail, Calendar and Contacts and works with Claude and other MCP assistants.",
    "Source: OpenAI release notes, 27 October 2026."], [OPENAI_NOTES]],
];
const REQUIRED_COPY = [
  "How it works", "Pricing", "FAQ", "GitHub", "Connect",
  H1, DEFINITION, "It lets Claude and other AI assistants read and manage them.",
  "Facts", "What the iCloud MCP server does", ...FACTS.flatMap(([label, rows]) => [label, ...rows]),
  "Run it for free", CONNECTOR,
  "From US$1.99/month. Open source and free to run yourself.",
  "Try asking",
  "What's on my calendar tomorrow?", "Find the invoice Anna sent last week", "Move my 3pm to Friday", "What's Sam's phone number?",
  "What it connects", "Your mail, calendar and contacts. One connector.",
  "Mail", "Search, read, sort and send email.",
  "Calendar", "See what's coming up and plan events.",
  "Contacts", "Look people up and keep details current.",
  "Example prompts",
  "Find the emails from my building manager about the boiler repair this month, and summarise them.",
  "Open the latest invoice from Northwind Design and tell me the total and the due date.",
  "Reply to the school's email about the museum trip and say Maya can go on Friday.",
  "Email bookclub@example.com to ask who can host in March. Show me the draft first.",
  "What's on my calendar next week, and when am I free on Thursday afternoon?",
  "Book a kickoff on Monday at 2pm and invite jordan@example.com and priya@example.com.",
  "What's Jordan Lee's mobile number, and which company does Jordan work for?",
  "Change Priya Shah's work email to priya.shah@example.org.",
  "Connect in four steps",
  "Add the connector.", "In Claude, open Settings → Connectors, add a custom connector and paste the address.",
  "Sign in with Apple.", "Choose a plan.", "US$1.99/month or US$19.99/year.",
  "Connect iCloud.", "Enter your iCloud address and an app-specific password.",
  "Using Claude Code?", "claude mcp add --transport http ibridge https://mcp.ibridge.fyi/mcp",
  "Ready to go, or run it yourself.",
  "Nothing to install", "Works in Claude and other assistants", "Cancel any time",
  "Open source", "Free", "Apache-2.0", "Claude Desktop", "Claude Code", "Docker", "View on GitHub",
  ...FAQ.flatMap(([q, answer]) => [q, ...answer]),
  "Privacy", "Terms", "Account",
  "iBridge is an unofficial service. It is not affiliated with or endorsed by Apple. iCloud is a trademark of Apple Inc.",
];
// ChatGPT, read-only mode and the security model are no longer banned: the GEO plan (I2) puts them on the homepage.
const BANNED = [
  /reminders?/i, /\btax\b/i, /full access/i, /\bhosted\b/i,
  /main apple id password/i, /change or delete/i,
];

function checkPage() {
  const indexPath = join(PUBLIC, "index.html");
  const html = read(indexPath);
  if (!html) return fail("site/public/index.html is missing");
  const text = visibleText(html);
  const flat = squash(text);

  for (const copy of REQUIRED_COPY) assert(flat.includes(squash(copy)), `copy missing: "${copy}"`);
  for (const re of BANNED) assert(!re.test(text), `banned text present: ${re}`);

  // Brand: capital B in visible text, titles and alt text; lowercase only as identifiers.
  const code = [...html.matchAll(/<code\b[^>]*>[\s\S]*?<\/code>/gi)].map((m) => m[0]);
  const prose = visibleText(html.replace(/<code\b[^>]*>[\s\S]*?<\/code>/gi, " "));
  assert(!/\bibridge\b/.test(prose), "lowercase 'ibridge' in visible text outside code");
  const attrText = [...html.matchAll(/\b(?:alt|title|aria-label|content)="([^"]*)"/gi)].map((m) => m[1]).join(" ");
  assert(!/\bibridge\b/.test(attrText.replace(/https?:\/\/\S+/g, "")), "lowercase 'ibridge' in an alt, title, aria-label or meta content");
  assert(/<title>[^<]*iBridge[^<]*<\/title>/.test(html), "page title must name iBridge");
  assert(code.length >= 3, "expected connector box, step box and Claude Code box");

  // GEO I2: title, h1 and the definition sentence; the facts block and its code.
  const h1 = (html.match(/<h1\b[^>]*>([\s\S]*?)<\/h1>/) || [])[1] ?? "";
  assert(squash(visibleText(h1)) === squash(H1), `h1 must read "${H1}" (reads "${visibleText(h1)}")`);
  assert(/MCP server/.test(visibleText(h1)) && /MCP server/.test((html.match(/<title>([^<]*)<\/title>/) || [])[1] ?? ""), "title and h1 must both say MCP server");
  const lede = (html.match(/<p class="lede">([\s\S]*?)<\/p>/) || [])[1] ?? "";
  assert(visibleText(lede).startsWith(DEFINITION), `the lede must open with the definition sentence "${DEFINITION}"`);
  assert(html.indexOf("</h1>") < html.indexOf('<p class="lede">') && html.indexOf('<p class="lede">') < html.indexOf('class="btn-row"'), "the definition must come right after the h1, before the buttons");
  const facts = (html.match(/<section\b[^>]*id="facts"[\s\S]*?<\/section>/) || [""])[0];
  assert(facts !== "", "missing the #facts section");
  const rows = [...facts.matchAll(/<dt>([\s\S]*?)<\/dt>\s*<dd>([\s\S]*?)<\/dd>/g)].map((m) => [visibleText(m[1]), squash(visibleText(m[2]))]);
  assert(rows.length === FACTS.length, `the facts list needs ${FACTS.length} rows (found ${rows.length})`);
  FACTS.forEach(([label, want], i) => assert(rows[i]?.[0] === label && rows[i][1] === squash(want.join(" ")), `facts row ${i + 1} must read "${label}": ${want.join(" ")}`));
  const factCode = [...facts.matchAll(/<code>([\s\S]*?)<\/code>/g)].map((m) => m[1].replace(/<[^>]+>/g, ""));
  assert(JSON.stringify(factCode) === JSON.stringify(FACT_CODE), `facts code must be ${JSON.stringify(FACT_CODE)} (found ${JSON.stringify(factCode)})`);
  // GEO I2 unit 2: the FAQ is exactly these questions in this order, each answer matching, with the links the answer needs.
  const faqSection = (html.match(/<section\b[^>]*id="faq"[\s\S]*?<\/section>/) || [""])[0];
  const faqItems = [...faqSection.matchAll(/<details>\s*<summary>([\s\S]*?)<\/summary>\s*<div class="answer">([\s\S]*?)<\/div>\s*<\/details>/g)];
  assert(faqItems.length === FAQ.length, `the FAQ needs ${FAQ.length} questions (found ${faqItems.length})`);
  FAQ.forEach(([q, answer, links], i) => {
    const got = faqItems[i];
    assert(got && squash(visibleText(got[1])) === squash(q), `FAQ ${i + 1} must ask "${q}" (asks "${got ? visibleText(got[1]) : "nothing"}")`);
    assert(got && squash(visibleText(got[2])) === squash(answer.join(" ")), `FAQ "${q}": the answer must read "${answer.join(" ")}"`);
    for (const href of links) assert(got && got[2].includes(`href="${href}"`), `FAQ "${q}": the answer must link ${href}`);
  });
  assert(!/GrokBot/.test(text), "GrokBot is named Grok");
  assert(html.indexOf('id="pricing"') < html.indexOf('id="facts"') && html.indexOf('id="facts"') < html.indexOf('id="faq"'), "the facts section sits between pricing and the FAQ");

  // Copy buttons: icon buttons with an accessible "Copy" label, one per copy box.
  const boxes = [...html.matchAll(/<(?:div|span)\b[^>]*class="copy-box"[^>]*>[\s\S]*?<\/button>/gi)].map((m) => m[0]);
  assert(boxes.length === 3, `expected 3 copy boxes, found ${boxes.length}`);
  for (const b of boxes) assert(/<button\b[^>]*aria-label="Copy"[^>]*>\s*<svg/.test(b), "copy box button needs aria-label=\"Copy\" and an icon");
  for (const b of boxes) assert(/<(?:div|span)\b[^>]*role="group"/.test(b) && /<(?:div|span)\b[^>]*aria-label="[^"]+"/.test(b), "copy box needs role=\"group\" and an aria-label naming what it copies");
  assertCurly("index", html);
  for (const b of boxes) assert(!/copy-done|>\s*Copied\s*</.test(b), "copy button must show only the tick icon, with no visible 'Copied' word");
  assert(html.includes("assets/copy.js"), "page must load assets/copy.js");

  // Prices exactly.
  assert(!/US\$\s*1\.99(?!\/month|<small>\/month)/.test(html.replace(/<small>\/month<\/small>/g, "/month")), "price US$1.99 not followed by /month");
  assert(!/\$\s?\d/.test(text.replace(/US\$\d/g, "")), "price not written as US$");

  // Links: hrefs are anchors that exist, files that exist, or allow-listed addresses.
  const ids = new Set([...html.matchAll(/\bid="([^"]+)"/g)].map((m) => m[1]));
  const hrefs = [...html.matchAll(/<a\b[^>]*\bhref="([^"]*)"/g)].map((m) => m[1]);
  for (const href of hrefs) {
    if (href.startsWith("#")) assert(ids.has(href.slice(1)), `anchor ${href} has no target`);
    else if (/^https?:/.test(href)) assert(ALLOWED_EXTERNAL.has(href), `unapproved external link ${href}`);
    else if (!href.startsWith("mailto:")) assert(resolvesLocally(href), `local link ${href} does not resolve`);
  }
  for (const want of [ACCOUNT, GITHUB, ...LOCAL_PAGES]) assert(hrefs.includes(want), `link missing: ${want}`);
  // The footer and the FAQ both link to the site's own privacy and terms pages.
  const footer = (html.match(/<footer\b[\s\S]*?<\/footer>/) || [""])[0];
  const faq = (html.match(/<section\b[^>]*id="faq"[\s\S]*?<\/section>/) || [""])[0];
  for (const [name, area] of [["footer", footer], ["FAQ", faq]]) for (const p of LOCAL_PAGES) assert(area.includes(`href="${p}"`), `${name} must link to ${p}`);
  // Round 2: links to another site open in a new tab with rel="noopener noreferrer"; in-page and same-site links do not.
  for (const [tag, href] of [...html.matchAll(/<a\b[^>]*\bhref="([^"]*)"[^>]*>/g)].map((m) => [m[0], m[1]])) {
    const external = /^https?:/.test(href);
    assert(external === /\btarget="_blank"/.test(tag), `${href}: target="_blank" belongs on links to other sites only`);
    assert(external === /\brel="noopener noreferrer"/.test(tag), `${href}: rel="noopener noreferrer" belongs on links to other sites only`);
  }
  const connectHrefs = [...html.matchAll(/<a\b[^>]*class="[^"]*btn[^"]*"[^>]*href="([^"]*)"[^>]*>\s*Connect\s*</g)].map((m) => m[1]);
  assert(connectHrefs.length >= 1 && connectHrefs.every((h) => h === "#how"), "Connect buttons must go to #how");

  // No external requests from any shipped file (html, css, js, svg), apart from the allow-list and the SVG namespace.
  for (const file of walk(PUBLIC).filter((f) => /\.(html|css|js|mjs|svg|json)$/.test(f))) {
    const src = read(file).replace(/https?:\/\/www\.w3\.org\/\d+\/svg/g, "").replace(/https?:\/\/www\.w3\.org\/1999\/xlink/g, "");
    for (const [url] of src.matchAll(/https?:\/\/[^\s"'<>)\\]+/g)) {
      const clean = url.replace(/[.,]+$/, "");
      // Absolute URLs of this site (canonical, og:image) are metadata, not requests; they must name a shipped file.
      if (clean.startsWith("https://ibridge.fyi/")) {
        const path = clean.slice("https://ibridge.fyi/".length);
        assert(resolvesLocally(path || "index.html"), `${relative(SITE, file)}: ${clean} names no shipped file`);
      } else assert(ALLOWED_EXTERNAL.has(clean), `${relative(SITE, file)}: external URL ${clean}`);
    }
    assert(!/@import|url\(\s*["']?\/\//.test(src), `${relative(SITE, file)}: @import or protocol-relative url`);
  }
  for (const m of html.matchAll(/<(?:script|link(?![^>]*rel="canonical")|img|iframe)\b[^>]*\b(?:src|href)="([^"]*)"/g)) {
    assert(!/^(?:https?:)?\/\//.test(m[1]) || ALLOWED_EXTERNAL.has(m[1]), `external resource ${m[1]}`);
  }
  for (const m of html.matchAll(/<(?:script|img|link)\b[^>]*\b(?:src|href)="(?!https?:|#|mailto:)([^"]*)"/g)) {
    assert(existsSync(join(PUBLIC, m[1].replace(/^\//, ""))), `missing file ${m[1]}`);
  }

  // Design tokens and components are the shipped ones, byte for byte.
  for (const f of ["tokens.css", "components.css", "copy.js", "tick.svg", "outfit.woff2", "OFL-Outfit.txt"]) {
    const bytes = (p) => (existsSync(p) ? readFileSync(p) : Buffer.alloc(0));
    assert(bytes(join(PUBLIC, "assets", f)).equals(bytes(join(SITE, "design", f))) && bytes(join(SITE, "design", f)).length > 0,
      `public/assets/${f} drifted from site/design/${f} (run node site/scripts/sync-design.mjs)`);
  }
}

checkPage();

// ---------- GEO I1 unit 1: JSON-LD on the homepage ----------
// The block is data (type application/ld+json), so the CSP keeps script-src 'self'; the rendered pass below records no violation for it.
const SITE_URL = "https://ibridge.fyi";
const SCHEMA_ORG = "https://schema.org";
function checkJsonLd() {
  const html = read(join(PUBLIC, "index.html"));
  const blocks = [...html.matchAll(/<script\b[^>]*\btype="application\/ld\+json"[^>]*>([\s\S]*?)<\/script>/gi)].map((m) => m[1]);
  assert(blocks.length === 1, `index.html: expected exactly one JSON-LD block, found ${blocks.length}`);
  let data;
  try { data = JSON.parse(blocks[0] ?? ""); } catch (e) { return fail(`index.html: JSON-LD is not valid JSON (${e.message})`); }
  assert(data["@context"] === SCHEMA_ORG, `JSON-LD @context must be ${SCHEMA_ORG}`);
  const graph = data["@graph"] ?? [];
  const app = graph.find((n) => n["@type"] === "SoftwareApplication");
  const source = graph.find((n) => n["@type"] === "SoftwareSourceCode");
  if (!app) return fail("JSON-LD: SoftwareApplication node missing");
  assert(app["@id"] === `${SITE_URL}/#software` && app.name === "iBridge" && app.url === `${SITE_URL}/`, "JSON-LD: SoftwareApplication @id, name and url");
  assert(app.description === "iBridge lets Claude and other AI assistants read and manage your iCloud Mail, Calendar and Contacts.", "JSON-LD: description must equal the page description");
  assert(app.applicationCategory === "UtilitiesApplication" && app.operatingSystem === "Any", "JSON-LD: applicationCategory UtilitiesApplication and operatingSystem Any");
  assert(app.license === LICENSE_URL, "JSON-LD: license must be the Apache-2.0 license URL, as the page says Apache-2.0");
  // Offers: prices equal the visible prices. Monthly and yearly come from the pricing card, free from the open-source card.
  const visible = visibleText(html);
  const shown = Object.fromEntries([...visible.matchAll(/US\$(\d+\.\d{2})\/(month|year)/g)].map((m) => [m[2], m[1]]));
  assert(shown.month === "1.99" && shown.year === "19.99", `visible prices changed: ${JSON.stringify(shown)}`);
  assert(/Open source Free /.test(visible), "visible text must show the open-source card as Free");
  const offers = app.offers ?? [];
  assert(offers.length === 3 && offers.every((o) => o["@type"] === "Offer" && o.priceCurrency === "USD"), "JSON-LD: three Offers in USD");
  const byName = Object.fromEntries(offers.map((o) => [o.name, o]));
  assert(byName["Monthly"]?.price === shown.month, `JSON-LD: Monthly price must equal the visible US$${shown.month}`);
  assert(byName["Yearly"]?.price === shown.year, `JSON-LD: Yearly price must equal the visible US$${shown.year}`);
  assert(byName["Self-hosted"]?.price === "0", "JSON-LD: Self-hosted price must be 0, matching the visible Free");
  assert(offers.every((o) => o.url === `${SITE_URL}/#pricing`), "JSON-LD: every Offer links to the pricing section");
  assert(source?.["@id"] === `${SITE_URL}/#source` && source.codeRepository === GITHUB && source.programmingLanguage === "Rust" && source.license === LICENSE_URL && source.targetProduct?.["@id"] === app["@id"],
    "JSON-LD: SoftwareSourceCode must name the repository, Rust, the Apache-2.0 license URL and point at the application");
}

checkJsonLd();

// ---------- Round 2: /privacy and /terms are pages of this site ----------
// Text is the hosted iBridge instance's policy with billing and Sign in with Apple on (crates/ibridge-hosted/templates).
// The operator, from the Companies House register (company 16803435), named in both pages and in every footer.
const OPERATOR = "Endurance Intelligence Ltd";
const COMPANY_LINE = "Endurance Intelligence Ltd, registered in England and Wales, company number 16803435. Registered office: 3rd Floor, 86-90 Paul Street, London, England, EC2A 4NE.";
const CONTACT = { privacy: "privacy@ibridge.fyi", terms: "support@ibridge.fyi" };
const LEGAL = {
  privacy: ["Privacy policy", "iBridge is unofficial and not affiliated with Apple", "What we store", "Revoke the password at Apple", "How long we keep things", "Who else is involved", "Your choices and contact",
    "If you sign in with Apple", "Your plan: your Stripe customer and subscription ids", "Google, through Firebase Authentication",
    "Stripe is the seller of record", "end your subscription at Stripe", "We do not store the content of your mail, calendar or contacts",
    "Who we are", `${OPERATOR} is the data controller`, "Where your data is stored", "Requests from public authorities", "only where the law requires us to", "disclose only the minimum data needed to comply", "hosted by Render in the United States", "UK Extension to the EU–US Data Privacy Framework", "UK Addendum", "company number 16803435", CONTACT.privacy],
  terms: ["Terms of use", "iBridge is an unofficial service", "It is not affiliated with Apple or endorsed by Apple", "Your account and Apple's terms",
    "What you are responsible for", "Subscription and payment", "US$1.99/month or US$19.99/year", "renews automatically", "Cancelling",
    "end of the period you have paid for", "Stripe, which is the seller of record", "A failed payment", "Fair use", "No warranty",
    "Suspension and deletion", "Changes and contact", `iBridge is provided by ${OPERATOR}`, `agreement between you and ${OPERATOR}`, "company number 16803435", CONTACT.terms],
};
const LEGAL_BANNED = [/reminders?/i, /chatgpt/i, /sealed/i, /read-only/i, /read only/i, /unless you chose/i, /\{\{|\{%/, /operator of this service has not published/i,
  // User 2026-11-18: no risk or decryption sections, no domain names in the legal text.
  /risk remains/i, /cannot decrypt your password from storage/i, /whoever controls/i, /moments when we can still see/i,
  /mcp\.ibridge\.fyi/i, /appleid\.apple\.com/i, /googleapis\.com/i, /api\.stripe\.com/i];

function checkLegal() {
  for (const [name, required] of Object.entries(LEGAL)) {
    const file = join(PUBLIC, `${name}.html`);
    const html = read(file);
    if (!html) { fail(`site/public/${name}.html is missing`); continue; }
    const text = visibleText(html);
    const flat = squash(text);
    for (const copy of required) assert(flat.includes(squash(copy)), `${name}: copy missing: "${copy}"`);
    assertCurly(name, html);
    for (const re of LEGAL_BANNED) assert(!re.test(text), `${name}: banned text present: ${re}`);
    // Code and email addresses are identifiers, so they keep lowercase ibridge.
    const proseOnly = html.replace(/<code\b[^>]*>[\s\S]*?<\/code>/gi, " ").replace(/<a\b[^>]*href="mailto:[^"]*"[^>]*>[^<]*<\/a>/gi, " ");
    assert(!/\bibridge\b/.test(visibleText(proseOnly)), `${name}: lowercase 'ibridge' in visible text outside code and email addresses`);
    assert(new RegExp(`<title>[^<]*iBridge[^<]*</title>`).test(html), `${name}: title must name iBridge`);
    assert(/<h1\b/.test(html) && html.includes("assets/components.css") && html.includes("assets/tokens.css"), `${name}: needs an h1 and the design system styles`);
    assert(!/<style\b|\sstyle="/i.test(html), `${name}: no inline styles (the CSP allows only 'self')`);
    assert(html.includes(`href="mailto:${CONTACT[name]}"`), `${name}: contact must be a mailto link to ${CONTACT[name]}`);
    for (const addr of html.match(/mailto:[^"]+/g) || []) assert(addr === `mailto:${CONTACT[name]}`, `${name}: every mailto link must go to ${CONTACT[name]}, not ${addr}`);
    assert(/<footer\b[\s\S]*href="\/privacy"[\s\S]*href="\/terms"/.test(html), `${name}: footer must link to /privacy and /terms`);
    const ids = new Set([...html.matchAll(/\bid="([^"]+)"/g)].map((m) => m[1]));
    for (const [tag, href] of [...html.matchAll(/<a\b[^>]*\bhref="([^"]*)"[^>]*>/g)].map((m) => [m[0], m[1]])) {
      const external = /^https?:/.test(href);
      if (external) assert(ALLOWED_EXTERNAL.has(href), `${name}: unapproved external link ${href}`);
      else if (href.startsWith("#")) assert(ids.has(href.slice(1)), `${name}: anchor ${href} has no target`);
      else if (!href.startsWith("mailto:")) assert(resolvesLocally(href), `${name}: local link ${href} does not resolve`);
      assert(external === /\btarget="_blank"/.test(tag) && external === /\brel="noopener noreferrer"/.test(tag), `${name}: ${href} must open in a new tab with rel="noopener noreferrer" only when it leaves the site`);
    }
  }
}

checkLegal();

// Every page with a footer carries the company line: registered name, number and office.
function checkCompanyLine() {
  for (const name of ["index", "privacy", "terms"]) {
    const footer = (read(join(PUBLIC, `${name}.html`)).match(/<footer\b[\s\S]*?<\/footer>/) || [""])[0];
    assert(squash(visibleText(footer)).includes(squash(COMPANY_LINE)), `${name}: footer must carry the company line`);
  }
}

checkCompanyLine();

const metaContent = (html, attr, name) => (html.match(new RegExp(`<meta\\b[^>]*\\b${attr}="${name}"[^>]*\\bcontent="([^"]*)"`, "i")) || [])[1] ?? "";

// ---------- GEO I1 unit 2: Open Graph tags and the effective date on /privacy and /terms ----------
// Effective is the date of the last change to the legal text: a72dc5f (2026-11-18) dropped the risk sections and domain names;
// later commits touched only the repo links and the meta CSP; 2026-12-04 named Endurance Intelligence Ltd as operator and its contacts.
// Update both fields whenever the policy or terms wording changes.
const EFFECTIVE = { iso: "2026-12-04", shown: "4 December 2026" };
const LEGAL_META = {
  privacy: { title: "Privacy policy · iBridge", description: "How iBridge handles your data: what it stores, what it can and cannot see, and how to delete it." },
  terms: { title: "Terms of use · iBridge", description: "The terms for using iBridge: your account, subscription and payment, fair use and what iBridge does not promise." },
};
function checkLegalMeta() {
  for (const [name, want] of Object.entries(LEGAL_META)) {
    const html = read(join(PUBLIC, `${name}.html`));
    const url = `${SITE_URL}/${name}`;
    const og = (prop) => metaContent(html, "property", prop);
    assert((html.match(/<title>([^<]*)<\/title>/) || [])[1] === want.title, `${name}: title must be "${want.title}"`);
    assert(metaContent(html, "name", "description") === want.description, `${name}: meta description`);
    assert((html.match(/<link\b[^>]*rel="canonical"[^>]*href="([^"]*)"/) || [])[1] === url, `${name}: canonical must be ${url}`);
    assert(og("og:type") === "website" && og("og:site_name") === "iBridge", `${name}: og:type website and og:site_name iBridge`);
    assert(og("og:url") === url, `${name}: og:url must be ${url}`);
    assert(og("og:title") === want.title, `${name}: og:title must equal the title`);
    assert(og("og:description") === want.description, `${name}: og:description must equal the description`);
    assert(og("og:image") === `${SITE_URL}/og.png` && og("og:image:width") === "1200" && og("og:image:height") === "630", `${name}: og:image, width and height`);
    assert(/iBridge/.test(og("og:image:alt")), `${name}: og:image:alt must name iBridge`);
    assert(metaContent(html, "name", "twitter:card") === "summary_large_image", `${name}: twitter:card`);
    assert(metaContent(html, "name", "twitter:title") === want.title && metaContent(html, "name", "twitter:description") === want.description, `${name}: twitter:title and twitter:description`);
    assert(metaContent(html, "name", "twitter:image") === `${SITE_URL}/og.png`, `${name}: twitter:image`);
    // The visible date sits in the page head, under the heading, as a <time> element.
    const head = (html.match(/<header\b[^>]*class="[^"]*legal-head[^"]*"[\s\S]*?<\/header>/) || [""])[0];
    assert(new RegExp(`<time datetime="${EFFECTIVE.iso}">${EFFECTIVE.shown}</time>`).test(head), `${name}: the page head must show <time datetime="${EFFECTIVE.iso}">${EFFECTIVE.shown}</time>`);
    assert(visibleText(head).includes(`Effective ${EFFECTIVE.shown}`), `${name}: the visible text must read "Effective ${EFFECTIVE.shown}"`);
  }
}

checkLegalMeta();

// ---------- GEO I1 unit 3: robots.txt, sitemap.xml, llms.txt and the "Listed on" row ----------
const DESCRIPTION = "iBridge lets Claude and other AI assistants read and manage your iCloud Mail, Calendar and Contacts.";
const SITEMAP_URLS = [`${SITE_URL}/`, `${SITE_URL}/privacy`, `${SITE_URL}/terms`];
const LISTED_ON = [["crates.io", CRATES], ["MCP Registry", REGISTRY], ["Glama", GLAMA]];
// Crawl files are not HTML, so the scan above misses them: every URL in them is this site's own or allow-listed.
function assertUrlsKnown(name, text) {
  for (const [url] of text.matchAll(/https?:\/\/[^\s"'<>)\\]+/g)) {
    if (url.startsWith(`${SITE_URL}/`)) assert(resolvesLocally(url.slice(SITE_URL.length + 1) || "index.html"), `${name}: ${url} names no shipped file`);
    else assert(ALLOWED_EXTERNAL.has(url) || url === "http://www.sitemaps.org/schemas/sitemap/0.9", `${name}: unapproved URL ${url}`);
  }
}
function checkCrawlFiles() {
  const robots = read(join(PUBLIC, "robots.txt"));
  assert(robots !== "", "site/public/robots.txt is missing");
  const lines = robots.split("\n").map((l) => l.trim()).filter(Boolean);
  assert(lines.includes("User-agent: *") && lines.includes("Allow: /"), "robots.txt: one wildcard group that allows everything");
  assert(!lines.some((l) => /^Disallow:\s*\S/.test(l)), "robots.txt: nothing is disallowed");
  assert(lines.filter((l) => /^User-agent:/i.test(l)).length === 1, "robots.txt: a single User-agent group, no named crawler lists");
  assert(lines.includes(`Sitemap: ${SITE_URL}/sitemap.xml`), "robots.txt: must point at the sitemap");

  const sitemap = read(join(PUBLIC, "sitemap.xml"));
  assert(sitemap.includes('<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">'), "sitemap.xml: missing or wrong urlset");
  const locs = [...sitemap.matchAll(/<loc>([^<]*)<\/loc>/g)].map((m) => m[1]);
  assert(JSON.stringify(locs) === JSON.stringify(SITEMAP_URLS), `sitemap.xml: urls must be exactly ${SITEMAP_URLS.join(", ")} (found ${locs.join(", ") || "none"})`);
  assertUrlsKnown("sitemap.xml", sitemap);

  const llms = read(join(PUBLIC, "llms.txt"));
  assert(llms !== "", "site/public/llms.txt is missing");
  assert(llms.startsWith("# iBridge\n\n> "), "llms.txt: must start with an H1 and a blockquote summary (llmstxt.org)");
  assert(llms.includes(`> ${DESCRIPTION}`), "llms.txt: the summary must be the page description");
  for (const want of [`[Home](${SITE_URL}/)`, `[Privacy policy](${SITE_URL}/privacy)`, `[Terms of use](${SITE_URL}/terms)`, `[Source code](${GITHUB})`, `[Connector](${CONNECTOR})`, `[crates.io](${CRATES})`]) {
    assert(llms.includes(want), `llms.txt: missing link ${want}`);
  }
  assert(!/reminders?|chatgpt|\bhosted\b/i.test(llms), "llms.txt: banned wording");
  // Prices in llms.txt must be the prices the homepage shows, so a price change cannot leave it stale.
  const llmsPrices = Object.fromEntries([...llms.matchAll(/US\$(\d+\.\d{2})\/(month|year)/g)].map((m) => [m[2], m[1]]));
  const pagePrices = Object.fromEntries([...visibleText(read(join(PUBLIC, "index.html"))).matchAll(/US\$(\d+\.\d{2})\/(month|year)/g)].map((m) => [m[2], m[1]]));
  assert(llmsPrices.month === pagePrices.month && llmsPrices.year === pagePrices.year, `llms.txt prices ${JSON.stringify(llmsPrices)} must equal the visible prices ${JSON.stringify(pagePrices)}`);
  // llms.txt says running it yourself is free: the homepage must show a Free self-host card, or the claim is stale.
  const homeText = visibleText(read(join(PUBLIC, "index.html")));
  const freeCard = (read(join(PUBLIC, "index.html")).match(/<div class="price-card" id="free">[\s\S]*?<\/div>/) || [""])[0];
  assert(/running it yourself is free/i.test(llms), "llms.txt: must say running it yourself is free");
  assert(/\sFree\s/.test(` ${visibleText(freeCard)} `) && /Running it yourself is free/.test(homeText), "llms.txt says running it yourself is free, but the homepage shows no Free card for it");
  assertUrlsKnown("llms.txt", llms);

  // The "Listed on" row: the footer of the homepage, three links to other sites.
  const footer = (read(join(PUBLIC, "index.html")).match(/<footer\b[\s\S]*?<\/footer>/) || [""])[0];
  const row = (footer.match(/<[a-z]+\b[^>]*class="listed-on"[^>]*>[\s\S]*?<\/ul>/) || [""])[0];
  assert(row !== "", "homepage footer: missing the .listed-on row");
  assert(visibleText(row).startsWith("Listed on "), 'the row must be labelled "Listed on"');
  const links = [...row.matchAll(/<a\b[^>]*>[^<]*<\/a>/g)].map((m) => m[0]);
  assert(links.length === 3, `the row must hold three links (found ${links.length})`);
  for (const [label, url] of LISTED_ON) {
    const tag = links.find((l) => l.includes(`href="${url}"`)) ?? "";
    assert(tag.endsWith(`>${label}</a>`), `the row must link ${label} to ${url}`);
    assert(/target="_blank"/.test(tag) && /rel="noopener noreferrer"/.test(tag), `${label}: target="_blank" rel="noopener noreferrer" required`);
  }
}

checkCrawlFiles();

// ---------- Unit 2: icons and metadata ----------
function pngSize(file) {
  const b = existsSync(file) ? readFileSync(file) : Buffer.alloc(0);
  const ok = b.length > 24 && b.subarray(0, 8).equals(Buffer.from([137, 80, 78, 71, 13, 10, 26, 10]));
  return ok ? [b.readUInt32BE(16), b.readUInt32BE(20)] : null;
}
function checkIcons() {
  const html = read(join(PUBLIC, "index.html"));
  const fav = read(join(PUBLIC, "favicon.svg"));
  assert(fav.includes("<svg") && /prefers-color-scheme:\s*dark/.test(fav), "favicon.svg must exist and switch colours with prefers-color-scheme");
  for (const [name, w, h] of [["apple-touch-icon.png", 180, 180], ["icon-512.png", 512, 512], ["og.png", 1200, 630]]) {
    const size = pngSize(join(PUBLIC, name));
    assert(size && size[0] === w && size[1] === h, `${name} must be a ${w}x${h} PNG (found ${size ? size.join("x") : "nothing"})`);
  }
  // Browsers and crawlers ask for /favicon.ico whatever the page links.
  const icoFile = join(PUBLIC, "favicon.ico");
  const ico = existsSync(icoFile) ? readFileSync(icoFile) : Buffer.alloc(0);
  assert(ico.length > 6 && ico.readUInt32LE(0) === 0x00010000 && ico.readUInt16LE(4) > 0, "favicon.ico must exist and be an icon file");
  const tag = (re) => (html.match(re) || [])[1] || "";
  const meta =(attr, name) => tag(new RegExp(`<meta\\b[^>]*\\b${attr}="${name}"[^>]*\\bcontent="([^"]*)"`)) || tag(new RegExp(`<meta\\b[^>]*\\bcontent="([^"]*)"[^>]*\\b${attr}="${name}"`));
  assert(/<link\b[^>]*rel="icon"[^>]*href="favicon\.svg"[^>]*type="image\/svg\+xml"/.test(html), "head must link favicon.svg");
  assert(/<link\b[^>]*rel="apple-touch-icon"[^>]*href="apple-touch-icon\.png"/.test(html), "head must link apple-touch-icon.png");
  assert(/<link\b[^>]*rel="manifest"[^>]*href="site\.webmanifest"/.test(html), "head must link site.webmanifest");
  const manifest = read(join(PUBLIC, "site.webmanifest"));
  assert(manifest.includes('"name": "iBridge"') && manifest.includes("icon-512.png"), "site.webmanifest must name iBridge and list icon-512.png");
  assert(tag(/<link\b[^>]*rel="canonical"[^>]*href="([^"]*)"/) === `${SITE_URL}/`, "canonical link must be https://ibridge.fyi/");
  assert(tag(/<title>([^<]*)<\/title>/) === HOME_TITLE, `title must be '${HOME_TITLE}'`);
  const desc = meta("name", "description");
  assert(desc === "iBridge lets Claude and other AI assistants read and manage your iCloud Mail, Calendar and Contacts.", "meta description must match the approved hero line");
  assert(meta("property", "og:title") === HOME_TITLE, "og:title must equal the title");
  assert(desc !== "" && meta("property", "og:description") === desc, "og:description must equal the description");
  assert(meta("property", "og:type") === "website", "og:type must be website");
  assert(meta("property", "og:url") === `${SITE_URL}/`, "og:url");
  assert(meta("property", "og:site_name") === "iBridge", "og:site_name must be iBridge");
  assert(meta("property", "og:image") === `${SITE_URL}/og.png`, "og:image must be https://ibridge.fyi/og.png");
  assert(meta("property", "og:image:width") === "1200" && meta("property", "og:image:height") === "630", "og:image width/height");
  assert(/iBridge/.test(meta("property", "og:image:alt")), "og:image:alt must name iBridge");
  assert(meta("name", "twitter:card") === "summary_large_image", "twitter:card must be summary_large_image");
  assert(meta("name", "twitter:title") !== "" && meta("name", "twitter:title") === meta("property", "og:title"), "twitter:title");
  assert(desc !== "" && meta("name", "twitter:description") === desc, "twitter:description");
  assert(meta("name", "twitter:image") === `${SITE_URL}/og.png`, "twitter:image");
  assert(existsSync(join(SITE, "scripts", "export-icons.mjs")), "scripts/export-icons.mjs (the committed icon export) is missing");
}

checkIcons();

// ---------- Font coverage: a character Outfit lacks would silently render in a system font ----------
// Covers every page that draws with the font: the site, the design pages and the server's templates.
const ENTITIES = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: "\u00a0", rarr: "→", larr: "←", middot: "·", hellip: "…",
  mdash: "—", ndash: "–", lsquo: "‘", rsquo: "’", ldquo: "“", rdquo: "”", times: "×", copy: "©", trade: "™", bull: "•", minus: "−", check: "✓" };
async function checkFontCoverage() {
  let fontkit;
  try { fontkit = await import("fontkit"); } catch { return fail("fontkit is not installed (run: npm ci --prefix site)"); }
  const file = join(SITE, "design", "outfit.woff2");
  if (!existsSync(file)) return fail("site/design/outfit.woff2 is missing (see site/design/subset-outfit.py)");
  const font = fontkit.create(readFileSync(file));
  const root = join(SITE, "..");
  const hosted = join(root, "crates", "ibridge-hosted");
  const sources = [PUBLIC, join(SITE, "design"), join(hosted, "templates"), join(hosted, "assets")]
    .flatMap(walk).filter((f) => /\.(html|css|js)$/.test(f));
  assert(sources.some((f) => f.startsWith(join(hosted, "templates"))), "font coverage: no server templates found");
  for (const source of sources) {
    const name = relative(root, source);
    let text = read(source).replace(/<!--[\s\S]*?-->|\/\*[\s\S]*?\*\//g, "")
      .replace(/&#x([0-9a-f]+);/gi, (_, h) => String.fromCodePoint(parseInt(h, 16)))
      .replace(/&#(\d+);/g, (_, d) => String.fromCodePoint(Number(d)));
    if (source.endsWith(".html")) {
      text = text.replace(/&([a-z][a-z0-9]*);/gi, (entity, id) => {
        if (!(id in ENTITIES)) fail(`${name}: unknown entity ${entity}; add it to ENTITIES so its glyph is checked`);
        return ENTITIES[id] ?? "";
      });
    }
    // CSS draws characters from escapes too: content: "\2192" or content: '\2192'.
    for (const [, , value] of text.matchAll(/content:\s*(["'])((?:(?!\1).)*)\1/g)) {
      text += value.replace(/\\([0-9a-f]{1,6}) ?/gi, (_, h) => String.fromCodePoint(parseInt(h, 16)));
    }
    const missing = new Set([...text].filter((c) => !/\s/.test(c) && !font.hasGlyphForCodePoint(c.codePointAt(0))));
    for (const c of missing) fail(`${name}: Outfit has no glyph for "${c}" (U+${c.codePointAt(0).toString(16).toUpperCase().padStart(4, "0")}); change the character or add it to site/design/subset-outfit.py`);
  }
}

await checkFontCoverage();

// ---------- Unit 3: GitHub Pages hosting, 404, rendered checks ----------
// GitHub Pages sends no custom headers, so the Content-Security-Policy travels in a <meta> tag on every page.
// A meta CSP ignores frame-ancestors, report-uri and sandbox; those are left out.
const PAGES = ["index", "privacy", "terms", "404"];
const cspOf = (html) => (html.match(/<meta\b[^>]*http-equiv="Content-Security-Policy"[^>]*\bcontent="([^"]*)"/i) || [])[1] ?? "";

function checkPagesConfig() {
  assert(!existsSync(join(SITE, "vercel.json")), "site/vercel.json must be removed: the site is served by GitHub Pages");
  assert(read(join(PUBLIC, "CNAME")).trim() === "ibridge.fyi", "site/public/CNAME must contain exactly ibridge.fyi");
  const workflow = read(join(SITE, "..", ".github", "workflows", "pages.yml"));
  assert(workflow !== "", ".github/workflows/pages.yml is missing");
  if (workflow) {
    for (const want of ["actions/configure-pages", "actions/upload-pages-artifact", "actions/deploy-pages", "site/public", "node site/scripts/check.mjs", "pages: write", "id-token: write"]) {
      assert(workflow.includes(want), `pages.yml must contain ${want}`);
    }
    // After a successful deploy the Cloudflare cache for ibridge.fyi is purged; the purge script's own tests run in the check job.
    const deployAt = workflow.indexOf("actions/deploy-pages");
    const purgeAt = workflow.indexOf("node site/scripts/purge-cloudflare.mjs");
    assert(purgeAt !== -1 && purgeAt > deployAt, "pages.yml: a step running node site/scripts/purge-cloudflare.mjs must follow actions/deploy-pages");
    assert(/CLOUDFLARE_API_TOKEN:\s*\$\{\{\s*secrets\.CLOUDFLARE_API_TOKEN\s*\}\}/.test(workflow), "pages.yml: the purge step must read the CLOUDFLARE_API_TOKEN repo secret through env");
    assert(workflow.indexOf("node --test site/scripts/purge-cloudflare.test.mjs") !== -1 && workflow.indexOf("node --test site/scripts/purge-cloudflare.test.mjs") < workflow.indexOf("deploy:"), "pages.yml: the check job must run node --test site/scripts/purge-cloudflare.test.mjs");
  }
  const policies = new Set();
  for (const name of PAGES) {
    const html = read(join(PUBLIC, `${name}.html`));
    const csp = cspOf(html);
    assert(csp !== "", `${name}.html: missing <meta http-equiv="Content-Security-Policy">`);
    assert(metaContent(html, "name", "referrer") === "strict-origin-when-cross-origin", `${name}.html: missing <meta name="referrer" content="strict-origin-when-cross-origin">`);
    // The CSP applies from the tag onwards, so it must come before every script, stylesheet and image.
    const cspAt = html.search(/http-equiv="Content-Security-Policy"/i);
    const firstLoad = html.search(/<(?:script|link|img)\b/i);
    assert(cspAt !== -1 && cspAt < firstLoad, `${name}.html: the CSP meta tag must come before the first script, link or img`);
    assert(!/frame-ancestors|report-uri|report-to|sandbox/i.test(csp), `${name}.html: a meta CSP ignores frame-ancestors, report-* and sandbox; leave them out`);
    policies.add(csp);
    assert(csp.includes("default-src 'self'"), `${name}.html: CSP must start from default-src 'self'`);
    assert(!/unsafe-inline|unsafe-eval|https?:|\*/.test(csp), `${name}.html: CSP must allow only 'self' (no unsafe-*, hosts or wildcards)`);
    for (const d of ["script-src 'self'", "style-src 'self'", "img-src 'self'", "font-src 'self'", "connect-src 'self'", "object-src 'none'", "base-uri 'self'", "form-action 'self'"]) {
      assert(csp.includes(d), `${name}.html: CSP missing ${d}`);
    }
  }
  assert(policies.size === 1, "every page must carry the same CSP");
  // SVG files cannot carry a meta CSP and are served by Pages without one, so their inline style is never blocked.
}

const notFoundPage = () => read(join(PUBLIC, "404.html")) || "Not found";
const TYPES = { ".html": "text/html; charset=utf-8", ".css": "text/css", ".js": "text/javascript", ".svg": "image/svg+xml", ".woff2": "font/woff2", ".png": "image/png", ".webmanifest": "application/manifest+json", ".txt": "text/plain; charset=utf-8", ".xml": "application/xml" };
// Serves site/public the way GitHub Pages does: no custom headers, /privacy serves privacy.html, 404.html (status 404) for unknown paths.
function serve() {
  const server = createServer((req, res) => {
    const path = decodeURIComponent(new URL(req.url, "http://x").pathname);
    let file = join(PUBLIC, path === "/" ? "index.html" : path);
    if (!extname(file) && existsSync(`${file}.html`)) file += ".html";
    if (!file.startsWith(PUBLIC) || !existsSync(file) || statSync(file).isDirectory()) file = null;
    res.statusCode = file ? 200 : 404;
    res.setHeader("content-type", TYPES[extname(file ?? "x.html")] ?? "application/octet-stream");
    res.end(file ? readFileSync(file) : notFoundPage());
  });
  return new Promise((ok) => server.listen(0, "127.0.0.1", () => ok(server)));
}

async function checkRendered() {
  let puppeteer;
  let axeSource;
  try {
    puppeteer = (await import("puppeteer-core")).default;
    axeSource = readFileSync(join(SITE, "node_modules", "axe-core", "axe.min.js"), "utf8");
  } catch { return fail("puppeteer-core and axe-core are not installed (run: npm ci --prefix site)"); }
  const chrome = [process.env.CHROME_PATH, "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome", "/usr/bin/google-chrome", "/usr/bin/chromium"].find((p) => p && existsSync(p));
  if (!chrome) return fail("no Chrome found (set CHROME_PATH)");
  const server = await serve();
  const origin = `http://127.0.0.1:${server.address().port}`;
  const browser = await puppeteer.launch({ executablePath: chrome, headless: true, args: ["--no-sandbox"] });
  // Pages behaviour: extension-less paths resolve to .html, unknown paths get 404.html with status 404.
  for (const [path, status] of [["/privacy", 200], ["/terms", 200], ["/does-not-exist", 404], ["/a/b/c", 404]]) {
    assert((await fetch(origin + path)).status === status, `${path} must answer ${status}`);
  }
  for (const [path, type, start] of [["/robots.txt", "text/plain", "User-agent: *"], ["/sitemap.xml", "application/xml", "<?xml"], ["/llms.txt", "text/plain", "# iBridge"]]) {
    const res = await fetch(origin + path);
    assert(res.status === 200 && res.headers.get("content-type").startsWith(type) && (await res.text()).startsWith(start), `${path} must answer 200 as ${type} and start with ${start}`);
  }
  await checkOgTile(browser, origin);
  await checkNarrowHome(browser, origin);
  const viewports = [
    { width: 1440, height: 900, deviceScaleFactor: 1 },
    { width: 390, height: 844, deviceScaleFactor: 2, isMobile: true, hasTouch: true }, // device emulation: headless Chrome's window can't go this narrow
  ];
  try {
    for (const [pagePath, label] of [["/", "home"], ["/privacy", "privacy"], ["/terms", "terms"], ["/does-not-exist", "404"]]) {
      for (const scheme of ["light", "dark"]) {
        for (const viewport of viewports) {
          const where = `${label} ${scheme} ${viewport.width}px`;
          const page = await browser.newPage();
          const problems = [];
          page.on("request", (r) => { if (!r.url().startsWith(origin) && !r.url().startsWith("data:")) problems.push(`external request ${r.url()}`); });
          page.on("response", (r) => { if (r.status() >= 400 && r.url() !== origin + pagePath) problems.push(`${r.status()} for ${r.url()}`); });
          page.on("console", (m) => { if (m.type() === "error" && m.location().url !== origin + pagePath) problems.push(`console error: ${m.text()}`); });
          page.on("pageerror", (e) => problems.push(`page error: ${e.message}`));
          // A CSP violation is reported by the page itself, whatever the console says.
          await page.evaluateOnNewDocument(() => {
            window.__csp = [];
            document.addEventListener("securitypolicyviolation", (e) => window.__csp.push(`${e.violatedDirective} blocked ${e.blockedURI}`));
          });
          await page.setViewport(viewport);
          await page.emulateMediaFeatures([{ name: "prefers-color-scheme", value: scheme }]);
          const response = await page.goto(origin + pagePath, { waitUntil: "networkidle0" });
          assert(response.status() === (label === "404" ? 404 : 200), `${where}: status ${response.status()}`);
          const widths = await page.evaluate(() => ({ doc: document.documentElement.scrollWidth, inner: window.innerWidth }));
          assert(widths.doc <= widths.inner, `${where}: horizontal scroll (scrollWidth ${widths.doc} > ${widths.inner})`);
          await page.evaluate(axeSource);
          const result = await page.evaluate(() => axe.run(document, { runOnly: { type: "tag", values: ["wcag2a", "wcag2aa", "wcag21a", "wcag21aa"] } }));
          for (const v of result.violations) fail(`${where}: axe ${v.id} (${v.nodes.length}): ${v.nodes[0].html.slice(0, 100)}`);
          for (const v of await page.evaluate(() => window.__csp)) problems.push(`CSP violation: ${v}`);
          // The page draws with the self-hosted font, not a fallback: the face was requested and loaded.
          const loaded = await page.evaluate(async () => { await document.fonts.ready; return [...document.fonts].some((f) => f.family.includes("Outfit") && f.status === "loaded"); });
          if (!loaded) problems.push("the Outfit web font did not load");
          if (label === "home") {
            // The "Listed on" label reads as a caption: the tertiary text colour, not the link colour of the three links after it.
            const colours = await page.evaluate(() => {
              const row = document.querySelector("footer .listed-on");
              const labelEl = [...row.querySelectorAll("*")].find((e) => e.children.length === 0 && e.textContent.trim() === "Listed on");
              const probe = Object.assign(document.createElement("i"), { style: "color: var(--color-text-tertiary)" });
              document.body.append(probe);
              const tertiary = getComputedStyle(probe).color;
              probe.remove();
              return { label: labelEl && getComputedStyle(labelEl).color, link: getComputedStyle(row.querySelector("a")).color, tertiary };
            });
            if (colours.label !== colours.tertiary) problems.push(`the "Listed on" label is ${colours.label}, not the tertiary text colour ${colours.tertiary}`);
            if (colours.label === colours.link) problems.push(`the "Listed on" label has the link colour ${colours.link}, so it reads as a fourth link`);
            for (const p of await homeLayoutProblems(page, viewport.width)) problems.push(p);
          }
          for (const p of problems) fail(`${where}: ${p}`);
          if (label === "home" && viewport.width === 1440 && scheme === "light") await checkCopyButtons(page, browser, origin);
          await page.close();
        }
      }
    }
  } finally { await browser.close(); server.close(); }
}

// GEO I2: the rendered layout of the hero text and the facts list, measured in the browser at 390 and 1440 wide.
async function homeLayoutProblems(page, width) {
  const m = await page.evaluate(() => {
    const box = (el) => { const r = el.getBoundingClientRect(); return { l: r.left, r: r.right, t: r.top, b: r.bottom }; };
    const h1 = document.querySelector("h1");
    const lede = document.querySelector(".hero .lede");
    const rows = [...document.querySelectorAll("#facts dl > div")].map((row) => ({ dt: box(row.querySelector("dt")), dd: box(row.querySelector("dd")) }));
    return {
      inner: window.innerWidth,
      h1: h1 && box(h1), lede: lede && box(lede), btn: box(document.querySelector(".hero .btn-row")),
      rows,
      code: [...document.querySelectorAll("#facts code")].map((c) => ({ text: c.textContent, ...box(c) })),
      factsText: [...document.querySelectorAll("#facts h2, #facts dt, #facts dd")].map((e) => ({ text: e.textContent.trim().slice(0, 20), ...box(e) })),
    };
  });
  const out = [];
  if (!m.h1 || !m.lede) return ["the hero needs an h1 and a lede"];
  if (m.h1.l < 0 || m.h1.r > m.inner) out.push(`the h1 leaves the viewport (${Math.round(m.h1.l)} to ${Math.round(m.h1.r)} of ${m.inner})`);
  if (!(m.h1.b <= m.lede.t && m.lede.b <= m.btn.t)) out.push("the definition must sit between the h1 and the buttons");
  if (m.rows.length !== 5) out.push(`expected 5 facts rows in the layout, found ${m.rows.length}`);
  for (const [i, r] of m.rows.entries()) {
    if (width >= 800) { if (!(r.dd.l >= r.dt.r && r.dd.t < r.dt.b + 40)) out.push(`facts row ${i + 1}: at ${width}px the label and its text must sit side by side`); }
    else if (!(r.dd.t >= r.dt.b - 1)) out.push(`facts row ${i + 1}: at ${width}px the text must sit below its label`);
    if (i > 0 && !(r.dt.t >= m.rows[i - 1].dd.b - 1)) out.push(`facts row ${i + 1}: rows overlap`);
  }
  for (const e of [...m.factsText, ...m.code]) if (e.l < 0 || e.r > m.inner + 0.5) out.push(`facts text "${e.text}" leaves the viewport (${Math.round(e.l)} to ${Math.round(e.r)} of ${m.inner})`);
  // The FAQ, every answer open: each question is a 44px tap target and each answer fits the viewport.
  const faq = await page.evaluate(() => {
    const box = (el) => { const r = el.getBoundingClientRect(); return { l: r.left, r: r.right, t: r.top, b: r.bottom, w: el.scrollWidth, c: el.clientWidth }; };
    document.querySelectorAll("#faq details").forEach((d) => { d.open = true; });
    return { inner: window.innerWidth, items: [...document.querySelectorAll("#faq details")].map((d) => ({ q: d.querySelector("summary").textContent.trim(), summary: box(d.querySelector("summary")), answer: box(d.querySelector(".answer")) })) };
  });
  if (faq.items.length !== 9) out.push(`expected 9 FAQ items in the layout, found ${faq.items.length}`);
  for (const [i, it] of faq.items.entries()) {
    if (it.summary.b - it.summary.t < 44) out.push(`FAQ "${it.q}": the question is ${Math.round(it.summary.b - it.summary.t)}px tall, under the 44px tap target`);
    if (it.answer.l < 0 || it.answer.r > faq.inner + 0.5 || it.answer.w > it.answer.c) out.push(`FAQ "${it.q}": the answer leaves the viewport or its box`);
    if (!(it.answer.t >= it.summary.b - 1)) out.push(`FAQ "${it.q}": the answer must sit below its question`);
    if (i > 0 && !(it.summary.t >= faq.items[i - 1].answer.b - 1)) out.push(`FAQ "${it.q}": overlaps the answer above`);
  }
  return out;
}

// On phone widths (320 to 430px), with the browser's default font at 16, 20, 24 and 32px (root font-size 100% to 200%):
// the standalone "Read the security model." link is a 44px tap target that overlaps no other link, and the read-only
// command wraps only at spaces (never inside a flag or a word) without running past the 16px content edge. Measured
// from laid-out boxes and line breaks: the rendered lines, joined by single spaces, must give back the command.
async function checkNarrowHome(browser, origin) {
  const command = "ibridge serve --stdio --read-only";
  for (const scheme of ["light", "dark"]) {
    const page = await browser.newPage();
    await page.emulateMediaFeatures([{ name: "prefers-color-scheme", value: scheme }]);
    await page.setViewport({ width: 375, height: 812, deviceScaleFactor: 2, isMobile: true, hasTouch: true });
    await page.goto(`${origin}/`, { waitUntil: "networkidle0" });
    for (const percent of [100, 125, 150, 200]) {
      for (const width of [320, 360, 375, 390, 414, 430]) {
        const where = `home ${scheme} ${width}px, ${percent * 0.16}px default font`;
        await page.setViewport({ width, height: 812, deviceScaleFactor: 2, isMobile: true, hasTouch: true });
        await page.evaluate((p) => { document.documentElement.style.fontSize = `${p}%`; }, percent);
        const m = await page.evaluate(() => {
          document.querySelectorAll("#faq details").forEach((d) => { d.open = true; });
          const box = (el) => { const r = el.getBoundingClientRect(); return { l: r.left, r: r.right, t: r.top, b: r.bottom }; };
          const link = [...document.querySelectorAll("#faq .answer a")].find((a) => a.textContent.includes("security model"));
          const code = [...document.querySelectorAll("#facts code")].find((c) => c.textContent.includes("--read-only"));
          // The text of each rendered line of the command, from where every character lands.
          const lines = [];
          const range = document.createRange();
          let top = null;
          const walker = document.createTreeWalker(code, NodeFilter.SHOW_TEXT);
          for (let n = walker.nextNode(); n; n = walker.nextNode()) {
            for (let i = 0; i < n.length; i++) {
              range.setStart(n, i); range.setEnd(n, i + 1);
              const rect = range.getClientRects()[0];
              if (!rect) continue;
              if (top === null || Math.abs(rect.top - top) > 2) { lines.push(""); top = rect.top; }
              lines[lines.length - 1] += n.data[i];
            }
          }
          const rest = [...document.querySelectorAll("#faq a, #faq summary")].filter((e) => e !== link).map(box);
          return { inner: window.innerWidth, link: box(link), rest, code: box(code), lines, scroll: document.documentElement.scrollWidth };
        });
        const h = m.link.b - m.link.t;
        if (h < 44 - 0.5) fail(`${where}: the "Read the security model" link is ${Math.round(h)}px tall, under the 44px tap target`);
        for (const o of m.rest) if (o.l < m.link.r && m.link.l < o.r && o.t < m.link.b - 0.5 && m.link.t < o.b - 0.5) fail(`${where}: the "Read the security model" link overlaps another tap target`);
        const rendered = m.lines.map((l) => l.trim());
        if (rendered.join(" ") !== command) fail(`${where}: the read-only command breaks inside a flag or word: ${JSON.stringify(rendered)}`);
        if (m.code.l < 0 || m.code.r > m.inner - 16 + 0.5 || m.scroll > m.inner) fail(`${where}: the read-only command runs past the 16px content edge (${Math.round(m.code.l)} to ${Math.round(m.code.r)} of ${m.inner}, page ${m.scroll})`);
      }
    }
    await page.close();
  }
}

// The tile border on the Open Graph card is a hairline like the other icon sizes, not scaled up with the tile.
async function checkOgTile(browser, origin) {
  const page = await browser.newPage();
  await page.goto(`${origin}/404`);
  const thickness = await page.evaluate(async (url) => {
    const img = new Image();
    img.src = url;
    await img.decode();
    const c = Object.assign(document.createElement("canvas"), { width: img.width, height: img.height });
    const g = c.getContext("2d");
    g.drawImage(img, 0, 0);
    // Along the tile's middle (y=280), count the pixels of the border colour (#D5E3E6) left of the tile's fill.
    let n = 0;
    for (let x = 190; x < 260; x++) {
      const [r, gr, b] = g.getImageData(x, 280, 1, 1).data;
      if (Math.abs(r - 0xd5) < 14 && Math.abs(gr - 0xe3) < 14 && Math.abs(b - 0xe6) < 14) n++;
    }
    return n;
  }, `${origin}/og.png`);
  assert(thickness >= 1 && thickness <= 3, `og.png: the tile border is ${thickness}px thick; it should be a 1 to 3px hairline like the other icons, not scaled with the tile`);
  await page.close();
}

async function checkCopyButtons(page, browser, origin) {
  await browser.defaultBrowserContext().overridePermissions(origin, ["clipboard-read", "clipboard-write", "clipboard-sanitized-write"]);
  const count = await page.$$eval(".copy-box button", (bs) => bs.length);
  assert(count === 3, `expected 3 copy buttons, found ${count}`);
  const want = await page.$$eval(".copy-box code", (els) => els.map((e) => e.textContent.trim()));
  for (let i = 0; i < count; i++) {
    const read = (n) => page.evaluate((k) => {
      const b = document.querySelectorAll(".copy-box button")[k];
      const size = (el) => { const r = el.getBoundingClientRect(); return [r.width, r.height]; };
      const live = b.parentElement.querySelector("[role=status]");
      return {
        copied: "copied" in b.dataset,
        text: b.innerText.trim(),
        icons: [...b.querySelectorAll("svg")].filter((s) => getComputedStyle(s).display !== "none").map((s) => s.getAttribute("class")),
        sizes: [size(b), size(b.parentElement), size(b.parentElement.querySelector("code"))],
        live: live.textContent,
        liveHidden: live.classList.contains("visually-hidden"),
      };
    }, n);
    const before = await read(i);
    await (await page.$$(".copy-box button"))[i].click();
    await page.waitForFunction((n) => "copied" in document.querySelectorAll(".copy-box button")[n].dataset, { timeout: 1500 }, i).catch(() => {});
    const state = await read(i);
    const clipboard = await page.evaluate(() => navigator.clipboard.readText());
    assert(state.copied && state.icons.join() === "icon-done" && state.text === "", `copy button ${i + 1}: copied state must show only the tick icon and no text (shows ${JSON.stringify(state.icons)} / "${state.text}")`);
    assert(state.liveHidden && state.live === "Copied", `copy button ${i + 1}: the visually hidden live region must say "Copied" (says "${state.live}")`);
    assert(clipboard === want[i], `copy button ${i + 1}: clipboard holds "${clipboard}"`);
    assert(JSON.stringify(before.sizes) === JSON.stringify(state.sizes), `copy button ${i + 1}: layout shifted when copied (${JSON.stringify(before.sizes)} -> ${JSON.stringify(state.sizes)})`);
  }
  // A second click while the tick shows restarts the 2 s window: the first click's timer must not clear it early.
  const first = (await page.$$(".copy-box button"))[0];
  await first.click();
  await new Promise((r) => setTimeout(r, 1200));
  await first.click();
  await new Promise((r) => setTimeout(r, 1200)); // 2.4 s after the first click, 1.2 s after the second
  assert(await page.$eval(".copy-box button", (b) => "copied" in b.dataset), "copy.js must clear the previous timer: a second click was cut short by the first click's timeout");
  await new Promise((r) => setTimeout(r, 2200));
  assert(await page.$$eval(".copy-box button", (bs) => bs.every((b) => !("copied" in b.dataset))), "copy confirmation must clear after a moment");
}

checkPagesConfig();
const notFound = read(join(PUBLIC, "404.html"));
assert(/<h1\b/.test(notFound) && /href="\/"/.test(notFound), "404.html must exist with a heading and a link home");
assertCurly("404", notFound);
await checkRendered();

if (failures.length) {
  console.error(`check: ${failures.length} failure(s)`);
  for (const f of failures) console.error(`  - ${f}`);
  process.exit(1);
}
console.log("check: ok");
