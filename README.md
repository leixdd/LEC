# Local Email Client

A small macOS desktop app that downloads mail from POP3 and IMAP accounts and saves each message as a `.eml` file. It also sends plain-text mail over SMTP (Compose, or `n`) and keeps a Sent folder: a copy of each message it sends, plus the server's Sent mailbox for IMAP accounts. It has no attachments, HTML, reply or forward.

## Build

```sh
./build.sh
open "dist/Local Email Client.app"   # or drag it into /Applications
```

Passwords are kept in the macOS login Keychain, keyed by account rather than by app. Outgoing mail (SMTP) signs in with the same username and password as incoming mail; the outgoing server, port and security (SSL/TLS on 465 or STARTTLS on 587) are set when adding an account and can be changed in Settings › Accounts. The ad-hoc signature changes with every build, so after a rebuild (or when switching between `cargo run` and the app), macOS may ask once to allow access to a saved password. Choose "Always Allow".

## MCP server (read-only)

LLM agents can read your mail through MCP. `local-email-client --mcp` runs a read-only MCP server over stdio. It opens the database read-only, at `$LOCAL_EMAIL_CLIENT_DB` or `~/Library/Application Support/local-email-client/mail.db`. It has three tools: `list_accounts`, `list_messages` (folder `INBOX` or `SENT`, the app's search syntax, at most 200 results) and `read_message` (headers and text body). Agents cannot send, delete, move, flag or mark mail read.

It is off by default. In Settings › MCP, turn it on and tick the accounts agents may read. Then copy the client config shown there into your MCP client, for example:

```json
{ "mcpServers": { "local-email-client": { "command": "/Applications/Local Email Client.app/Contents/MacOS/local-email-client", "args": ["--mcp"] } } }
```
