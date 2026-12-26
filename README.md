# Local Email Client

A small desktop app for macOS, Arch Linux and Windows 11 (x64) that downloads mail from POP3 and IMAP accounts and saves each message as a `.eml` file. It also sends plain-text mail over SMTP (Compose, or `n`) and keeps a Sent folder: a copy of each message it sends, plus the server's Sent mailbox for IMAP accounts. HTML mail is shown formatted (a button switches to its plain-text version), with images sent inside the message; remote images stay blocked until you trust their domain from the banner above the message; a trusted domain also covers its subdomains, but a domain shared by many sites (any public suffix, such as `co.uk` or `github.io`) can't be trusted: trust the site itself, such as `example.co.uk` or `user.github.io` (Settings › Images lists and removes trusted domains). It has no attachments, HTML composing, reply or forward.

Mail is checked at launch, when you press Fetch now, and, while "Fetch every 5 seconds" (under Fetch now) is on, automatically for every account 5 seconds after its last check ended. The switch is on by default and remembered. An account whose checks fail waits longer between automatic checks (10 s, 20 s, 40 s… up to 5 minutes) until one succeeds. While automatic checks are on, an IMAP account keeps one signed-in connection open and reuses it, so it signs in again only when that connection has dropped or its server, username or password changed; switching automatic checks off closes these connections. POP3 accounts sign in for every check, because a POP3 session only sees the mail that was there when it signed in.

## Build (macOS)

```sh
./build.sh
open "dist/Local Email Client.app"   # or drag it into /Applications
```

Passwords are kept in the macOS login Keychain, keyed by account rather than by app. Outgoing mail (SMTP) signs in with the same username and password as incoming mail; the outgoing server, port and security (SSL/TLS on 465 or STARTTLS on 587) are set when adding an account and can be changed in Settings › Accounts. The ad-hoc signature changes with every build, so after a rebuild (or when switching between `cargo run` and the app), macOS may ask once to allow access to a saved password. Choose "Always Allow".

## Build and install (Arch Linux)

To build it and install it for your user, so it opens from the app launcher (SUPER+SPACE on Omarchy) like any other app, run this once in the checkout (no root needed; on plain Arch, install the prerequisites below first):

```sh
./build.sh --install
```

This puts the app in `~/.local/bin/local-email-client`, its launcher entry in `~/.local/share/applications/local-email-client.desktop` and its icon in `~/.local/share/icons/hicolor/scalable/apps/` (under `$XDG_DATA_HOME` if set). The launcher entry points at the binary by its full path, so it starts even when `~/.local/bin` is not on your `PATH`. Run without `--install` from a terminal, `./build.sh` asks at the end whether to install; run from a script or another program it never asks and never installs. An already built `dist/linux` installs without rebuilding: `./dist/linux/install.sh`.

- **Update:** `git pull`, then `./build.sh --install` again. It replaces the installed copy in place, also while the app is open; quit and reopen it to use the new version.
- **Uninstall:** `./dist/linux/install.sh --uninstall` (or `packaging/linux/install.sh --uninstall` without a build). It removes only those three files. Your mail (`~/.local/share/local-email-client`), settings (`~/.config/local-email-client`) and saved passwords are kept.

The app runs on Wayland and X11 and draws with Vulkan. Build prerequisites and the libraries it loads at run time:

```sh
sudo pacman -S --needed rustup base-devel git wayland libxkbcommon fontconfig vulkan-icd-loader
# plus your GPU's Vulkan driver: vulkan-radeon, vulkan-intel, nvidia-utils or vulkan-swrast
rustup default stable   # rust-toolchain.toml then fetches the pinned toolchain
```

For saved passwords and the Download folder picker you also need a Secret Service provider (`gnome-keyring`, `kwallet` or `keepassxc`) and the desktop portal (`xdg-desktop-portal` with a backend such as `xdg-desktop-portal-gtk`, `-hyprland`, `-gnome` or `-kde`). X11 sessions also need `libx11 libxcursor libxi libxkbcommon-x11`. Omarchy has all of these already.

To build and try it without installing:

```sh
./build.sh < /dev/null           # checks the packages above and lists any missing; installs nothing
./dist/linux/local-email-client
```

Alternatively, install it system-wide as a pacman package (`/usr/bin/local-email-client`, `/usr/share/applications/local-email-client.desktop` and the icon), built from the committed code; `sudo pacman -R local-email-client` removes it. If both are installed, the per-user copy takes precedence in the launcher:

