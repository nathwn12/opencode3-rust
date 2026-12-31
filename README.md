<div align="center">

# opencode3

**Launch OpenCode, keep it updated, and keep a working install — with one small native binary (~4 MB on Windows; 4.0–6.5 MB across v0.3.2 builds).**

Native Rust launcher and self-updater for the OpenCode native client (`anomalyco/opencode` `cli-rs` releases). Run `opencode3` instead of the raw binary: it launches your installed client, refreshes it quietly in the background, verifies every download, and rolls back on failure.

[![CI](https://github.com/nathwn12/opencode3-rust/actions/workflows/ci.yml/badge.svg)](https://github.com/nathwn12/opencode3-rust/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](#license)

[Quick start](#quick-start) • [Modes](#modes) • [How maintain works](#how-maintain-works) • [Plugin compat](#plugin-compat-layer) • [Config](#paths-and-environment-overrides) • [Build](#build-from-source) • [Rollback](#rollback-and-uninstall)

</div>

Not a fork of OpenCode. No telemetry. No runtime dependencies beyond Bun for TypeScript plugins ([Bun / OPENCODE_BUN](#bun--opencode_bun)).

- **Using it?** [Quick start](#quick-start), then `opencode3 [args...]` as your normal entry point.
- **Adopting an existing install?** [If you already have OpenCode installed](#if-you-already-have-opencode-installed).
- **Maintaining or contributing?** [Modes](#modes), [How maintain works](#how-maintain-works), [Build from source](#build-from-source).

## Quick start

1. Choose your platform’s binary from the [latest release](https://github.com/nathwn12/opencode3-rust/releases/latest). For Windows x64, download v0.3.2 with PowerShell in an empty folder.

   ```powershell
   Invoke-WebRequest -Uri 'https://github.com/nathwn12/opencode3-rust/releases/download/v0.3.2/opencode3-x86_64-pc-windows-msvc.exe' -OutFile .\opencode3.exe
   ```

2. From that folder, run `.\opencode3.exe install-shim` in PowerShell. On Linux or macOS, rename the download to `opencode3`, run `chmod +x ./opencode3`, then run `./opencode3 install-shim`. Ensure the printed [bin directory](#paths-and-environment-overrides) is on your PATH. You can also place the renamed executable directly in a directory on your PATH.
3. Install the native client and check health:

```sh
opencode3 maintain   # installs the latest cli-rs client (verified, with backup)
opencode3 doctor     # health report + auto-heal of safe local state
opencode3            # launch — your normal entry point from now on
```

```text
$ opencode3 version
opencode3-wrapper v0.3.2
opencode-native   v0.1.0-preview.9
```

From then on, plain `opencode3 [args...]` launches OpenCode with inherited stdio and the child's exit code, and refreshes the client in the background at most once per 20 hours.

### If you already have OpenCode installed

Set `OPENCODE3_INSTALL_DIR` to the folder containing `opencode-native[.exe]`. `maintain` adopts that version as current when it matches the latest upstream release, then manages updates from there.

## Support matrix

| Platform | Arch | Status |
| --- | --- | --- |
| Windows | x86_64 | Primary. Used daily by the maintainer. Built by the current release workflow. |
| Windows | aarch64 | Upstream ships an `aarch64-pc-windows-msvc` asset (preview.9+); the wrapper selects it when built for that target. Release CI does not publish that build yet. |
| Linux | x86_64 (gnu) | Published in v0.3.2. The current release workflow omits this target. |
| Linux | x86_64 (musl) | Upstream ships an `x86_64-unknown-linux-musl` asset; the wrapper selects it when built for a musl target. Release CI does not publish that build yet. |
| Linux | aarch64 (gnu) | Upstream ships an `aarch64-unknown-linux-gnu` asset; the wrapper selects it when built for that target. Release CI does not publish that build yet. |
| Linux | aarch64 (musl) | Upstream ships an `aarch64-unknown-linux-musl` asset; the wrapper selects it when built for a musl target. Release CI does not publish that build yet. |
| macOS | x86_64, aarch64 | Both published in v0.3.2. The current release workflow omits both targets. |

The [v0.3.2 release](https://github.com/nathwn12/opencode3-rust/releases/tag/v0.3.2) includes four wrapper builds. The current release workflow builds only Windows x86_64. Wrappers built for other supported targets select the corresponding upstream assets automatically.

## Modes

The first argument selects the mode. Any other first argument passes through to the native client with all remaining arguments. Wrapper modes reject unexpected extra arguments with exit `2`.

| Invocation | Behavior |
| --- | --- |
| `opencode3 [args...]` | Launch. Missing client → `maintain` inline first. Stale check (≥20h) → detached background `maintain`, then launch immediately. |
| `opencode3 maintain` | Full updater (below). The only mode that swaps the install folder. Never writes the bin directory. |
| `opencode3 update` | Same updater, named for the job: installs the latest upstream client when newer, and reports `repaired: reinstalled vX` when the install was rewritten at the same version (for example healing a non-runnable install). Only a real up-to-date check prints `up to date`. |
| `opencode3 check` | Installed vs latest + system status. Network: releases API only. No download, no swap. |
| `opencode3 doctor` | Local-only health report that also heals safe local state (log rotation, backups dir, shim copy, originals baseline). `✓`/`!`/`✗` lines; healed fixes print `↻`; nonzero exit only on FAIL. `--heal` accepted (healing is the default). |
| `opencode3 version` | Wrapper version + native client version. |
| `opencode3 selftest` | Downloads latest to a staging folder, verifies hash + `--version`, deletes staging. Install untouched. |
| `opencode3 install-shim` | Copies this binary into the bin directory as `opencode3` (`opencode3.exe` on Windows). Add that directory to your PATH if needed. |
| `opencode3 compat [--check] [--stub]` | Plugin TUI compat layer (below). Explicit only; `maintain` never applies it. |

Exit codes: `0` ok / up-to-date / deferred, `1` failure, `2` usage error (unexpected arguments to a wrapper mode, `compat` misuse). `doctor` is nonzero only on FAIL.

## How maintain works

```text
opencode3 ──► installed and fresh? ──yes──► launch OpenCode (exit code passed through)
              │ no / stale ≥20h
              ▼
      maintain: lock → latest → download → verify → swap (rollback on failure) → prune
```

1. **Lock.** Single-run lock file (stale after 2h may be stolen). If held: log `DEFERRED`, exit 0. Once held, stale `staging-<pid>-<secs>-<micros>` folders from other processes older than 2h are pruned (`selftest` prunes too).
2. **Latest.** GitHub releases API for `anomalyco/opencode`, tags `cli-rs-v*`, maximum by semver (prerelease ordering respected).
3. **Originals guardrail.** SHA256 baseline for any pre-existing `opencode`/`opencode2` binaries in the bin dir. Mismatch warns; the wrapper never writes those files.
4. **Up-to-date?** Latest == installed and runnable → stamp last-check, exit 0.
5. **Running?** If a native client session is active, defer (exit 0). The next run retries.
6. **Download.** Platform tarball + `SHA256SUMS` into staging. Verify against both the API digest and the sums file. Mismatch cleans staging, exits 1.
7. **Verify staged.** Unpack, require the staged binary to run and report exactly the latest version.
8. **Swap with rollback.** Current install → `backups/<timestamp>-v<old>`; staged payload → install dir. Any failure swaps the backup back. Re-verify `--version` after the swap.
   - **Cross-volume safe:** if a rename crosses devices, copy to a temp sibling on the destination volume and rename into place; remove the source only after that commit. A failed restore keeps and logs the backup path.
   - **Symlink privilege:** during a copy, Windows `ERROR_PRIVILEGE_NOT_HELD` (raw 1314, no symlink privilege or Developer Mode) skips that symlink and continues; every other symlink error fails the copy.
9. **Prune** to the newest 2 backups (only timestamp-prefixed dirs directly under the backups root are ever deleted).

The client and its bundled sibling server always move together — never split or replace the sibling alone.

## Plugin compat layer

The compat layer mirrors how upstream loads plugins (carrier model from `anomalyco/opencode` `packages/cli-rs/docs/plugins.md`), validates with upstream's own checker, and writes only where upstream still needs help.

```sh
opencode3 compat --check   # inventory + validation report, zero writes
opencode3 compat           # same report; writes only on older natives (see below)
opencode3 compat --stub    # force legacy missing-TUI stub generation
```

| Line | Meaning |
| --- | --- |
| `HAS-TUI <source>` | Directory plugin with a TUI entry (or `./tui` export). Upstream's JS-host compat layer runs it natively; wrapper does nothing. |
| `SCRIPT-OK / SCRIPT-INVALID` | `plugin.toml` contract 2.x script plugin, validated by running `opencode-native plugin check <dir>` (upstream's own compile/type check). Invalid lines quote upstream's first error line. |
| `NATIVE-SKIPPED` | Directory ships `plugin.so/.dylib/.dll`. Upstream does not load native libraries; reported, never stubbed. |
| `SERVER-ONLY` | Plugin-like directory with no TUI entry. On natives ≥ `0.1.0-preview.6` the upstream loader handles these cleanly (verified experimentally), so nothing is written. On older natives `compat` still generates the inert stub as before; `--stub` forces that legacy behavior on any version. |
| `SKIP-NOT-PLUGIN` | Hidden entries, `node_modules`, layouts with no plugin markers, symlinked plugin directories (not followed). |
| `CONFIGURED-*` | Plugins listed in `opencode.jsonc` / `cli.json`, classified from the installed package cache: `HAS-TUI`, `SERVER-ONLY`, or `NOT-FOUND`. |

**Rules that never change:**

- An existing `tui.*` is never overwritten.
- Unknown compat arguments exit `2` with zero writes.
- `maintain` never applies compat (writes reload both hosts, so it stays an explicit operator action).
- Project `.opencode/plugins` directories are never written (that would flip upstream approval hashes); the scan covers the global plugins directory only.

`doctor` prints the same carrier counts and additionally scans the tail of upstream's log (`<data>/opencode/log`) for `failed to load plugin` lines, warning with count and latest line when present.

> **Reload caution:** `compat --stub` writes reload both hosts. Run it in a coordinated window with your TUI exited. Rollback: delete the generated `tui.js` stubs.

## Bun / OPENCODE_BUN

TypeScript plugins need a Bun runtime. The native client resolves it via `OPENCODE_BUN`, then its bundled server, then PATH. Wrapper defense-in-depth for the launched child only:

- **Set `OPENCODE_BUN`:** respected exactly as given.
- **Unset:** inject the first existing candidate — on Windows: Scoop `current`, the highest versioned Scoop install, then `scoop\shims\bun.exe`; elsewhere: `~/.bun/bin/bun`, `/opt/homebrew/bin/bun`, `/usr/local/bin/bun`, then `bun` on PATH.
- **Never persistent:** the wrapper does not set user/machine environment variables. `doctor` prints the effective source and warns on relative or missing values.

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
| `GITHUB_TOKEN` / `GH_TOKEN` | unset (unauthenticated GitHub API: 60 requests/hour per IP) |

Set `GITHUB_TOKEN` (or `GH_TOKEN`) to authenticate releases-API calls and avoid the unauthenticated rate limit. The token is sent only to `api.github.com`, never to asset download URLs.

State (all under the state dir): `wrapper.log` (rotates at 2 MB), `last-check.json`, `maintain.lock`, `originals-baseline.json`, transient `staging-*` folders (always deleted).

## Build from source

Requires a Rust toolchain (stable) — `ring` (via rustls) builds on Windows MSVC, Linux, and macOS.

```sh
cargo test --locked
cargo build --release --locked
./target/release/opencode3 doctor
```

> **Optional — Whizzler:** `whizzler build --release` is a drop-in cargo
> replacement (same `Cargo.toml`/`Cargo.lock`; revert per-build with
> `--codegen llvm` or plain `cargo`).

Dependencies are pure-Rust where it matters: `ureq`+rustls (HTTP), `tar`+`flate2` (archives, no system tar), `sha2`, `semver`, `serde_json`, `anyhow`, `chrono`. Versions are pinned by `Cargo.lock`.

## Rollback and uninstall

- **Wrapper:** remove `opencode3` from your PATH/bin dir and delete the state dir. Your OpenCode install is untouched by uninstalling the wrapper.
- **A bad client update:** `maintain` already rolled back automatically. To pin an older client manually, rename the newest folder in the backups dir back to the install dir.
- **Scheduled/background refresh:** none built in beyond the 20h launch throttle. For unattended updates, schedule `opencode3 maintain` yourself (daily is plenty); it defers safely while a session is running.

## Troubleshooting

- **A launch did nothing and a background refresh was deferred:** a native client session was running, so `maintain` exited `0` with `DEFERRED`. Exit the session and relaunch — the next run retries automatically.
- **Downloads fail with a GitHub rate-limit error:** unauthenticated releases-API calls are limited per IP. Set `GITHUB_TOKEN` (or `GH_TOKEN`) — it is sent only to `api.github.com`, never to asset download URLs.
- **Something looks off locally:** run `opencode3 doctor` — it reports health and heals safe local state (log rotation, backups dir, shim copy, originals baseline), printing `✓`/`!`/`✗` lines. Nonzero exit only on FAIL.
- **Want to check freshness without changing anything:** `opencode3 check` compares installed vs latest using the releases API only — no download, no swap.
- **Exit `2`:** unexpected extra arguments to a wrapper mode, or `compat` misuse. Wrapper modes take no extra arguments; anything else passes through to the native client.

## License

MIT. OpenCode itself is MIT by its authors (`anomalyco/opencode`); this wrapper is an independent launcher/updater and is not affiliated with the OpenCode project.
