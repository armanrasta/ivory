# Ivory contracts

Ivory runs arbitrary WASM contracts. Write them in Rust (recommended) or WAT,
compile to WASM, and deploy them with a YAML manifest.

## Write a Rust contract

A contract is a normal Rust crate that depends on `crates/ivory-contract-sdk`
and exports a `call` function:

```rust
use ivory_contract_sdk::{calldata, return_data};

#[no_mangle]
pub extern "C" fn call() -> i32 {
    let _data = calldata();
    let _ = return_data(b"hello");
    0
}
```

The SDK exposes the generic host API:

- `calldata()`, `caller()`, `return_data(&[u8])`
- `emit_log(&[[u8; 32]], &[u8])`
- `ledger_get`, `ledger_set` (contract-owned key/value entries)
- `ledger_balance`, `ledger_supply`, `ledger_mint`, `ledger_burn`, `ledger_transfer`
- legacy fixed-slot `storage_get`, `storage_set`

Each contract gets its own ledger namespace and storage, so any business logic
fits: tokens, credits, supply-chain records, approvals, registries, or anything
else. There is no protocol-level "credit" module.

See `contracts/rust/counter/` for a complete generic Rust contract. It shows
key/value state, arbitrary return bytes, caller inspection, and logs.

## Build and deploy

```sh
ivory-dev new my-app
cd my-app

# Build the Rust contract crate to WASM (release, debug info disabled)
ivory-dev build contracts/counter

# Deploy the YAML manifest pointing at the built WASM
ivory-dev deploy contracts/counter/contract.yaml --chain local
```

`ivory-dev deploy <crate-directory>` also builds the Rust crate first if the
directory contains a `Cargo.toml` and `contract.yaml`. The build uses
`wasm32-unknown-unknown` and release mode; install the target once with:

```sh
rustup target add wasm32-unknown-unknown
```

Manifests are YAML (`name`, `schema`, `description`, `source`, optional `wat`).
`source` may be a `.wasm` file produced from Rust or a `.wat` file for small
raw examples. `contracts/credit.wat` is kept only as one optional sample of a
contract using the generic ledger; it is not built into the node.
