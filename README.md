# opencode3

A small native Rust launcher and self-updater for the OpenCode native client (`anomalyco/opencode` `cli-rs` releases). Run `opencode3` instead of the raw client binary: it launches your installed OpenCode, keeps it current in the background, verifies every download, and keeps your existing install safe while it works.

No fork of OpenCode. No telemetry. One static binary, ~2.7 MB, no runtime dependencies beyond a Bun installation for TypeScript plugins (see [Bun](#bun--opencode_bun)).

## Support matrix

| Platform | Arch | Status |
| --- | --- | --- |
| Windows | x86_64 | Primary. Used daily by the maintainer. |
| Linux | x86_64, aarch64 | Implemented + CI-built on every release. |
| macOS | x86_64, aarch64 | Implemented + CI-built on every release. |

Upstream ships no Windows ARM64 or musl Linux build; on those targets `maintain` reports that clearly instead of guessing.

## Quickstart

1. Download the binary for your platform from the [latest release](https://github.com/nathwn12/opencode3-wrapper/releases/latest) — e.g. `opencode3-x86_64-pc-windows-msvc.exe`, `opencode3-x86_64-unknown-linux-gnu`, `opencode3-aarch64-apple-darwin`.
2. Put it on your PATH, **or** run `./opencode3 install-shim` to copy it into the default bin directory (`~/.local/bin`, or your Scoop bin on Windows when present). Make sure that directory is on your PATH.
3. First run downloads the native client:

   ```sh
   opencode3 maintain   # installs the latest cli-rs client (verified, with backup)
   opencode3 doctor     # health report: every line should PASS
   opencode3            # launch — this is your normal entry point from now on
   ```

From then on, plain `opencode3 [args...]` launches OpenCode with inherited stdio and the child's exit code, and quietly refreshes the client in the background at most once per 20 hours.

### If you already have OpenCode installed

Point the wrapper at it instead of downloading: set `OPENCODE3_INSTALL_DIR` to the folder containing `opencode-native[.exe]`. `maintain` will adopt that version as current when it matches the latest upstream release, and manage updates from there.

## Modes

The first argument selects the mode. Any other first argument is passed through to the native client with all remaining arguments.

| Invocation | Behavior |
| --- | --- |
| `opencode3 [args...]` | Launch. Missing client → `maintain` inline first. Stale check (≥20h) → detached background `maintain`, then launch immediately. |
| `opencode3 maintain` | Full updater (below). The only mode that swaps the install folder. Never writes the bin directory. |
| `opencode3 check` | Installed vs latest + system status. Network: releases API only. No download, no swap. |
| `opencode3 doctor` | Local-only health report (no network). PASS/WARN/FAIL lines; nonzero exit only on FAIL. |
| `opencode3 version` | Wrapper version + native client version. |
| `opencode3 selftest` | Downloads latest to a staging folder, verifies hash + `--version`, deletes staging. Install untouched. |
| `opencode3 install-shim` | Copies this binary into the bin directory as `opencode3` so it lands on your PATH. |
| `opencode3 compat [--check]` | Plugin TUI compat layer (below). Explicit only; `maintain` never applies it. |

Exit codes: `0` ok / up-to-date / deferred, `1` failure. `doctor` is nonzero only on FAIL; `compat` misuse exits `2`.

## How maintain works

1. **Lock.** Single-run lock file (stale after 2h may be stolen). If held: log `DEFERRED`, exit 0.
2. **Latest.** GitHub releases API for `anomalyco/opencode`, tags `cli-rs-v*`, maximum by semver (prerelease ordering respected).
3. **Originals guardrail.** SHA256 baseline for any pre-existing `opencode`/`opencode2` binaries in the bin dir. Mismatch warns; the wrapper never writes those files.
4. **Up-to-date?** Latest == installed and runnable → stamp last-check, exit 0.
5. **Running?** If a native client session is active, defer (exit 0). The next run retries.
6. **Download.** Platform tarball + `SHA256SUMS` into staging. Verify against both the API digest and the sums file. Mismatch cleans staging, exits 1.
7. **Verify staged.** Unpack, require the staged binary to run and report exactly the latest version.
8. **Swap with rollback.** Current install → `backups/<timestamp>-v<old>`; staged payload → install dir. Any failure swaps the backup back. Re-verify `--version` after the swap.
9. **Prune** to the newest 2 backups (only timestamp-prefixed dirs directly under the backups root are ever deleted).

The client and its bundled sibling server always move together — never split or replace the sibling alone.

## Plugin compat layer

The native client loads TUI plugins differently from the server. `compat` inventories the global plugins directory and your configured npm plugins, and can generate inert TUI stubs for directory plugins that have no TUI entry:

```sh
opencode3 compat --check   # report only, zero writes
opencode3 compat           # write stubs (idempotent; never overwrites an existing tui.*)
```

Per-directory lines: `HAS-TUI`, `STUBBED <path>`, `WOULD-STUB`, `SKIP-NOT-PLUGIN`, `WARN bad-package-json …`. Configured npm plugins are classified `CONFIGURED-HAS-TUI` / `CONFIGURED-SERVER-ONLY` / `CONFIGURED-NOT-FOUND` (server-only packages are intentionally not shimmed). `doctor` prints the same inventory and names the remedy for any missing TUI.

> Reload caution: applying writes reloads both hosts. Run `compat` (apply) in a coordinated window with your TUI exited. Rollback: delete the generated `tui.js` stubs.

## Bun / OPENCODE_BUN

TypeScript plugins need a Bun runtime. The native client resolves it via `OPENCODE_BUN`, then its bundled server, then PATH. Wrapper defense-in-depth for the launched child only: respect a set `OPENCODE_BUN` exactly; when unset, inject the first existing candidate (`~/.bun/bin/bun`, Homebrew paths, Scoop on Windows, then PATH). The wrapper never sets persistent user/machine variables. `doctor` prints the effective source and warns on relative or missing values.

## Paths and environment overrides

Defaults derive from `~/.config/opencode` (your existing OpenCode config home) on every platform. Nothing is tied to a specific user or machine.

| Env var | Default |
| --- | --- |
| `OPENCODE3_ROOT` | `~/.config/opencode` |
| `OPENCODE3_INSTALL_DIR` | `<root>/tools/opencode-native` |
| `OPENCODE3_STATE_DIR` | `<root>/tools/opencode3-wrapper/state` |
| `OPENCODE3_BACKUPS_DIR` | `<root>/tools/opencode-native-backups` |
| `OPENCODE3_BIN_DIR` | Scoop bin (`<scoop>/persist/bun/bin`) when present on Windows, else `~/.local/bin` |
| `OPENCODE3_PLUGINS_DIR` | `<root>/plugins` |

State (all under the state dir): `wrapper.log` (rotates at 2 MB), `last-check.json`, `maintain.lock`, `originals-baseline.json`, transient `staging-*` folders (always deleted).

## Build from source

Requires a Rust toolchain (stable) — `ring` (via rustls) builds on Windows MSVC, Linux, and macOS.

```sh
cargo test
cargo build --release
./target/release/opencode3 doctor
```

Dependencies are pure-Rust where it matters: `ureq`+rustls (HTTP), `tar`+`flate2` (archives, no system tar), `sha2`, `semver`, `serde_json`, `anyhow`, `chrono`. Versions are pinned by `Cargo.lock`.

## Rollback and uninstall

- **Wrapper:** remove `opencode3` from your PATH/bin dir and delete the state dir. Your OpenCode install is untouched by uninstalling the wrapper.
- **A bad client update:** `maintain` already rolled back automatically. To pin an older client manually, rename the newest folder in the backups dir back to the install dir.
- **Scheduled/background refresh:** there is none built in beyond the 20h launch throttle. For unattended updates, schedule `opencode3 maintain` yourself (daily is plenty); it defers safely while a session is running.

## License

MIT. OpenCode itself is MIT by its authors (`anomalyco/opencode`); this wrapper is an independent launcher/updater and is not affiliated with the OpenCode project.
