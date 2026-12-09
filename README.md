# Local Email Client

A small desktop app for macOS, Arch Linux and Windows 11 (x64) that downloads mail from POP3 and IMAP accounts and saves each message as a `.eml` file. It also sends plain-text mail over SMTP (Compose, or `n`) and keeps a Sent folder: a copy of each message it sends, plus the server's Sent mailbox for IMAP accounts. HTML mail is shown formatted (a button switches to its plain-text version), with images sent inside the message; remote images stay blocked until you trust their domain from the banner above the message; a trusted domain also covers its subdomains, but a domain shared by many sites (any public suffix, such as `co.uk` or `github.io`) can't be trusted: trust the site itself, such as `example.co.uk` or `user.github.io` (Settings › Images lists and removes trusted domains). It has no attachments, HTML composing, reply or forward.

## Build (macOS)

```sh
./build.sh
open "dist/Local Email Client.app"   # or drag it into /Applications
```

Passwords are kept in the macOS login Keychain, keyed by account rather than by app. Outgoing mail (SMTP) signs in with the same username and password as incoming mail; the outgoing server, port and security (SSL/TLS on 465 or STARTTLS on 587) are set when adding an account and can be changed in Settings › Accounts. The ad-hoc signature changes with every build, so after a rebuild (or when switching between `cargo run` and the app), macOS may ask once to allow access to a saved password. Choose "Always Allow".

## Build and install (Arch Linux)

The app runs on Wayland and X11 and draws with Vulkan. Build prerequisites and the libraries it loads at run time:

```sh
sudo pacman -S --needed rustup base-devel git wayland libxkbcommon fontconfig vulkan-icd-loader
# plus your GPU's Vulkan driver: vulkan-radeon, vulkan-intel, nvidia-utils or vulkan-swrast
rustup default stable   # rust-toolchain.toml then fetches the pinned toolchain
```

For saved passwords and the Download folder picker you also need a Secret Service provider (`gnome-keyring`, `kwallet` or `keepassxc`) and the desktop portal (`xdg-desktop-portal` with a backend such as `xdg-desktop-portal-gtk`, `-hyprland`, `-gnome` or `-kde`). X11 sessions also need `libx11 libxcursor libxi libxkbcommon-x11`. Omarchy has all of these already.

To build and try it without installing:

```sh
./build.sh                       # checks the packages above and lists any missing; installs nothing
./dist/linux/local-email-client
```

To install it so it shows up in the app launcher (`/usr/bin/local-email-client` and `/usr/share/applications/local-email-client.desktop`), build the package from the committed code:

```sh
cd packaging/arch && makepkg -si
```

On Linux the database is `~/.local/share/local-email-client/mail.db` (`$XDG_DATA_HOME`) and an `accounts.json` to import is read from `~/.config/local-email-client/` (`$XDG_CONFIG_HOME`). `LOCAL_EMAIL_CLIENT_DB` and `LOCAL_EMAIL_CLIENT_CONFIG` override both, as on macOS. Passwords are kept in the Secret Service's default collection (the login keyring), one item per account, with the attributes `xdg:schema dev.rune.Credential` and `service local-email-client:...`; `secret-tool search xdg:schema dev.rune.Credential` lists them. Without a running Secret Service provider, saving an account reports that the password could not be saved. The Download folder button opens the desktop portal's folder chooser; without a portal it shows "Folder dialog failed". On Linux the MCP client config points at the binary you run, for example `/usr/bin/local-email-client`.

## Build and run (Windows 11 x64)

The app draws with Direct3D 12. Build prerequisites:

- [rustup](https://rustup.rs) with the default `x86_64-pc-windows-msvc` host; `rust-toolchain.toml` then fetches the pinned toolchain.
- The MSVC build tools: Visual Studio 2022 (Community is enough) or the Build Tools for Visual Studio 2022, with the "Desktop development with C++" workload (MSVC x64 compiler and a Windows SDK). SQLite and `ring` are compiled from C.
- Git (for the `rune` dependency).

From PowerShell (or a "Developer PowerShell for VS 2022" if cargo cannot find the MSVC linker):

```powershell
cargo run --release            # build and start it
.\build.ps1                    # or package it: dist\local-email-client-<version>-windows-x64.zip
```

Under Git Bash, `./build.sh` makes the same zip. Git's own `/usr/bin/link.exe` is not the MSVC linker; `build.sh` points cargo at the MSVC one when that one comes first on `PATH`. For a plain `cargo build` in Git Bash, use a Developer PowerShell instead or set `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER` to MSVC's `link.exe`.

The zip is portable: unzip it anywhere and run `local-email-client.exe`; there is no installer. The database is `%LOCALAPPDATA%\local-email-client\mail.db` and an `accounts.json` to import is read from `%APPDATA%\local-email-client\`. `LOCAL_EMAIL_CLIENT_DB` and `LOCAL_EMAIL_CLIENT_CONFIG` override both, as on macOS. Passwords are kept in Windows Credential Manager (Windows Credentials, generic credentials named `local-email-client:...`). Message files are named so that ids differing only in upper and lower case, and ids such as `CON` or `NUL`, never collide on NTFS; a Download folder copied from macOS or Linux is renamed to these names on the first fetch. The MCP client config points at the `.exe` you run.

## MCP server (read-only)

LLM agents can read your mail through MCP. `local-email-client --mcp` runs a read-only MCP server over stdio. It opens the database read-only, at `$LOCAL_EMAIL_CLIENT_DB` or the app's `mail.db` (`~/Library/Application Support/local-email-client/` on macOS, `~/.local/share/local-email-client/` on Linux, `%LOCALAPPDATA%\local-email-client\` on Windows). It has three tools: `list_accounts`, `list_messages` (folder `INBOX` or `SENT`, the app's search syntax, at most 200 results) and `read_message` (headers and text body). Agents cannot send, delete, move, flag or mark mail read.

It is off by default. In Settings › MCP, turn it on and tick the accounts agents may read. Then copy the client config shown there into your MCP client, for example:

```json
{ "mcpServers": { "local-email-client": { "command": "/Applications/Local Email Client.app/Contents/MacOS/local-email-client", "args": ["--mcp"] } } }
```
