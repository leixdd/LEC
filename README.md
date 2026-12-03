# Local Email Client

A small macOS desktop app that downloads mail from POP3 and IMAP accounts and saves each message as a `.eml` file.

## Build

```sh
./build.sh
open "dist/Local Email Client.app"   # or drag it into /Applications
```

Passwords are kept in the macOS login Keychain, keyed by account rather than by app. The ad-hoc signature changes with every build, so after a rebuild (or when switching between `cargo run` and the app), macOS may ask once to allow access to a saved password. Choose "Always Allow".
