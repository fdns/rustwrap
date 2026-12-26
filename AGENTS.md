# AGENTS.md

Instructions for AI coding agents working in this repository. Read this before changing code. Keep it current when the architecture, security model, or workflow changes.

## Project

`rustwrap` is a Linux-only Rust CLI that runs an AI coding agent or an arbitrary command inside a Bubblewrap sandbox. The current directory is bind-mounted at its real path as the persistent workspace. The first-class agent integration is DeepSeek Harness (DSH).

Current public commands are in `src/cli.rs`. Wrapper flags must precede the subcommand:

```text
rw [--sandbox bwrap] doctor
rw [--sandbox bwrap] [--graphics] dsh [PROFILE] [ARGS...]
rw [--sandbox bwrap] [--graphics] exec [--] COMMAND [ARGS...]
```

Bubblewrap is the only implemented backend. Keep the backend boundary ready for Docker and macOS Seatbelt, but do not implement those backends as part of unrelated work.

## Build and test

Run from the repository root before handing off any change:

```text
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The project uses Rust 2024 edition. `Cargo.lock` is tracked. Keep changes synchronous and std-oriented unless there is a concrete need otherwise.

A green `cargo test` can still contain skipped coverage: several suites self-skip when Bubblewrap, user namespaces, Node, DSH, Rust, or a toolchain component is missing. Run with `--nocapture` when skip behavior matters. A skipped test is not verification. Report skipped suites explicitly.

The integration tests form one target, `e2e`, compiled from `tests/e2e/main.rs`. Run it with `cargo test --test e2e`; filter a suite module with, for example, `cargo test --test e2e dsh::`.

New behavior needs focused unit tests. Integration coverage belongs in the matching suite module under `tests/e2e/`:

- `tests/e2e/core.rs`: core isolation, mounts, environment, signals.
- `tests/e2e/doctor.rs`: read-only doctor output, fixture Node/DSH discovery, and no state writes.
- `tests/e2e/dsh.rs`: DSH runtime, state, Web startup, and fixture DSH behavior.
- `tests/e2e/rust.rs`: Cargo/Rustup access and read-only Rustup behavior.
- `tests/e2e/graphics.rs`: Wayland fixture exposure and no-flag behavior.

Shared integration-test plumbing, including temporary roots, the common command environment, Bubblewrap probing, host tool lookup, fixture writers, and skip reporting, lives in `tests/utils/mod.rs`; it is not a test target. Library unit-test helpers remain in `src/test_support.rs` and cannot be imported by integration test crates.

Tests must be self-contained. Use temporary HOME, state, workspace, socket, and Cargo directories. Never use the real host DSH home or credentials in a test. Never modify real host Cargo, Rustup, Git, display, or DSH state. Do not require a GPU or a live display; mock/inventory tests cover hardware combinations.

When tests assert exact environment variables or PATH entries, update them intentionally and explain why. Do not weaken an isolation assertion just to make output match.

## Environment constraints for this workspace

Agent development sessions may themselves run inside DSH's Bubblewrap sandbox. Nested Bubblewrap works, but host `/dev` and `/tmp` are masked and the real host home may be read-only. Use fixtures under temporary directories. Real GPU and X11 MIT-SHM validation must happen from an ordinary host shell.

The host Cargo cache may be read-only or lack newly added crates. Fetch dependencies with a temporary writable `CARGO_HOME` when needed, keep its artifacts out of the repository, and report the exact verification setup. Do not modify the host's real Cargo home from inside the sandbox.

Do not put real credentials, DSH launch URLs, X11 cookies, API keys, or other secrets in tests, fixtures, logs, or error messages.

## Architecture

The launch flow is:

```text
CLI -> app orchestration -> agent policy + host provisioning + state
    -> validated Session -> selected sandbox backend
