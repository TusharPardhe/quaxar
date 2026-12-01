# Contributing to quaxar

## Prerequisites

- Rust 1.90.0, installed with [rustup](https://rustup.rs/). `rust-toolchain.toml`
  pins the version and adds `rustfmt` and `clippy`.
- [`just`](https://github.com/casey/just): `cargo install just`
- git

## Build and test

```bash
just build                 # cargo build --release -p quaxar-main
just check                 # cargo check --workspace
just test                  # cargo test --workspace
just ci                    # fmt, clippy, test and doc
cargo build -p app         # one crate
cargo test -p rpc          # one crate's tests
```

Changes to preferred-LCL or acquisition behaviour need focused regression
tests for:

- a stable recovery anchor under a moving tip;
- refining a sequence for the same hash;
- reusing completions behind the tip;
- advancing the LCL and publication in place;
- actionable demotion from Full;
- sustained recovery without mode flapping.

Test publication forwarding separately from promotion: Tracking records the
identity when a fresh observation promotes it to Full, and a node already in
Full must accept newer contiguous identities on passes that do not promote.

Consensus-critical payment and offer changes need tests against rippled's
behaviour, covering both trust-line account orderings, the typed zero for a
missing line, fully and partly funded offers, self offers worse than the
limit, self cancellation at equal quality, and the boundary between the first
and second book qualities. Keep the per-flow AMM context shared across the
reverse and forward passes; a candidate strand must not commit AMM iteration
state unless it is selected.

## Code style

Format with the repository's `rustfmt.toml`:

```bash
cargo fmt --all
```

Lint locally with:

```bash
just clippy                # cargo clippy --workspace --all-targets -- -D warnings
```

CI is less strict (`.github/workflows/ci.yml`). It runs:

- `cargo check --workspace`
- `cargo fmt --all -- --check`
- `cargo clippy --workspace --lib --bins -- -D clippy::correctness -A clippy::all`
- tests for `protocol`, `consensus`, `quaxar-main`, `nodestore`, `shamap`,
  `ledger` and `overlay`

## Commit messages

Commits follow [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>(optional-scope): <description>

[optional body]
```

Allowed types: `build`, `chore`, `ci`, `docs`, `feat`, `fix`, `perf`,
`refactor`, `revert`, `style`, `test`. A `!` before the colon marks a breaking
change. Examples:

```
feat(rpc): add account_tx handler
fix(nodestore): bound prune batches on large databases
docs: add a thread table to ARCHITECTURE.md
```

CI checks commit messages on pull requests and pushes to `main`. To run the
same check locally:

```bash
git config core.hooksPath .githooks
```

## Pull requests

1. Fork the repository and branch from `main` with a descriptive name, such as
   `feat/account-tx-rpc` or `fix/prune-batch-bound`.
2. Make the change with tests.
3. Run `cargo fmt --all`, `just clippy` and `cargo test --workspace`.
4. Open a pull request. CI must pass, and a code owner reviews it.

## Where code lives

| Crate | Responsibility |
|-------|---------------|
| `xrpl/protocol` | Wire types, serialization, protobuf definitions |
| `xrpl/basics` | Utility types, tagged integers, time, config |
| `xrpl/shamap` | SHAMap trie (state and transaction trees) |
| `xrpl/core` | Cryptography, key derivation, signing |
| `xrpl/resource` | Load management and resource tracking |
| `xrpld/acquisition` | Acquisition coordinator: recovery anchor, phase machine, per-hash sessions, retries, durable handoff |
| `xrpld/app` | Application owner, preferred-LCL policy, LCL switch, NetworkOps, jobs, validator services |
| `xrpld/core` | Port configuration, RPC status and SQLite state utilities (`quaxar-core`) |
| `xrpld/consensus` | XRPL consensus protocol |
| `xrpld/ledger` | Ledger state and the open/closed/validated lifecycle |
| `xrpld/overlay` | P2P networking and peer messages |
| `xrpld/nodestore` | fjall node store, pruned index, node object persistence |
| `xrpld/rdb` | Relational ledger and transaction metadata |
| `xrpld/rpc` | JSON-RPC method handlers |
| `xrpld/server` | HTTP/WebSocket server and request routing |
| `xrpld/perflog` | Runtime activity and performance counters |
| `xrpld/tx` | Transaction processing and application |
| `xrpld/metrics` | Metrics recording (`quaxar-metrics`) |
| `xrpld/cli` | Operator commands (`quaxar-cli`) |
| `xrpld/main` | Bootstrap and the `quaxar` binary (`quaxar-main`) |

`xrpld/rpc-integration-tests` is a test-only workspace member.

Read [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) before changing runtime
ownership or ledger flow.

## Naming

The `xrpld/` directory stays for comparison with upstream. Do not carry that
name into new packages, binaries, services, config paths, environment
variables, logs or metrics; use `quaxar` at every operator-facing boundary.
Use `rippled` names in parity comments and keep compatible on-disk and wire
formats explicit.

In documentation, command examples use the installed `quaxar` binary and
quaxar service, config and data paths. Crate maps may show the real `xrpld/`
source paths. When you change the CLI or config, check `quaxar --help`, the
packaged config files and the operator guides in the same pull request.

## Good first contributions

- Missing RPC handlers: follow the pattern in `xrpld/rpc/src/`.
- Test coverage: find untested paths, for example with `cargo llvm-cov`.
- Documentation that matches the code.
- New diagnostic commands for the CLI.
- Clearer error messages with `thiserror` context or `tracing` spans.

Issues labelled `good first issue` are a good place to start. Ask questions in
GitHub Discussions.
