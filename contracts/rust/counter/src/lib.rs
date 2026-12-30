//! Generic Rust counter / key-value contract.
//!
//! Calldata format:
//! - `0 | key32` get value (returns 32 bytes, or empty if missing)
//! - `1 | key32 | delta_u64_be` add delta to entry
//! - `2 | key32 | value32` set entry
//! - `3 | key32` return caller address (20 bytes)
//! - `4 | key32` emit a log with key as topic
//!
//! This is ordinary Rust code; add any business logic and state shape you need.

use ivory_contract_sdk::{
    calldata, caller, emit_log, ledger_get, ledger_set, return_data, word_u64,
};

#[no_mangle]
pub extern "C" fn call() -> i32 {
    let data = calldata();
    if data.len() < 33 {
        return 2;
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&data[1..33]);

    match data[0] {
        0 => match ledger_get(key) {
            Some(value) => {
                if return_data(&value).is_ok() {
                    0
                } else {
                    2
                }
            }
            None => {
                let _ = return_data(&[]);
                1
            }
        },
        1 => {
            if data.len() < 41 {
                return 2;
            }
            let mut delta_bytes = [0u8; 8];
            delta_bytes.copy_from_slice(&data[33..41]);
            let delta = u64::from_be_bytes(delta_bytes);
            let current = ledger_get(key).map_or(0u64, |word| {
                let mut tail = [0u8; 8];
                tail.copy_from_slice(&word[24..32]);
                u64::from_be_bytes(tail)
            });
            let Some(next) = current.checked_add(delta) else {
                return 3;
            };
            let value = word_u64(next);
            if ledger_set(key, value).is_err() || return_data(&value).is_err() {
                return 2;
            }
            0
        }
        2 => {
            if data.len() < 65 {
                return 2;
            }
            let mut value = [0u8; 32];
            value.copy_from_slice(&data[33..65]);
            if ledger_set(key, value).is_err() || return_data(&value).is_err() {
                return 2;
            }
            0
        }
        3 => {
            if return_data(&caller()).is_ok() {
                0
            } else {
                2
            }
        }
        4 => {
            if emit_log(&[key], b"counter").is_err() {
                return 2;
            }
            0
        }
        _ => 2,
    }
}
