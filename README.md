# R environment tools

Performant R installation discovery and JSON-RPC tooling.

This workspace provides `ret`, a CLI and stdio JSON-RPC server for discovering R installations, classifying them by manager, and resolving normalized installation metadata. For the protocol surface, see [docs/JSONRPC.md](./docs/JSONRPC.md). For a minimal client, see [docs/sample.js](./docs/sample.js).

## Installation Types Supported

- Conda and Mamba-managed R installs
- Pixi
- rig
- Homebrew
- Nix
- Guix
- Spack
- Environment Modules
- macOS framework installs
- MacPorts
- Linux global installs
- Windows Registry
- R for Windows (HQ layout)
- Scoop
- Chocolatey
- PATH and other global executable locations

## Features

- Discovery of global and manager-owned R installations
- Explicit directory and executable search
- Resolution of a single `R`, `Rscript`, or installation home into normalized metadata
- JSON-RPC server and CLI both use native RET installation schema

## Workspace Docs

- [JSON-RPC reference](./docs/JSONRPC.md)
- [JSON-RPC sample client](./docs/sample.js)
- [RET crate overview](./crates/ret/README.md)

## Discovery session measurements

Run the Unix integration tests against the local debug server with the full CI sample sizes.

```sh
RET_BENCH_SIZES=10,100,500,1000 cargo test --locked -p ret --test jsonrpc_transport performance -- --nocapture --test-threads=1
```

Each `RET_SESSION` record describes a cold start, a restart with the same cache, a warm refresh or a refresh after replacing one environment. The test compares the entire sorted inventory, including duplicate counts. It records client time to the first notification, startup to first notification when applicable, total RPC time, server duration and Linux resident memory. The Linux x64 build uploads the records as `ret-session-linux-x64`. Timings are observations and have no fixed pass threshold.

The scale fixture uses synthetic Pixi metadata. Separate tests count full R probes across restarts and launcher changes, and check that two overlapping resolutions allow a configuration request to complete.
