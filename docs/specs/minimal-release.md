# Spec Delta: Minimal Release Artifacts — V1

Read-only spec based on immutable source revision
`ef2d2af695723c7c29bac74e32bc0970d10af605`; no code, network or
credentials used. Current-tree facts vs `[prototype]` items must build/measure.

## Objective

Smallest practical containers preserving every product feature: orchestrator
control plane and runtime project CI, model-proxy, PM, reviewer, worker (Pi
Durable/Pi-Bolt), Console UI, runtime Validator and visual harness. Fast,
light, simple; repository CI remains distinct from product `run-ci`/validation.

## Source vs release boundary

Source repository keeps all development assets: `docs/`, `e2e/`, tests
(`*/tests`, `#[cfg(test)]`, `worker/test`, JS tests), fixtures/mocks, `.github/`
CI, Cargo/npm dev config, `deploy/` helpers, host `ah`/`e2e-fixture`: required
for development and repository CI. Release artifacts contain **only** usable
runtime assets. Repository CI and product runtime validation remain distinct;
neither is removed.

### Allowed release-file inventory (anything else is a defect)

| Artifact | Allowed runtime files |
|---|---|
| orchestrator | `/usr/local/bin/orchestrator`; packages `bash`, `bubblewrap` (until Landlock), `ca-certificates`, `git`, `util-linux` + shared libs/copyrights; `/usr/share/licenses/**`, `LICENSE`. No `/app`, Cargo, scripts, tests, docs. |
| model-proxy | `/usr/local/bin/model-proxy`; shared libs/copyrights; licenses. |
| reviewer, pm | `/usr/local/bin/{reviewer,pm}`; `util-linux` (`/usr/bin/setpriv`) + libs/copyrights; licenses. No git/bash/Node. |
| console | `/usr/local/bin/console`; embedded `/app/public/index.html` (or compiled in); libs/copyrights; licenses. No Node/git/setpriv. |
| worker | `/usr/local/bin/worker`, `worker-start`; `node`; production `node_modules`; `src/{agent-child,checkout,codemode,config,durable,errors,git,job-context,log,models,pr,prompt,tools}.js`, `bolt/**`; project/visual OS packages in current `worker/Dockerfile`; licenses. No `test/`, devDependencies, unused npm/corepack/yarn `[prototype]`, `package-lock.json`, Cargo. |
| validator | `/usr/local/bin/validator`; `/app/bin/visual-harness.sh`, `/app/bin/validator-screenshot`; validation/visual packages already in `validator/Dockerfile`; licenses. No Node or test code. |
| non-release | `e2e-fixture` and host `ah` are built/dev only; `native/Dockerfile` `fixture` stays excluded from release. |

Release contexts copy only listed paths; exclude `.git`, `.github`, `docs`,
`e2e`, `tests`, `target`, mocks/fixtures, dev scripts/configs. Preserve legally
required licenses: distro package copyrights, repo `LICENSE`, generated Rust
crate/npm notices for static dependencies `[prototype]`.

## Per-service runtime requirements

| Service | Executables | Libraries / assets |
|---|---|---|
| orchestrator | `orchestrator`, `git`, `bash`, `bwrap`, `setpriv`, `mount`, `cp` (coreutils), `ulimit` (bash) | glibc, CA store, SQLite bundled (`rusqlite bundled`). `bwrap`/`setpriv` only CI confinement. |
| model-proxy | `model-proxy` (self-health subcommand) | glibc, rustls TLS; no external tools. |
| reviewer, pm | binary; `setpriv` when root (child drop in `native/src/lib.rs`) | glibc; no git/Node. |
| console | `console` (self-health), embedded `index.html` | glibc; no extra UX assets. |
| worker | `worker`, `worker-start` (bash), `node` >=22.19, `setpriv`, project/visual tools (`git`, toolchains, Xvfb/xfwm4/scrot, DB libs) | glibc, Node production modules (Pi Durable/Pi-Bolt), CA certs, X11/fonts. |
| validator | `validator`, `setpriv`, `git`, phase/visual tools (`bash`, Xvfb/xfwm4/xdpyinfo/scrot/xdotool, DB/toolchain) and scripts | glibc, X11/fonts/toolchains, CA certs. |

Observed `Command::new`: orchestrator `git`; CI `bwrap` + `/bin/bash` +
`setpriv`; native child `/usr/bin/setpriv`; validator `/bin/bash` + phase argv;
worker `/bin/sh` + Node. `curl` is only healthcheck/e2e, not product runtime.

## Base-image options and tradeoffs

