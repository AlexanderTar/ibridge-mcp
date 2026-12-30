<picture>
  <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/AlexanderTar/ibridge-mcp/main/site/design/readme-cover/2-chat-dark@2x.png">
  <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/AlexanderTar/ibridge-mcp/main/site/design/readme-cover/2-chat-light@2x.png">
  <img src="https://raw.githubusercontent.com/AlexanderTar/ibridge-mcp/main/site/design/readme-cover/2-chat-light@2x.png" alt="iBridge: your iCloud, in your AI assistant. Mail, Calendar and Contacts." width="100%">
</picture>

# iBridge

[![CI](https://github.com/AlexanderTar/ibridge-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/AlexanderTar/ibridge-mcp/actions/workflows/ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![crates.io](https://img.shields.io/crates/v/ibridge.svg)](https://crates.io/crates/ibridge)
[![MCP Registry](https://img.shields.io/badge/MCP%20Registry-io.github.AlexanderTar%2Fibridge-informational)](https://registry.modelcontextprotocol.io/?q=io.github.AlexanderTar%2Fibridge)
[![Glama MCP server](https://glama.ai/mcp/servers/AlexanderTar/ibridge-mcp/badges/score.svg)](https://glama.ai/mcp/servers/AlexanderTar/ibridge-mcp)
[![Glama MCP connector](https://glama.ai/mcp/connectors/io.github.AlexanderTar/ibridge/badges/score.svg)](https://glama.ai/mcp/connectors/io.github.AlexanderTar/ibridge)
[![iBridge: listed on Serverdex](https://serverdex.io/brand/badge.svg)](https://serverdex.io/server/io-github-alexandertar-ibridge?utm_source=badge)

iBridge is an open-source [MCP](https://modelcontextprotocol.io) server for iCloud Mail, Calendar and Contacts. It lets Claude and other MCP clients read, search and manage them.

It talks to iCloud over IMAP, SMTP, CalDAV and CardDAV with an app-specific password. Your Apple ID password is never used. Run it on your machine, run your own hosted copy, or use the hosted connector at [ibridge.fyi](https://ibridge.fyi).

iBridge is distributed as source. There are no prebuilt binaries: you build it with Rust, or you use the hosted connector.

## Tools

- **Mail:** list mailboxes, search, read messages and attachments, create drafts, send, unsubscribe (one-click where the sender supports it), move (one message, or up to 200 at once) and set flags.
- **Calendar:** list calendars, search and read events, create, update and delete them, and invite guests (iCloud emails them the invitation, later changes and cancellation).
- **Contacts:** search and read contacts, create, update and delete them.
- **Account:** `account_status` reports which services are reachable.
- **Prompts:** six prompt templates, modelled on the [example prompts](#example-prompts), for clients that show MCP prompts. One is listed only when every tool it names is, so `--read-only` hides those that send, create, or edit.
- **Completions:** while you fill in a prompt, the server suggests contact names, calendar names, and mailbox names from your own account, for clients that ask.
- **Titles and icons:** every tool has a title and says whether it only reads, can overwrite, delete, or send something, is safe to repeat, and reaches beyond the server. The server also offers the iBridge icon: a local install points your client at the copy on ibridge.fyi, and a hosted server at its own copy.

Tools that change anything are marked as such. Mail, event and contact text reaches the client as plain JSON fields, with hidden characters and hidden HTML removed, and each read tool says where its text comes from.

One-click unsubscribe sends one credential-less POST to the sender's own `https` host, only when a message offers it (RFC 8058). The server refuses private and local addresses and never follows redirects. If a one-click fails, `method: "mailto"` sends the sender's own unsubscribe email instead. See [docs/security-model.md](docs/security-model.md).

## Example prompts

Ask in plain English, and Claude picks the tools. These cover reading and searching mail, sending and replying, finding and creating events with guests, and looking up and editing contacts:

- "Find the emails from my building manager about the boiler repair this month, and summarise them."
- "Open the latest invoice from Northwind Design and tell me the total and the due date."
- "Reply to the school's email about the museum trip and say Maya can go on Friday."
- "Email bookclub@example.com to ask who can host in March. Show me the draft first."
- "What's on my calendar next week, and when am I free on Thursday afternoon?"
- "Book a kickoff on Monday at 2pm and invite jordan@example.com and priya@example.com."
- "What's Jordan Lee's mobile number, and which company does Jordan work for?"
- "Change Priya Shah's work email to priya.shah@example.org."

The prompts that send mail, create events, or edit contacts need the server without `--read-only`.

## Start read-only

Some tools send mail, move messages, and change or delete events and contacts. While you find out what Claude does with them, run the server read-only: every tool that changes anything is hidden and rejected.

```sh
ibridge serve --stdio --read-only
```

Drop `--read-only` once you trust the setup.

## Install from source

You need Rust 1.98 or newer. First create an app-specific password at [account.apple.com](https://account.apple.com) under Sign-In and Security. Use one password per tool, so you can revoke it on its own.

```sh
cargo install ibridge
```

Or build from a checkout:

```sh
git clone https://github.com/AlexanderTar/ibridge-mcp
cd ibridge-mcp
cargo install --path crates/ibridge
```

Or install straight from git: `cargo install --git https://github.com/AlexanderTar/ibridge-mcp ibridge`.

## Connect Claude Code

Store the password in your system keychain, then register the server:

```sh
ibridge login
claude mcp add ibridge -- ibridge serve --stdio --read-only
```

`ibridge login` checks the password against iCloud before it stores it, and prints the `claude mcp add` line for your install. `ibridge doctor` checks the keychain, the network and the sign-in for each service.

To keep one server running in the background on macOS or Linux, `ibridge daemon install` starts it on loopback and prints the `claude mcp add --transport http` line, with its bearer token.

## Connect Claude Desktop

Build the Claude Desktop extension from your own build, in a checkout:

```sh
cargo build --release -p ibridge
cargo xtask mcpb
```

That writes `target/mcpb/ibridge-<version>-<platform>.mcpb` (it needs `zip` on your `PATH`). Open the file in Claude Desktop. It asks for your Apple ID and the app-specific password, keeps the password out of the config file and passes it to the server as an environment variable. The extension has no read-only switch; use Claude Code if you want one.

## Hosted connector

[ibridge.fyi](https://ibridge.fyi) runs iBridge for you, for Claude.ai and other remote MCP clients. Add a custom connector with the URL `https://mcp.ibridge.fyi/mcp`, sign in with Apple, then connect your iCloud address with an app-specific password. It costs US$1.99 per month or US$19.99 per year. Running iBridge on your own machine or self-hosting is free and never gated.

## Self-host

To run your own hosted server, build the image from a checkout:

```sh
docker build -t ibridge:src .
```

[docs/self-host.md](docs/self-host.md) covers running it, sign-in, backups and platforms such as Fly.io and Railway. Read [docs/security-model.md](docs/security-model.md) first: it says what the hosted server stores and where its protection ends.

## Reminders

The reminders tools read and change old-style reminder lists only. Apple's newer Reminders format is not visible over CalDAV, so iBridge cannot see those lists, and the list tool says so. Calendar events are not affected.

## FAQ

**Is iBridge made by Apple?**
No. It is an independent, unofficial service.

**Which assistants can use it?**
Claude, ChatGPT, Grok, Muse and any assistant that supports MCP connectors.

**Which password do I give it?**
An app-specific password from your Apple Account, never your main one.

**Is iBridge safe to use with my iCloud account?**
iBridge never uses your Apple ID password. You give it an app-specific password, which you can revoke at account.apple.com. It stores that password encrypted with AES-256-GCM, under a key that is never stored in its database, so a copy of the database can't reveal it. The limit: the server sees the password while you sign in and while a request runs, so connect only to a server whose operator you trust, or run iBridge yourself. Read the [security model](docs/security-model.md).

**What can iBridge see in my iCloud?**
While a request runs, iBridge reads the mail, events and contacts that request asks for and passes them to your assistant, along with any attachment you ask for. It doesn't store mail, calendars or contacts, and it sends no analytics. It contacts only iCloud; Apple, Google and Stripe for sign-in and billing; the web address a connecting app gives to identify itself; and a sender's own address when you unsubscribe with one click.

Text in mail, events and contacts arrives with hidden characters and hidden HTML removed, but a model can still be misled by visible text. In read-only mode every tool that changes anything is hidden and rejected.

**How much does it cost?**
US$1.99/month or US$19.99/year. Running it yourself is free.

**How do I cancel?**
Open your [account page](https://mcp.ibridge.fyi/account) and choose Manage billing. A cancellation takes effect at the end of the period you've paid for, and you keep access until then. Running iBridge yourself has no subscription.

**Can I run it myself?**
Yes. It is open source. Run it in Claude Desktop or Claude Code, or self-host it with Docker.

**Doesn't ChatGPT already have its own iCloud plugins?**
Yes. OpenAI added iCloud Mail and Calendar plugins to ChatGPT on 27 October 2026, on all ChatGPT plans on the web, the desktop app and iOS. iBridge is a separate MCP server that covers Mail, Calendar and Contacts and works with Claude and other MCP assistants. Source: [OpenAI release notes](https://help.openai.com/en/articles/6825453-chatgpt-release-notes), 27 October 2026.

## Security

Credentials are only ever sent to Apple's iCloud hosts. See [SECURITY.md](SECURITY.md) to report a vulnerability.

## Contributing

Read [CONTRIBUTING.md](CONTRIBUTING.md) and the [Code of Conduct](CODE_OF_CONDUCT.md). [docs/local-development.md](docs/local-development.md) covers the toolchain, [docs/release.md](docs/release.md) covers releases and [CHANGELOG.md](CHANGELOG.md) lists what changed.

## Licence

Apache-2.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE). Two things are not covered by that licence. Apple's Sign in with Apple logo in `crates/ibridge-hosted/assets/` is Apple's artwork, committed unmodified and kept out of the published crate. The Outfit typeface (`outfit.woff2`), which the site and the hosted server's pages use, is licensed under the [SIL Open Font License 1.1](site/design/OFL-Outfit.txt).

mcp-name: io.github.AlexanderTar/ibridge