```

`doctor` is a separate path: CLI -> app -> selected backend probe plus read-only host inspection. It never enters agent planning, state preparation, or launch.

Module boundaries:

- `cli.rs`: wrapper options, subcommands, help. Everything after `dsh` is a DSH argument; everything after `exec` is the command. `doctor` takes only the wrapper backend option.
- `app.rs`: selects the backend, calls agent/host/state provisioning, collects warnings, composes the session. It also dispatches the read-only doctor report and its exit status.
- `doctor.rs`: read-only readiness report. Calls the backend probe and host/agent inspection; must not prepare state, seed, lock, launch, open a browser, or write.
- `agent/dsh.rs`: DSH-specific launch semantics. It must not discover host Node/DSH/Cargo paths or construct Bubblewrap flags.
- `host/*`: host discovery and provisioning. Modules produce typed mounts, environment values, and warnings. They must not construct Bubblewrap flags. DSH discovery prefers `dsh` on the host PATH and may fall back read-only to a completed npx installation in the npm cache; it must never execute npx/npm, install packages, or trust workspace `node_modules`.
- `session.rs`: validated workspace/home, environment composition, mount kinds, IPC policy, path guards. Final sessions are built here.
- `sandbox/mod.rs`: backend contract, including the fail-closed read-only `probe`, and registry.
- `sandbox/bwrap.rs`: the only place that owns Bubblewrap arguments, mounts, namespaces, and cleanup flags. Its probe reuses the launch namespace flags and executes only a trusted host no-op.
- `host/state.rs`: private per-workspace state and DSH seed-once behavior. `inspect_dsh_state` is the read-only diagnostic view and must not create, seed, or lock.
- `launch.rs`: direct process replacement.

If you add a host resource or mount, give it the narrowest appropriate type/constructor, validate it in `session.rs` and again in the backend, and test both acceptance and refusal. Do not add DSH-specific conditionals to the Bubblewrap backend.

To add a backend, implement `SandboxBackend` (`name`, a fail-closed read-only `probe`, and `prepare`), keep executable resolution and isolation flags inside its backend module, register it in `BackendRegistry`, and make sure `doctor` reports its probe. Do not add backend-specific behavior to agents or host provisioning.

DSH's own command sandbox is deliberately disabled with `DSH_PERMISSION_MODE=danger-full-access`; the outer Bubblewrap sandbox is the host boundary. Do not re-enable DSH's inner sandbox or add wrapper approvals without addressing that its inner sandbox hides GPU/X11 and makes shared paths read-only.

## Security invariants

Treat these as the project's security contract:

- No host filesystem is mounted wholesale. The synthetic root, synthetic HOME, private `/tmp`, private `/dev`, and private `/proc` are the default.
- Host-backed writable paths are limited to the workspace, the intentionally shared Cargo home, the private DSH state, and explicitly enabled graphics access. Do not broaden that list casually.
- The host DSH home and its sessions/history must never be available inside the sandbox. Reject a workspace that overlaps the host DSH home or the sandbox DSH target.
- The host network namespace is shared because DSH needs its API and the Web UI. Do not describe this as network isolation. Network isolation is not implemented.
- The host Cargo home is mounted read-write by explicit user choice, including its config and credentials. Preserve that behavior, but document the risk rather than silently changing it.
- Root invocation is refused. Missing Bubblewrap or blocked user namespaces must fail closed; there is no unsandboxed fallback.
- Environment is rebuilt from an allowlist and passed to Bubblewrap through its sanitized process environment, never as secret argv/`--setenv` values. Keep `PreparedLaunch` debug output redacted. Never print secrets or Xauthority contents.
- Only X11 with `--graphics` shares the host IPC namespace, because MIT-SHM requires it. Wayland-only, GPU-only, and default sessions keep IPC private. `/dev/shm` stays sandbox-private.
- Graphics access exposes only approved GPU device nodes, the selected display socket(s), the selected X11 auth file, and `/sys` only for GPU discovery. Never bind all of `/dev`, host `/dev/shm`, all of `/run/user`, D-Bus, PipeWire, portals, audio, or other runtime services.
- Ordinary and socket mounts may not target `/usr`, `/etc`, `/proc`, `/dev`, `/sys`, or other managed roots. Device and sysfs mounts use explicit narrow kinds and target allowlists.
- `--graphics` is opt-in and must fail before launch if no GPU or display resource can be exposed. Recognized-but-unavailable resources produce warnings, not silent omissions.

## DSH state

- Per-workspace state lives under `$XDG_STATE_HOME/rustwrap/workspaces/<key>/` with fallback under the host home. The key is SHA-256 hex of the canonical workspace path. Preserve the key derivation and exact lowercase 64-character output; existing state directories depend on it. A change needs migration, not a silent key change.
- The private DSH home is the `dsh/` directory in that state. It is mounted read-write at the sandbox's `$HOME/.dsh`.
- Seed once, without overwriting later changes. Seed only `.credentials.yaml`, `.env`, the home-level `cordis.patch.yml`, the Web profile's `cordis.patch.yml`, `AGENTS.md`, and `skills/`. Never copy sessions, storages, cache, logs, package manifests, node_modules, or other profiles.
- The host DSH home is a seed source only and is never mounted.
- Use `host::state::inspect_dsh_state` for diagnostics. It must stay read-only and must not create, seed, or lock state.
- Credentials copied into the private home are readable by the sandboxed DSH and its agent; DSH needs them. Protect the host original, not the copy.
- Seeding is locked; whole-session concurrency against one workspace is not locked. Say so rather than claiming otherwise.
- For SHA-256 use the `sha2` crate rather than a local implementation. In general, use established crates for cryptographic primitives. Keep known-answer tests and byte-for-byte compatibility when changing the implementation.

## CLI and runtime behavior

- Default DSH invocation uses the Web profile with `--port 0` and `--no-open` unless the user supplied them. A leading profile name is the profile; launcher flags, `plugin`, and other arguments pass through. `headless` uses environment credentials.
- Display/GPU environment must not leak into default sessions. `--graphics` is a wrapper flag before the subcommand; a trailing `dsh --graphics` belongs to DSH.
- Do not parse or auto-open DSH's launch URL. The host browser opens the printed URL.
- Expose Rust by default when the host has it. Missing/incomplete Rust is a warning, not a launch blocker for DSH. The shared Cargo home is intentional; Rustup stays read-only.
- `rw doctor` is read-only: it probes the selected backend, workspace, DSH/Node compatibility, optional Rust and graphics, and DSH private state without launching DSH, opening a browser, seeding or locking state, or writing rustwrap files; it does not build or fetch. Required checks determine exit 0/1; optional gaps and uninitialized state do not fail; usage errors remain 2. `--graphics` is invalid with doctor, and there is no JSON mode.
- Environment values for the sandbox come from typed session provisioning. Do not pass arbitrary host variables through, and do not add generic passthrough flags without a security review.
- DSH discovery prefers `dsh` on the host `PATH`; when absent, it may use a completed `@deepseek-ai/dsh` npx installation from npm's cache (`NPM_CONFIG_CACHE`/`npm_config_cache`, default `~/.npm`). Validate the package identity and keep `.bin/dsh` inside its package. Mount only that installation's `node_modules`, never the npx cache root or npm cache wholesale. PATH remains the deterministic choice when caches overlap.

## Dependencies and style

- Add dependencies deliberately and commit the resulting lockfile. Prefer std and small, focused crates. Minimize transitive dependencies.
- Keep user-facing errors actionable and free of secrets. Preserve existing exit-code conventions: usage failures are 2; other pre-launch failures are 1; child status is propagated by process replacement.
- Use `Command` arguments, never shell strings. Preserve non-UTF-8 arguments as `OsString`.
- Keep the code synchronous unless a real requirement forces async.
- Do not add speculative commands, flags, or configuration files. Update help text and parser tests for every CLI change.

## Git

Make one focused commit per completed step or logical change. Do not mix unrelated work. The integrator commits completed work after review; delegated implementation agents leave commits to the integrator unless explicitly told to commit. Never rewrite shared history or discard someone else's changes. Do not commit build output or temporary fixtures.

## CI and releases

`.github/workflows/ci.yml` runs `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test --locked` on pushes to `main` and on pull requests. On a successful `main` push, the release job uses `.github/scripts/next-version.py` to tag the current `Cargo.toml` version when it is untagged or bump the patch version when the current version is already tagged at an earlier commit. It commits a bump to `Cargo.toml` and `Cargo.lock` with `[skip ci]`, builds statically linked `rw-linux-x86_64` and `rw-linux-aarch64` binaries with musl, and publishes them in a GitHub Release with that tag. `cross` builds use the musl target images pinned by digest in `Cross.toml`; update those digests and the `cross` version deliberately rather than falling back to the older versioned images, whose glibc is too old for current Rust build scripts. Do not create release tags by hand. The workflow needs `contents: write` and must be able to push the bump commit to `main`; allow the Actions bot if branch protection is enabled.
