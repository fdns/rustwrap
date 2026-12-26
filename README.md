# rustwrap

rustwrap runs AI coding agents — currently DeepSeek Harness (DSH) — and arbitrary commands inside a Bubblewrap sandbox. The current working directory is mounted read-write at the same absolute path, so an agent works directly in your project. It uses the host's installed tools instead of a container image or daemon.

rustwrap is Linux-only. Bubblewrap is the only implemented sandbox backend; Docker and macOS Seatbelt are not implemented, although the backend boundary is isolated so they can be added later.

> **Status:** early development. rustwrap is a namespace-based filesystem/process sandbox, not a virtual machine and not a network sandbox. Read [Security model](#security-model) before running an untrusted agent.

## Requirements

- Linux with unprivileged user namespaces enabled. A working `bwrap` (Bubblewrap) must be on the host `PATH`.
- For `rw dsh`: DeepSeek Harness installed on the host, with `node` on the host `PATH`. rustwrap resolves `dsh` from the host `PATH`; if it is absent there, it can use a completed npx installation of `@deepseek-ai/dsh` already in the npm cache. It never invokes `npx` or installs packages itself. Node is checked against DSH's declared `engines.node` range before launch. The tested DSH releases have no terminal UI; the interactive profile is Web.
- Optional: a Rust toolchain on the host. rustwrap exposes it automatically when found; DSH does not require it.
- Optional: a local GPU and X11 or Wayland display for `--graphics`.
- To build: Rust 1.89 or newer (the project uses edition 2024 and the standard library's file locking API).

rustwrap does not install, upgrade, or configure DSH, Node, Rust, Bubblewrap, or GPU drivers. Install them using your normal host tooling. The current checkout has been exercised with Bubblewrap 0.13.1 and DSH 0.3.0-rc.5 on x86_64 Linux.

## Build

```sh
cargo build --release
./target/release/rw --help
```

Or use the Makefile to build and install it as `rw` into `~/.local/bin`:

```sh
make install
rw --help
```

`PREFIX` defaults to `~/.local` (so no elevated privileges are needed), and `BIN` defaults to `rw`. Override them if needed, for example `sudo make install PREFIX=/usr/local BIN=rustwrap`.

Alternatively, install it into Cargo's binary directory:

```sh
cargo install --locked --path .
```

No Docker daemon is needed.

## Releases

GitHub Releases provide statically linked Linux binaries for x86_64 and aarch64 (`rw-linux-x86_64` and `rw-linux-aarch64`). On each push to `main`, CI runs the tests and publishes a release for the Cargo package version. If that version is already tagged, CI bumps the patch version in `Cargo.toml` and `Cargo.lock` and commits the bump to `main` with `[skip ci]` before building and tagging. The binaries are built with musl and need no Rust toolchain or system libraries at runtime.

## Quick start

Run rw from the project directory that should become the sandbox workspace:

```sh
cd ~/src/my-project
rw doctor   # optional, read-only readiness check
rw dsh
```

With no arguments, DSH starts its Web profile inside the sandbox. DSH prints a launch URL containing a token; open that URL in a browser on the host. The browser and the sandbox share the host network namespace, so no port forwarding is needed when they are on the same machine. The URL is specific to that DSH process and is sensitive; do not share it.

If you normally launch DSH with `npx @deepseek-ai/dsh web`, run that command once so npm caches the package. After that, `rw dsh` can use the cached installation when no `dsh` is on `PATH`; a `dsh` found on `PATH` still takes precedence.

One-shot sessions use the `headless` profile:

```sh
export DEEPSEEK_API_KEY=...
rw dsh headless "run the tests and summarize any failures"
```

The headless profile uses environment credentials, not the saved account login used by the Web UI.

Run an arbitrary command, or exercise the Rust toolchain directly:

```sh
rw exec -- cargo test
rw exec -- git status
```

Enable host graphics for a session:

```sh
rw --graphics dsh
rw --graphics exec -- vulkaninfo --summary
```

Wrapper flags must come **before** the subcommand. `rw dsh --graphics` passes `--graphics` to DSH; it does not enable graphics.

The current directory must be a project directory. rustwrap refuses `/`, the home directory itself, its ancestors, and paths inside protected system trees such as `/usr`, `/etc`, `/var`, `/run`, `/proc`, `/sys`, `/dev`, and `/boot`; subdirectories of your own home or `/tmp` remain allowed. No parent or sibling of the workspace is mounted.

## Commands and arguments

```text
rw [--sandbox bwrap] doctor
rw [--sandbox bwrap] [--graphics] dsh [PROFILE] [ARGS...]
rw [--sandbox bwrap] [--graphics] exec [--] COMMAND [ARGS...]
```

Wrapper options:

- `--sandbox bwrap` — select the sandbox backend. `bwrap` is the only implemented value and the default.
- `--graphics` — expose available host GPU and display resources for `dsh` or `exec`. Off by default; not accepted by `doctor`.
- `--help` / `-h`, `--version` / `-V`.

Everything after `dsh` belongs to DSH. Everything after `exec` (after an optional single `--`) belongs to the command and is passed through unchanged. `doctor` takes no launch arguments. Use `rw --help` for wrapper help; `rw dsh --help` runs DSH's own help.

The wrapper replaces itself with the sandbox process. Output, input, signals, and the child's exit status are therefore inherited naturally. Pre-launch failures exit non-zero (usage errors use status 2); after launch, the command's status is what you see.

The current directory is the workspace. There is no configuration file and no arbitrary host-mount option.

## Diagnostics

```sh
rw doctor
```

`rw doctor` is a read-only readiness check for the current project directory. Use it after installing rustwrap, before a first `rw dsh` session, after changing Node, DSH, Rust, or graphics setup, or when a launch fails. It does not start DSH, open a browser, seed or lock DSH state, or write rustwrap files; it does not build or fetch packages. Its only child processes are a minimal Bubblewrap no-op probe using the backend's namespace flags and, when DSH declares an engine constraint, `node --version`.

The report covers:

- **Sandbox backend** — resolves the selected backend's executable with the same path rules as a launch and runs a minimal no-op probe. A missing executable or blocked user namespace fails the check.
- **Workspace** — validates the current directory and shows the canonical workspace. The filesystem root, the home directory, its ancestors, and protected system trees are refused.
- **DSH** — resolves the host `node` and `dsh`, including a completed npx installation in the npm cache (reported as `from npm npx cache`), shows their paths, and reports whether Node is accepted for the installed DSH, checking declared `engines.node` constraints when supported. Missing or incompatible Node/DSH fails the check.
- **DSH private state** — shows the workspace state location (or where the first run would create it), whether it is initialized, whether the seed marker is current, the private DSH home, and the host DSH home used as the seed source. An uninitialized state is informational; an overlap with either DSH home, or unreadable state metadata, is a failure.
- **Rust (optional)** — reports whether a host Rust runtime is available and the Cargo and Rustup home paths that would be shared. Missing or incomplete Rust is a warning.
- **Graphics (optional)** — reports detected GPU device nodes and X11/Wayland candidates, including socket and Xauthority paths. Missing graphics is a warning. The section is always printed and does not require `--graphics`.

The required checks for a full `rw dsh` setup are backend readiness, a usable workspace, DSH/Node discovery and compatibility, and DSH private-state safety (no workspace/DSH-home overlap and readable seed metadata when state exists). `rw doctor` exits 0 when those required checks pass, 1 when any required check fails (the other sections are still printed), and 2 for usage errors. Missing or incomplete Rust, missing graphics resources, and uninitialized private state are reported but do not make it fail. A host without DSH can still use `rw exec`; doctor exits 1 there because it checks `dsh` readiness. `--graphics` is not valid with `doctor`, and there is no JSON output mode. The report never prints credential contents, Xauthority contents, or DSH launch URLs.

## Host-side smoke checks

Run these from an ordinary host shell in the project directory. A development shell that is itself inside Bubblewrap may mask `/dev`, `/tmp`, or display sockets and is not a substitute for the host.

```sh
# DSH Web: open the printed URL on the host, then stop the session
rw doctor
rw dsh

# Rust/Cargo exposure
rw exec -- cargo --version
rw exec -- rustc --version

# Graphics exposure (use whichever diagnostic tools the host has)
rw --graphics exec -- vulkaninfo --summary
rw --graphics exec -- glxinfo -B
```

`rw doctor` alone never starts DSH. The DSH Web launch is the real smoke test; the printed URL is sensitive. The Cargo and graphics commands prove sandbox exposure only; they do not test model provider credentials, network reachability, or GPU driver internals. If a diagnostic tool is missing, install it on the host or use an equivalent one.

## DeepSeek Harness

`rw dsh` runs DSH inside the sandbox using the host's Node and DSH installation, both mounted read-only at their real paths. A `dsh` executable on `PATH` is preferred. When none is found, rustwrap looks for a completed npx installation of `@deepseek-ai/dsh` in the npm cache: the cache is `$NPM_CONFIG_CACHE` or `$npm_config_cache` when set, otherwise `~/.npm`, and each `_npx/*/node_modules` is checked for a matching package and an executable `.bin/dsh`. It does not run `npx`, contact the network, or install anything. If several cached installs exist, the most recently updated package manifest is used. DSH's Node version is checked before launch.

With no DSH arguments, rustwrap selects the `web` profile and supplies `--port 0 --no-open` unless you supplied those options. Port 0 lets DSH choose a free loopback port, avoiding a collision with a host DSH that already uses 3080. You can pass a profile explicitly (`web`, `headless`, `acp`, `sdk`, and so on) or pass launcher arguments. Web defaults are only added when the Web profile is recognized.

In the tested DSH versions the interactive surface is the Web UI; there is no shipped terminal UI to wrap. The Web server's stdout is inherited, so the printed launch URL is the way to open the session. rustwrap does not parse the URL or open a browser for you. The `--no-open` default prevents DSH from trying to launch a browser inside the sandbox. If you run rustwrap on a remote machine, forward the listener port yourself; rustwrap does not create a tunnel or a port mapping.

For Web sessions, a browser's existing DSH cookie is not copied into the sandbox. Open the URL printed by the current DSH process. The sandboxed DSH home is seeded with the host's saved login and Web-profile settings, so the account/model route normally works without another login; if no usable login exists, sign in through the Web UI.

DSH is deliberately run with:

```text
DSH_PERMISSION_MODE=danger-full-access
```

This disables DSH's own command sandbox and its approval gating (as composed by the current DSH bundles). DSH's inner sandbox would hide the GPU and X11 socket and would make the shared Cargo paths read-only, while it never restricted reads or network access. The outer Bubblewrap sandbox is the security boundary in this integration. An agent inside can therefore act without DSH-level permission prompts against everything the outer sandbox exposes; it cannot reach paths that are not mounted.

Only a small set of host environment variables is forwarded to DSH: `DEEPSEEK_API_KEY`, `DEEPSEEK_BASE_URL`, `DEEPSEEK_SEARCH_BASE_URL`, `DEEPSEEK_SEARCH_API_KEY`, and standard proxy variables. The sandbox's base environment is rebuilt rather than inherited. Provider credentials stored in DSH's credentials file are covered by the seeded DSH home; unrelated host environment variables are not passed.

DSH plugin management is not part of the supported setup. The Web profile initializes without pnpm or network access, but custom plugin packages and custom profile definitions are not seeded into the private DSH home. The host's home-level and Web-profile `cordis.patch.yml` files are copied, so a patch that references an unavailable external plugin may fail. Resetting the private home re-seeds those host patches as well; to start with the shipped Web profile, remove or fix them before the first run or before reseeding.

## Private DSH state

DSH state is private to each canonical workspace. The location is:

```text
${XDG_STATE_HOME:-$HOME/.local/state}/rustwrap/workspaces/<workspace-key>/
  dsh/             the private DSH home, mounted at $HOME/.dsh in the sandbox
  workspace        the canonical workspace path
  seed-version     seed policy marker
  seed.lock        held while the one-time seed is prepared
```

`<workspace-key>` is derived from the SHA-256 of the canonical workspace path (state uses a stable lowercase hex hash). The host DSH home is used only as a seed source and is never mounted inside the sandbox. A workspace that overlaps the host DSH home, or the sandbox's DSH home target, is refused.

On the first run for a workspace, rustwrap copies only:

- `.credentials.yaml` (mode 0600) and `.env`
- the home-level `cordis.patch.yml`
- `profiles/web/cordis.patch.yml`
- `AGENTS.md` and `skills/`

Sessions, storages, caches, logs, the anonymous user ID, package manifests, `node_modules`, generated files, and other profiles are not copied. Symlinks in the seed are skipped rather than followed. The seed is locked and prepared once; later runs do not overwrite changes made in the private home. The host's shared DSH agents home (`DSH_AGENTS_HOME`, default `~/.agents`) is mounted read-only if present.

This copy preserves the host's saved login and Web model/provider settings, but it is a copy. Later changes to the host DSH login or profile do not flow into an already-seeded workspace. The sandbox's own sessions and settings live only in the private state. Browser cookies are never in DSH_HOME and are not copied.

To reset a workspace, stop any sandbox sessions for it and remove the directory above. The next `rw dsh` seeds it again from the host. To find it:

```sh
workspace="$(pwd -P)"
state="${XDG_STATE_HOME:-$HOME/.local/state}/rustwrap/workspaces"
for dir in "$state"/*; do
  if [ "$(cat "$dir/workspace" 2>/dev/null)" = "$workspace" ]; then
    printf '%s\n' "$dir"
  fi
done
```

Only first-time seeding is locked. Do not run multiple DSH sessions for the same workspace concurrently; their private state is shared and DSH's own concurrent-write expectations still apply. Credentials in the private DSH home are readable by the sandboxed DSH and its agent because DSH needs them; the host original is what is protected.

To inspect a workspace's private-state location and seed marker without changing either, run `rw doctor`; see [Diagnostics](#diagnostics).

## Rust, Cargo, and Git

When Cargo is available on the host, rustwrap exposes the Rust toolchain to both DSH and `exec`. The host's `cargo` and `rustc`, plus installed Cargo components such as rustfmt and clippy, are available on the sandbox `PATH`; compile/test artifacts naturally land in the workspace's `target/`.

- The active Cargo home (`CARGO_HOME`, or `~/.cargo` by default) is mounted **read-write**. Cargo can reuse and update its caches and configuration. This includes the Cargo configuration, registry credentials, and Cargo's binary directory — see the warning below.
- `RUSTUP_HOME` and the toolchains it contains are mounted read-only. Normal Cargo/Rustc use works; `rustup update`, target installation, and component installation fail cleanly.
- Read-only Git identity files (`~/.gitconfig` and the default `~/.config/git/config`, when present) are exposed so commits can use the host identity.

Rust provisioning is automatic when a host Cargo executable is found; there is currently no `--no-rust` switch. If Rust is missing or incomplete, rustwrap prints a warning and continues: DSH and commands still launch. A small Cargo home may be used non-persistently when the host's Cargo home cannot be shared.

**Cargo sharing is a deliberate trust decision.** A sandboxed agent can modify the shared Cargo home, including Cargo configuration and scripts/binaries there. Such changes persist and can affect later unsandboxed builds by you. It can also read credentials stored in that home. Do not expose this Cargo home to an agent whose ability to affect your host builds you do not accept. There is no separate per-sandbox Cargo home in this implementation.

SSH data, `.git-credentials`, and other Git credential stores are not mounted. Git commits that only need the read-only identity can work, but credentials for authenticated pushes are not provided by rustwrap. Native crates are built against the host's `/usr` headers and libraries; install the corresponding development packages on the host if a build needs them.

## Graphics

Graphics access is opt-in with `--graphics`. Without it, no GPU devices are exposed, no display sockets or display variables are added, and the IPC namespace stays private.

With the flag, rustwrap exposes the graphics resources it can find:

- accessible DRI and NVIDIA GPU character-device nodes; the host's GPU driver libraries remain in the read-only `/usr` view, and `/sys` is exposed read-only for device discovery;
- a local X11 display, using the socket for the current `DISPLAY` and the matching Xauthority file, when available;
- a local Wayland display socket selected by `WAYLAND_DISPLAY`, with its runtime directory set only in the environment. The socket must be a local Unix socket with the conventional `wayland-*` basename (for example `wayland-0`); other runtime sockets and custom names are not accepted.

If both X11 and Wayland are available, both are exposed. X11 MIT-SHM requires the host IPC namespace, so an X11-enabled session omits the IPC unshare; this is the only case that shares IPC. Wayland-only and GPU-only sessions keep IPC private. `/dev/shm` always remains the sandbox-private devtmpfs.

Graphics exposure is intentionally narrow: only approved GPU nodes, display sockets at their original paths, the Xauthority file, and (when a GPU is exposed) `/sys` read-only. X11 sockets are limited to the standard `/tmp/.X11-unix/X<number>` location. It does not mount all of `/dev`, host `/dev/shm`, all of `/run/user`, D-Bus, PipeWire, portals, or audio. There is no virtual display or automatic software rendering fallback. Remote or SSH-forwarded X11 displays are not supported; rustwrap only handles local Unix display sockets. If no usable GPU or display can be exposed, `--graphics` fails before launch; recognized resources that cannot be used produce warnings.

GPU device nodes must already exist on the host. rustwrap does not run `nvidia-modprobe` or another helper to create them, and setuid helpers cannot create them from inside the sandbox. NVIDIA's container runtime environment variables are not used.

Granting `--graphics` widens the trust boundary:

- An X11 client with the display authorization can capture the screen, manipulate the clipboard, and inject input to other X11 clients. Only enable X11 for agents you trust with your desktop session.
- GPU access hands sandboxed code the GPU driver and device interface, which is host-kernel attack surface. This is not virtualized GPU isolation.
- Desktop apps that require a session bus, portals, PipeWire, or audio may not work; rustwrap does not expose those services.

Check the result in an ordinary host shell; a development session that is itself inside Bubblewrap may not see the host's `/dev`, `/tmp`, or display sockets. Make sure driver userspace packages (including Vulkan ICDs and, for building native crates, development headers) are installed on the host.

## Security model

rustwrap uses Bubblewrap user namespaces with a synthetic root, a private PID namespace, a private UTS namespace, best-effort cgroup namespace isolation, and (except for X11 as noted above) a private IPC namespace. The host network namespace is shared.

Host-backed access is deliberately small:

| Host data | Inside the sandbox |
|---|---|
| Workspace (your current directory) | Read-write, at the same absolute path |
| Cargo home | Read-write (see the warning above) |
| Private DSH home (`dsh/`) | Read-write, mounted as the sandbox's DSH home |
| Host `/usr`, libraries, and a curated `/etc` | Read-only |
| Node and DSH installation | Read-only, when running DSH; for an npx cache, only the installation's `node_modules` is exposed |
| Rustup and toolchains | Read-only |
| Git identity config | Read-only |
| Shared DSH agents home | Read-only, if present |
| GPU and display resources | Only with `--graphics` |
| Host home, host DSH home/history, other repositories, SSH data, Git credential stores, Docker/container sockets, D-Bus | Not mounted |

The host home is never mounted wholesale. If the workspace is below it, only that workspace subtree is visible from the home; the explicit runtime, identity, and state paths described above are mounted separately. Other home content, such as `.ssh`, is hidden. `/tmp` is a private tmpfs, `/proc` and `/dev` are private, and `$HOME` is a synthetic directory. The host DSH home is never mounted and its sessions are not copied. Root invocation is refused. If Bubblewrap or the required user namespaces are unavailable, rustwrap fails rather than launching unsandboxed.

The environment inside the sandbox is rebuilt from an allowlist. Secret/proxy values are passed through Bubblewrap's process environment, not its command line, and `PreparedLaunch` debug output is redacted. This does not make credentials invisible to the sandboxed agent: DSH can read its own DSH home, and any agent with the Cargo home can read Cargo configuration and credentials there.

Significant limitations of this boundary:

- **The network is shared.** DSH needs its API and the Web UI; the host network namespace is used for that. The sandbox can reach host loopback services and the LAN, can access the internet, and can bind ports on the host network. There is no egress policy, firewall, or network-namespace isolation.
- **DSH's inner sandbox is disabled** as described above, including its approval gating. The outer Bubblewrap configuration is the only confinement.
- **The sandbox is not a VM.** It shares the host kernel, network stack, user identity, and optionally GPU and display devices. It does not protect against kernel, driver, or host-service vulnerabilities.
- **No resource limits are applied.** rustwrap does not create a cgroup, memory limit, CPU quota, or disk quota. Use external controls if needed.
- **The workspace is writable and there is no snapshot or rollback.** An agent can modify or delete project files. Use version control and backups. The Cargo home and private DSH home are similarly persistent.
- **No host root privileges are intended or granted.** Commands run as your unprivileged user, and the wrapper refuses to run as root.
- **Display and GPU access are trusted capabilities.** Only opt in when the agent is trusted with those host interfaces.

If you need to contain actively hostile code against kernel, network, or credential exfiltration risks, use a virtual machine or a stronger host policy. The shared Cargo home and network are not suitable for that threat model.

## Limitations

- Linux and Bubblewrap only. Docker and macOS Seatbelt backends are not implemented; `--sandbox` currently accepts only `bwrap`.
- No network isolation, traffic filtering, or port forwarding.
- No CPU, memory, or I/O quotas.
- DSH has no terminal UI in the tested releases. rustwrap does not parse DSH output or open a browser.
- Browser cookies and third-party DSH plugin packages are not seeded. A host home-level or Web-profile `cordis.patch.yml` that references an unavailable plugin may fail to load; resetting the private home re-seeds the same host patches, so fix or remove them before reseeding.
- SSH agents, Git credential stores, and other push credentials are not exposed. Authenticated Git pushes may fail from inside the sandbox.
- Graphics are limited to local X11/Wayland sockets, selected GPU nodes, and Xauthority. Audio, portals, D-Bus, PipeWire, remote displays, a software/virtual display, and custom Wayland socket names outside the `wayland-*` convention are not supported.
- There is no configuration file, no arbitrary bind-mount option, no switch to disable automatic Rust provisioning, and no per-workspace lock for the lifetime of a session. Only first-time DSH seeding is locked.
- rustwrap does not check model provider reachability or validate agent output. You supply the DSH/Node/Rust installations and any model credentials.

## Troubleshooting

- **Unsure which prerequisite is missing** — run `rw doctor` from the project directory. It separates required backend, workspace, DSH/Node, and DSH-state checks from optional Rust and graphics checks, reports the failing area, and never starts a session.
- **`bubblewrap executable 'bwrap' was not found on PATH`** — install Bubblewrap and make it available on the host `PATH`.
- **Bubblewrap fails with a namespace error** — unprivileged user namespaces are disabled or blocked by host policy. Check with `bwrap --ro-bind / / -- /bin/true`. rustwrap will not fall back to running unsandboxed.
- **`dsh` or `node` cannot be found** — install DSH and Node for the same user. Install DSH so `dsh` resolves from the host `PATH`, or run `npx @deepseek-ai/dsh web` once so rustwrap can use the cached installation. rustwrap never runs `npx` to install or launch DSH itself.
- **Node compatibility error** — use a Node version that satisfies the installed DSH's `engines.node` requirement.
- **DSH Web starts but the browser cannot connect** — open the exact URL printed for that process. It must be reachable on the host's loopback interface; rustwrap does not create a tunnel for remote machines. A user-supplied `--port` must be free.
- **DSH starts signed out or with an old profile** — the private DSH home is seeded once. Sign in inside the sandbox's Web UI or reset that workspace's private state as described under [Private DSH state](#private-dsh-state). A reset discards sandbox-side changes but re-seeds the host's copied profile patches and credentials, so a host patch or plugin conflict needs the host patch fixed or removed, not just a reset.
- **Headless exits with an authentication/configuration error** — set `DEEPSEEK_API_KEY` in the environment that launches rustwrap. The seeded Web/account login is not used by the shipped headless profile.
- **A Rust warning appears** — rustwrap continues without Rust or with a non-persistent Cargo home. Install a complete host Rustup/Cargo toolchain if you need Cargo builds inside.
- **`rustup` cannot install or update components** — Rustup and toolchains are intentionally read-only inside the sandbox. Update them on the host.
- **A native Cargo build fails looking for headers/libraries** — install the host development packages; the sandbox uses the host `/usr` toolchain and libraries. Native graphics crates may need Vulkan headers or similar packages not present on every host.
- **`--graphics` fails with no usable resource** — check that `/dev/dri` or `/dev/nvidia*` nodes exist, that `DISPLAY`/`WAYLAND_DISPLAY` and the matching socket are set for a local display, and that the display authorization file exists. Run the check from an ordinary host shell. The wrapper does not create device nodes or start a display server.
- **A Wayland display is ignored with a naming warning** — rustwrap accepts only a local socket named `wayland-*`. A compositor socket with a custom name is not supported.
- **Tests report passes while skipping** — several integration suites self-skip when Bubblewrap, DSH, Node, Rust, or graphics/toolchain prerequisites are missing. Run tests with `--nocapture` and read the skip messages. A skipped suite is not verification.

## Development

Run from the repository root:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

The integration tests are one target compiled from `tests/e2e/main.rs`, split into `core`, `doctor`, `dsh`, `graphics`, and `rust` modules; shared fixture helpers live in `tests/utils/` and are not a separate target. Run only that target with `cargo test --test e2e`, or filter a module with, for example, `cargo test --test e2e dsh::`.

Several test suites self-skip unless their host prerequisites are available. Use `cargo test -- --nocapture` when you need to see which suites were skipped. The tests start real DSH Web and exercise private DSH state, but they do not call model providers or use real host DSH credentials. Graphics tests use fixture sockets; real GPU and X11 MIT-SHM behavior must be validated from an ordinary host shell.

The `doctor` suite uses a fixture Node/DSH tree and checks that diagnostics neither launch DSH nor create or seed private state.

The development shell may itself be inside Bubblewrap, with host `/dev` and `/tmp` masked and the real host home read-only. Use temporary HOME, state, workspace, socket, Cargo, and fixture directories. Do not modify real host Cargo, Rustup, Git, DSH, or display state from tests. If the host Cargo home is read-only, point `CARGO_HOME` at a writable temporary cache to fetch/build dependencies rather than changing the host cache.

Architecture, module boundaries, security invariants, and contributor requirements are documented in [AGENTS.md](AGENTS.md). Security-sensitive changes should keep those invariants current and add both acceptance and refusal tests for every new host resource or mount type.

## License

rustwrap is licensed under the [GNU General Public License v3.0](LICENSE).