- **scratch:** smallest, needs fully static musl binaries, no shell; impractical
  for orchestrator (git/bash/bwrap), worker/validator (Node/toolchains). Only
  viable if small services change root+`setpriv` model `[prototype]`.
- **distroless/static/cc:** small, no package manager; good for model-proxy/
  console if static or glibc libs included. Lacks `setpriv`, bash, git, certs;
  copy them explicitly. Reviewer/PM root child drop needs util-linux shared libs
  `[prototype]`. Not for orchestrator/worker/validator.
- **debian-slim (current):** simplest, apt supplies runtime libs/certs/
  copyrights; larger (~70–80 MB base `[prototype]`). Recommended initially for
  orchestrator/worker/validator, and lean native services until distroless
  copies are proven.
- **musl static:** smaller glibc-free native binaries, but runtime tools stay
  glibc and `setpriv`/dlopen behavior needs checks `[prototype]`; consider only
  if supervisor model changes or static `setpriv` exists; avoid duplicate libc
  maintenance unless measured savings justify.

Recommendation: split Dockerfiles into explicit `bases -> release targets`
(source builds remain for tests/fixture); debian-slim for orchestrator/validator/
worker; evaluate distroless per tiny native service only after smoke tests.

## Safe optimization flags and assets

- Orchestrator already uses `opt-level=3`, `lto="thin"`, `codegen-units=1`,
  `strip=true`; native only `strip=true`. Adopt thin LTO + codegen-units=1 for
  all release binaries after size/startup measurement; test `panic=abort` only
  if no unwind dependency `[prototype]`. Keep `--locked --release`; BuildKit
  cache mounts stay out of final images.
- Strip symbols (`strip=true`/`strip --strip-all`); no debuginfo in final stage.
- Embed Console `index.html` (`include_str!`/`include_dir`; single file) so
  release needs no `/app/public` copy/mount; keep `CONSOLE_INDEX` dev override
  optional and test served HTML matches.
- Remove unused curl from orchestrator; use self-health subcommands (`console`,
  `model-proxy` already support `health`; add minimal orchestrator health
  check `[prototype]`). Worker/validator lack healthchecks; add runtime-useful
  probes only if needed `[prototype]`, no curl requirement.
- Bubblewrap removal: keep `bwrap` only while `Confinement::Bubblewrap` is
  required. Once Landlock lands, delete bwrap invocation and package (and
  bwrap-specific deploy coupling), retaining `bash`/`git`/`setpriv` only if
  runtime CI/commands need them; verify Landlock no-network/read-only isolation
  equivalent before dropping. No dual sandbox backends in release once Landlock
  is default.
- Keep toolchains only in worker/validator; never add Node to native images;
  keep non-root users/capabilities and read-only rootfs; remove apt lists and
  build caches; COPY only release outputs from stages.

## Acceptance criteria (testable)

1. **Inventory:** release image filesystem scan matches allowed table exactly;
   zero matches for `tests/`, `e2e/`, `docs/`, `.github/`, `Cargo.*`, `target/`,
   `package-lock.json`, `mocks`, `fixtures`, `npm`, `npx`, `yarn`, `corepack`;
   Node only in worker; fixture/ah absent; licenses present. Enforce in release
   verification CI separately from product tests.
2. **Size:** record compressed/uncompressed before/after; `[prototype]` caps
   after measurement: orchestrator <=120 MB compressed; model-proxy/console/
   reviewer/pm <=60 MB each (smaller with distroless); worker/validator no larger
   than baseline minus removed docs/tooling. Native binaries stripped; report
   per-layer sizes.
3. **Startup/health:** compose smoke each service healthy within existing 5s
   `start_period`; `/health` or CLI health OK; orchestrator ready <3s,
   model-proxy/console <2s, worker/validator able to accept one MCP claim <10s
   cold. No curl in healthchecks.
4. **Runtime smoke:** product workflow end-to-end: Console embedded index,
   model-proxy completion/health, PM turn, reviewer review, worker checkout/
   edit/PR, orchestrator runtime `run-ci` sandbox, validator phase + visual
   screenshot artifact; read-only rootfs with existing caps. Bubblewrap passes
   until Landlock replacement verified, then Landlock passes same isolation
   tests without bwrap.
5. **Regression:** repository tests/CI unchanged from source; release build
   copies no test binary; compose uses release targets only; filesystem scan
   proves no test/mock/fixture/Node leakage outside worker.

## Open/prototype items
Exact post-split sizes; distroless reviewer/pm `setpriv` copy compatibility; musl static `setpriv` feasibility; orchestrator/worker/validator healthchecks; Rust/npm/apt license notices; Landlock timing/removal commit. Repository docs/tests/CI remain untouched and are not release assets.