```sh
cd packaging/arch && makepkg -si
```

On Linux the database is `~/.local/share/local-email-client/mail.db` (`$XDG_DATA_HOME`) and an `accounts.json` to import is read from `~/.config/local-email-client/` (`$XDG_CONFIG_HOME`). `LOCAL_EMAIL_CLIENT_DB` and `LOCAL_EMAIL_CLIENT_CONFIG` override both, as on macOS. Passwords are kept in the Secret Service's default collection (the login keyring), one item per account, with the attributes `xdg:schema dev.rune.Credential` and `service local-email-client:...`; `secret-tool search xdg:schema dev.rune.Credential` lists them. Without a running Secret Service provider, saving an account reports that the password could not be saved. The Download folder button opens the desktop portal's folder chooser; without a portal it shows "Folder dialog failed". On Linux the MCP client config points at the binary you run, for example `~/.local/bin/local-email-client` (written out in full) or `/usr/bin/local-email-client`.

## Build and run (Windows 11 x64)

The app draws with Direct3D 12. Build prerequisites:

- [rustup](https://rustup.rs) with the default `x86_64-pc-windows-msvc` host; `rust-toolchain.toml` then fetches the pinned toolchain.
- The MSVC build tools: Visual Studio 2022 (Community is enough) or the Build Tools for Visual Studio 2022, with the "Desktop development with C++" workload (MSVC x64 compiler and a Windows SDK). SQLite and `ring` are compiled from C.
- Git (for the `rune` dependency).

To package it as `dist\local-email-client-<version>-windows-x64.zip`, double-click `build.cmd`, or run `build` in cmd, `.\build.cmd` in PowerShell (`.\build.ps1` works too where the execution policy allows scripts), or `./build.sh` in Git Bash. They all make the same zip.

`build.ps1` (which `build.cmd` runs) and `build.sh` find MSVC's `link.exe` themselves:
- If the first `link.exe` on `PATH` is not MSVC's (Git's own `usr\bin\link.exe` is not a linker) or there is none, they locate Visual Studio with `vswhere` and point cargo at its linker for that run only.
- No Developer PowerShell is needed, and no setting is changed.
- Without the MSVC build tools they say so and stop.

To build and start it directly with `cargo run --release`, use PowerShell or cmd. If cargo picks up Git's `link.exe` there (Git's `usr\bin` on `PATH`), use a "Developer PowerShell for VS 2022" or set `CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER` to MSVC's `link.exe`.

The Windows exe is a GUI app, so double-clicking it opens no console window. Typed in a terminal with arguments (`--help`, `--scene`), it prints to that terminal, but cmd and PowerShell do not wait for a GUI app: the prompt returns at once and the output can appear after it. To wait for it and capture the output:
- PowerShell: `.\local-email-client.exe --help | Out-String`
- cmd: `start "" /wait local-email-client.exe --help`

The zip is portable: unzip it anywhere and run `local-email-client.exe`; there is no installer. The database is `%LOCALAPPDATA%\local-email-client\mail.db` and an `accounts.json` to import is read from `%APPDATA%\local-email-client\`. `LOCAL_EMAIL_CLIENT_DB` and `LOCAL_EMAIL_CLIENT_CONFIG` override both, as on macOS. Passwords are kept in Windows Credential Manager (Windows Credentials, generic credentials named `local-email-client:...`). Message files are named so that ids differing only in upper and lower case, and ids such as `CON` or `NUL`, never collide on NTFS; a Download folder copied from macOS or Linux is renamed to these names on the first fetch. The MCP client config points at the `.exe` you run.

## MCP server (read-only)

LLM agents can read your mail through MCP. `local-email-client --mcp` runs a read-only MCP server over stdio. It opens the database read-only, at `$LOCAL_EMAIL_CLIENT_DB` or the app's `mail.db` (`~/Library/Application Support/local-email-client/` on macOS, `~/.local/share/local-email-client/` on Linux, `%LOCALAPPDATA%\local-email-client\` on Windows). It has three tools: `list_accounts`, `list_messages` (folder `INBOX` or `SENT`, the app's search syntax, at most 200 results) and `read_message` (headers and text body). Agents cannot send, delete, move, flag or mark mail read.

It is off by default. In Settings › MCP, turn it on and tick the accounts agents may read. Then copy the client config shown there into your MCP client, for example:

```json
{ "mcpServers": { "local-email-client": { "command": "/Applications/Local Email Client.app/Contents/MacOS/local-email-client", "args": ["--mcp"] } } }
```
