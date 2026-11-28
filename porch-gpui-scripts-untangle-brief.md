# Brief: untangle porch-gpui's scripts and install path

Repo: `/srv/goodfellow/repos/porch-gpui` — porch-chat, the household front
door TUI. This is live tooling (Puck's door runs through the installed
binary); treat the installed artifact accordingly.

## The problem (all verified 2026-11-25)

1. **`scripts/env.sh` hardcodes three `/nix/store/<hash>` paths** — cargo,
   a rustc-wrapper, and a gcc-wrapper — in a PATH export, under the comment
   "Source this to put the nix-store Rust toolchain on PATH." Store paths
   are derived and garbage-collectable; the file works only for as long as
   those exact paths survive GC. Nothing in the flake, install.sh, or the
   README references it.
2. **The install path is three layers deep.** `nix run .#install` runs a
   flake-generated `writeShellScript` whose entire body is
   `exec bash scripts/install.sh --from <static binary>` (with `--rollback`
   special-cased to call the same script without `--from`). install.sh's
   own header advertises `nix run .#install` as the way to run it. Two
   implementations of the same logic, each pointing at the other.
3. **Sweep:** grep `scripts/` and the flake for any other literal
   `/nix/store/` paths or home-directory paths and report what you find.

## The fix

- **Delete `scripts/env.sh`.** The flake's devShell already provides the
  toolchain by derivation (cargo, rustc, rustfmt, clippy, rust-analyzer).
  If anything in the docs tells a reader to source env.sh, point it at
  `nix develop` instead.
- **Collapse install to one implementation, owned by the flake.**
  `nix run .#install` installs the static porch-chat build directly — no
  checked-in shell script in the loop. Preserve today's behaviour exactly:
  - installs to `${PORCH_CHAT_BIN_DIR:-~/.local/bin}/porch-chat`
  - the previous binary is kept as `porch-chat.bak`; installing the
    identical build twice changes nothing (the `.bak` is not overwritten
    with an identical copy)
  - `nix run .#install -- --rollback` swaps porch-chat and porch-chat.bak
  - Delete `scripts/install.sh` once the flake path covers it. If you judge
    a nix-free path must stay, the flake may call the script in exactly one
    direction, with no path back — and the report must say why.
- Keep the flake's packages and devShells otherwise as they are.

The principle, in the owner's words: paths and toolchains come from the
flake by derivation, never hardcoded — and if a wrapper adds no behaviour,
delete it.

## Rules

- Isolated branch + worktree (house rule). Do not touch other branches
  (`feature/targeting`, `audit/readiness`) or the main checkout.
- Build-only: no system switch, no deploy. Do **not** replace the live
  `~/.local/bin/porch-chat` while testing — test installs into a scratch
  HOME or a scratch `PORCH_CHAT_BIN_DIR`.
- Out of scope: `~/.config/puck-chat/env`, token files, and any
  `/home/puck` paths inside Puck's home — that sweep is Puck's own.
  Repo-internal literals only.

## Verification (all of it, in the report)

- `cargo test` green.
- In a scratch dir: install, reinstall the identical build (no change),
  `--rollback`, roll forward again — all exercised through
  `nix run .#install`.
- A `nix develop` shell provides cargo/rustc with env.sh gone.

## Report back

What was deleted, the single install path as it now stands, the
verification results, and any other literals the sweep turned up.
