# ILOADER.md - harness SOP

## Analysis
- iloader is a Tauri 2 app (React front end, Rust back end in `src-tauri/src`).
- Back end engine: `isideload` (Apple developer API, signing, install) and `idevice` (usbmuxd, lockdown, house arrest).
- No CLI exists; every action is a `#[tauri::command]` bound to `AppHandle`/`Window`/`State`, so it cannot be called headless.
- State: in-memory `Sideloader` (logged-in account) and selected device with pairing file; credentials in the OS keyring; settings in `data.json` (tauri store).

## GUI action -> CLI mapping
| GUI | Tauri command | CLI |
|---|---|---|
| Device list | `list_devices` | `device list` |
| Pick device | `set_selected_device` | `session select-device` |
| Sign in | `login_new` / `login_stored` | `session set-account` + `ILOADER_PASSWORD` |
| Install IPA | `sideload_operation` | `install` |
| (no GUI button; signing step of Install IPA) | `Sideloader::sign_app` | `sign IPA [OUTPUT] [--udid] [--force]` |
| Install SideStore | `install_sidestore_operation` | `install-sidestore [--nightly] [--live-container] [--udid]` |
| Certificates | `get_certificates`, `revoke_certificate` | `account certs`, `account revoke-cert` |
| App IDs | `list_app_ids`, `delete_app_id` | `account app-ids`, `account delete-app-id` |
| Export pairing file | `export_pairing_cmd` | `device export-pairing [OUTPUT] [--udid] [--force]` |
| Pairing apps list | `installed_pairing_apps` | `device pairing-apps [--udid]` |
| Place pairing file | `place_pairing_cmd` | `device place-pairing APP [--udid]` |
| Reset stored pairing | `delete_stored_rppairing` | `device reset-pairing [--udid]` |
| (pairing status) | `has_stored_rppairing` | `rppairingCached` field of `device list` |
| Reset anisette | `reset_anisette_state` | `session reset-anisette` (CLI's own identity only) |

## Architecture
`cli_anything/iloader/iloader_cli.py` (Click + REPL) -> `core/` (session, IPA) -> `utils/iloader_backend.py` -> `iloader-helper` (Rust, one JSON document per call).

## Known gaps
- Not ported: keyring storage, team selection, interactive max-certs prompt (the helper aborts instead of revoking).
- `device export-pairing` / `place-pairing` cache their RemotePairing record (iOS 17.4+) in the helper's data dir, not the GUI keyring, so the device ends up with one host pairing for the GUI and one for the CLI.
- `install` gives isideload the GUI's full pairing file (wifi debugging on, RemotePairing merged) only for AltStore, the one app it embeds the file into; any other IPA gets the bare lockdown record, which isideload ignores. So only an AltStore install can wait for Trust.
- The helper data dir (certificate key, anisette identity, RemotePairing keys) is made `0700` on Unix and exported pairing files `0600`. On Windows no ACL is set: files inherit their folder's, which is private for the default data dir under `%USERPROFILE%` but not for exports to, or an `ILOADER_CLI_HOME` in, a shared folder such as `C:\RustProjects`.
- `sign` embeds no pairing file, so a signed SideStore IPA still needs `device place-pairing SideStore` after install. Free-account profiles only cover devices registered on the team: pass `--udid` (or select a device) for the target device.
- The helper logs in on every call (no long-lived daemon), so each account command may need a 2FA code.
