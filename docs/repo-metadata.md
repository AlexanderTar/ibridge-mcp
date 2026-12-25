# Repository metadata

What the GitHub repository page and the package listings say about iBridge. Keep them aligned with the README opening.

## Definition sentence

iBridge is an open-source MCP server for iCloud Mail, Calendar and Contacts.

## Description

Used in `crates/ibridge/Cargo.toml` and `server.json`. The same wording is proposed for the GitHub repository description, which is awaiting approval and not applied yet:

> Open-source MCP server for iCloud Mail, Calendar and Contacts.

## Website

https://ibridge.fyi

## Topics

mcp, mcp-server, model-context-protocol, icloud, apple, email, calendar, contacts, imap, smtp, caldav, carddav, claude, rust, self-hosted

Most of them were applied on 2026-12-01 with:

```sh
gh repo edit AlexanderTar/ibridge-mcp --add-topic mcp --add-topic mcp-server --add-topic icloud --add-topic apple --add-topic imap --add-topic smtp --add-topic caldav --add-topic carddav --add-topic claude --add-topic rust --add-topic self-hosted
```

## Release notes

`.github/release-template.md` opens with the definition sentence and the site link. Start each GitHub Release from it (see [release.md](release.md)).
