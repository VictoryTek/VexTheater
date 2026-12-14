# AGENTS.md
**VexTheater** — full-screen TV launcher for GNOME (the HTPC "theater mode" of vexos-nix). Languages: Rust, Nix. Frameworks: GTK4 (gtk-rs 0.11), libadwaita (0.9), serde. Package manager(s): Cargo (`Cargo.lock`), Nix flakes (`flake.lock`).

## Commands

Build:
- `CARGO_TARGET_DIR=$HOME/.cache/vextheater/target nix develop path:. -c cargo build`
- Package: `nix build path:.`

Test:
- `CARGO_TARGET_DIR=$HOME/.cache/vextheater/target nix develop path:. -c cargo test`

Preflight (final gate): `bash scripts/preflight.sh`
Fast verify (also run by the Stop hook): `bash scripts/dev.sh bash -c 'cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo build && cargo test'`
Any other cargo command: `bash scripts/dev.sh cargo …` (devShell plus out-of-repo `CARGO_TARGET_DIR`; one call per step costs one Nix store copy, so chain steps with `bash -c`).

## Repository

- Key directories:
  - `src/` — the launcher (GApplication, config schema and validation, window/UI, app launch lifecycle, GNOME settings, theater/desktop mode state)
  - `data/` — desktop file, AppStream metainfo, icon, `style.css`, gresource manifest (compiled by `build.rs`)
  - `nix/` — `package.nix` (rustPlatform.buildRustPackage), `module.nix` (`programs.vextheater`: install, `autostart` as a systemd user service in graphical-session.target, `settings` → `/etc/vextheater/config.json`)
- Architecture: the launcher is a fullscreen window in the GNOME session. Tile apps run in their own `systemd-run --user --scope` so the home action can stop the whole app; closing it returns focus to the launcher. Sizes are logical pixels; GNOME's display scale handles 4K.
- Constraints:
  - CI: GitHub Actions (`ubuntu-latest` + `cachix/install-nix-action`), runs `bash scripts/preflight.sh`
  - OS: Linux only (GTK4, libadwaita, GNOME, systemd user scopes).
  - Build layout: GTK4/libadwaita are only on `PKG_CONFIG_PATH` inside the flake devShell. Untracked files are invisible to a `git+file` flake ref; always use `path:.`.
  - Disk: a `path:` ref copies the whole directory (ignoring .gitignore) into the Nix store on every invocation, so never let cargo write `target/` inside the repo: use `CARGO_TARGET_DIR=$HOME/.cache/vextheater/target` (preflight sets it). A repo-local target/ once filled 56 GB of store copies in a day.
  - Consumer: vexos-nix `modules/htpc-theater.nix` builds `settings` from `vexos.htpc.theater.apps` and binds the home key. The JSON schema in `config.rs` (documented in README.md) is a contract with that module: change both together.

### Project-specific rules

- On a Windows checkout, run commands through WSL (`wsl -e bash -lc 'cd /mnt/c/Projects/VexTheater && …'`).
- Run: `VEXTHEATER_CONFIG=<file.json> CARGO_TARGET_DIR=$HOME/.cache/vextheater/target nix develop path:. -c cargo run`
- A config schema change or a change to the `programs.vextheater` NixOS module interface is Tier 3.
- UI changes: verify visually, e.g. `nix shell nixpkgs#cage nixpkgs#grim` and screenshot the window at 1920x1080 and at 3840x2160 with scale 2.
- For cage/grim screenshot runs, use `XDG_RUNTIME_DIR=$HOME/.cache/vextheater/rt` (the scratchpad path is too long for the Wayland socket), with `GSETTINGS_BACKEND=memory` and a private D-Bus session (`dbus-run-session`).

## Forbidden commands

Never run these. Settings block them where possible.

- Bare `cargo build|test|check|clippy|run` outside `nix develop` — reason: GTK4/libadwaita are only on `PKG_CONFIG_PATH` inside the devShell. Use instead: `nix develop path:. -c cargo …`
- `nix develop path:. -c cargo …` without `CARGO_TARGET_DIR` pointing outside the repo — reason: cargo writes `target/` into the repo, and every `path:` invocation copies it into the Nix store. Use instead: the commands above with `CARGO_TARGET_DIR=$HOME/.cache/vextheater/target`
- `nixos-rebuild switch|boot|test` — reason: applies configuration to the live system. Use instead: `nix build path:.`

## How to work

State the task's tier in one line before starting. If it fits two, use the larger.

- **Tier 1 — ask or explore** (questions, reading code, anything that changes no files): just answer.
- **Tier 2 — standard change** (bug fix, small feature, config or docs change, tests; a few files, no new dependency, no change to a public interface, schema, or build/CI config).
- **Tier 3 — major change** (new dependency; many files or modules; public interface, schema, or migration; security-sensitive code; build, CI, or deploy config; hard to reverse): plan mode, and **wait for approval** before editing.

For Tier 2 and 3, and whenever a workflow skill runs, load the `land` skill before the first edit: it holds the steps, the git and GitHub rules, review, merging, and commit text. If it is not installed, say so and stop at an open pull request. The user can ask for more or less process ("just do it", "full process"); forbidden commands, verification, review, and the merge rules still apply.

The git guard hook is for accidents: add no rules or parsing to it for contrived bypasses.

Merge policy: ask before merging, then merge when the `land` skill's merge rules hold. To make a human click merge instead, change this line to "Merge policy: stop at an open pull request."

## Agent skills

### Issue tracker

GitHub Issues on VictoryTek/VexTheater, via the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

Default vocabulary: `needs-triage`, `needs-info`, `ready-for-agent`, `ready-for-human`, `wontfix`. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` and `docs/adr/` at the repo root (created lazily). See `docs/agents/domain.md`.
