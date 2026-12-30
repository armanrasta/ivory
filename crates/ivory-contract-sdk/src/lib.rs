//! Rust authoring SDK for arbitrary Ivory WASM contracts.
//!
//! Contracts compile to `wasm32-unknown-unknown` and export:
//! - `memory` (normal Rust cdylib export)
//! - `call()` returning `i32` (0 means ok; the contract may use subsets)
//!
//! Host imports are generic: calldata, caller, arbitrary return bytes, logs,
//! key-value entries, and asset balances/supply. Business rules remain in the
//! contract itself.

#![allow(clippy::missing_safety_doc)]

mod abi {
    #[cfg(target_arch = "wasm32")]
    #[link(wasm_import_module = "env")]
    unsafe extern "C" {
        pub fn storage_get(slot: i32) -> i64;
        pub fn storage_set(slot: i32, value: i64);
        pub fn calldata_len() -> i32;
        pub fn calldata_at(index: i32) -> i32;
        pub fn caller(out_ptr: *mut u8) -> i32;
        pub fn return_data(ptr: *const u8, len: i32) -> i32;
        pub fn emit_log_words(
            topics_ptr: *const u8,
            topics_count: i32,
            data_ptr: *const u8,
            data_len: i32,
        ) -> i32;
        pub fn ledger_get(key_ptr: *const u8, out_ptr: *mut u8) -> i32;
        pub fn ledger_set(key_ptr: *const u8, value_ptr: *const u8) -> i32;
        pub fn ledger_balance(asset_ptr: *const u8, holder_ptr: *const u8, out_ptr: *mut u8)
        -> i32;
        pub fn ledger_supply(asset_ptr: *const u8, out_ptr: *mut u8) -> i32;
        pub fn ledger_transfer(
            asset_ptr: *const u8,
            from_ptr: *const u8,
            to_ptr: *const u8,
            amount_ptr: *const u8,
        ) -> i32;
        pub fn ledger_mint(asset_ptr: *const u8, to_ptr: *const u8, amount_ptr: *const u8) -> i32;
        pub fn ledger_burn(asset_ptr: *const u8, from_ptr: *const u8, amount_ptr: *const u8)
        -> i32;
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn storage_get(_slot: i32) -> i64 {
        0
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn storage_set(_slot: i32, _value: i64) {}
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn calldata_len() -> i32 {
        0
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn calldata_at(_index: i32) -> i32 {
        0
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn caller(_out_ptr: *mut u8) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn return_data(_ptr: *const u8, _len: i32) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn emit_log_words(
        _topics_ptr: *const u8,
        _topics_count: i32,
        _data_ptr: *const u8,
        _data_len: i32,
    ) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_get(_key_ptr: *const u8, _out_ptr: *mut u8) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_set(_key_ptr: *const u8, _value_ptr: *const u8) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_balance(
        _asset_ptr: *const u8,
        _holder_ptr: *const u8,
        _out_ptr: *mut u8,
    ) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_supply(_asset_ptr: *const u8, _out_ptr: *mut u8) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_transfer(
        _asset_ptr: *const u8,
        _from_ptr: *const u8,
        _to_ptr: *const u8,
        _amount_ptr: *const u8,
    ) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_mint(
        _asset_ptr: *const u8,
        _to_ptr: *const u8,
        _amount_ptr: *const u8,
    ) -> i32 {
        2
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub unsafe fn ledger_burn(
        _asset_ptr: *const u8,
        _from_ptr: *const u8,
        _amount_ptr: *const u8,
    ) -> i32 {
        2
    }
}

/// Read the transaction call bytes.
#[must_use]
pub fn calldata() -> Vec<u8> {
    let len = unsafe { abi::calldata_len() }.max(0) as usize;
    let mut out = Vec::with_capacity(len.min(1_048_576));
    for i in 0..len {
        out.push(unsafe { abi::calldata_at(i as i32) } as u8);
    }
    out
}

/// Address of the transaction sender.
#[must_use]
pub fn caller() -> [u8; 20] {
    let mut word = [0u8; 32];
    let _ = unsafe { abi::caller(word.as_mut_ptr()) };
    let mut out = [0u8; 20];
    out.copy_from_slice(&word[12..]);
    out
}

/// Set arbitrary bytes as the call output. Returns the host status (0 ok).
pub fn return_data(data: &[u8]) -> Result<(), i32> {
    let status = unsafe { abi::return_data(data.as_ptr(), data.len() as i32) };
    if status == 0 { Ok(()) } else { Err(status) }
}

/// Emit a log with arbitrary 32-byte topics and data.
pub fn emit_log(topics: &[[u8; 32]], data: &[u8]) -> Result<(), i32> {
    let topics_count = i32::try_from(topics.len()).map_err(|_| 2)?;
    let topics_ptr = topics.as_ptr().cast::<u8>();
    let status =
        unsafe { abi::emit_log_words(topics_ptr, topics_count, data.as_ptr(), data.len() as i32) };
    if status == 0 { Ok(()) } else { Err(status) }
}

/// Read one generic ledger entry owned by this contract.
#[must_use]
pub fn ledger_get(key: [u8; 32]) -> Option<[u8; 32]> {
    let mut out = [0u8; 32];
    match unsafe { abi::ledger_get(key.as_ptr(), out.as_mut_ptr()) } {
        1 => Some(out),
        _ => None,
    }
}

/// Write one generic ledger entry owned by this contract.
pub fn ledger_set(key: [u8; 32], value: [u8; 32]) -> Result<(), i32> {
    check(unsafe { abi::ledger_set(key.as_ptr(), value.as_ptr()) })
}

/// Read an asset balance for a holder.
#[must_use]
pub fn ledger_balance(asset: [u8; 32], holder: [u8; 20]) -> [u8; 32] {
    let holder_word = address_word(holder);
    let mut out = [0u8; 32];
    let _ = unsafe { abi::ledger_balance(asset.as_ptr(), holder_word.as_ptr(), out.as_mut_ptr()) };
    out
}

/// Read an asset's total supply.
#[must_use]
pub fn ledger_supply(asset: [u8; 32]) -> [u8; 32] {
    let mut out = [0u8; 32];
    let _ = unsafe { abi::ledger_supply(asset.as_ptr(), out.as_mut_ptr()) };
    out
}

/// Transfer an asset amount from one holder to another.
pub fn ledger_transfer(
    asset: [u8; 32],
    from: [u8; 20],
    to: [u8; 20],
    amount: [u8; 32],
) -> Result<(), i32> {
    let from_word = address_word(from);
    let to_word = address_word(to);
    check(unsafe {
        abi::ledger_transfer(
            asset.as_ptr(),
            from_word.as_ptr(),
            to_word.as_ptr(),
            amount.as_ptr(),
        )
    })
}

/// Mint an asset amount to a holder.
pub fn ledger_mint(asset: [u8; 32], to: [u8; 20], amount: [u8; 32]) -> Result<(), i32> {
    let to_word = address_word(to);
    check(unsafe { abi::ledger_mint(asset.as_ptr(), to_word.as_ptr(), amount.as_ptr()) })
}

/// Burn an asset amount from a holder.
pub fn ledger_burn(asset: [u8; 32], from: [u8; 20], amount: [u8; 32]) -> Result<(), i32> {
    let from_word = address_word(from);
    check(unsafe { abi::ledger_burn(asset.as_ptr(), from_word.as_ptr(), amount.as_ptr()) })
}

/// Legacy fixed-slot storage read.
#[must_use]
pub fn storage_get(slot: i32) -> i64 {
    unsafe { abi::storage_get(slot) }
}

/// Legacy fixed-slot storage write.
pub fn storage_set(slot: i32, value: i64) {
    unsafe { abi::storage_set(slot, value) };
}

/// Encode a `u64` as a big-endian 32-byte word.
#[must_use]
pub fn word_u64(value: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[24..].copy_from_slice(&value.to_be_bytes());
    out
}

/// Encode an address as the host's 32-byte padded word (helper for clients/tests).
#[must_use]
pub fn address_word(address: [u8; 20]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[12..].copy_from_slice(&address);
    out
}

fn check(status: i32) -> Result<(), i32> {
    if status == 0 { Ok(()) } else { Err(status) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_helpers_are_big_endian_padded() {
        assert_eq!(word_u64(1)[31], 1);
        assert_eq!(word_u64(1)[..31], [0u8; 31]);
        let word = address_word([7u8; 20]);
        assert_eq!(word[..12], [0u8; 12]);
        assert_eq!(word[12..], [7u8; 20]);
    }
}
