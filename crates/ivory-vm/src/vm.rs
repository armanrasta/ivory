//! wasmi interpreter and `env` host functions.

use ivory_core::Log;
use ivory_ledger::{self, LedgerError};
use ivory_primitives::{Address, Bytes, H256, U256};
use ivory_state::StateDB;
use std::collections::HashMap;
use std::sync::Mutex;

use wasmi::{Caller, Config, Engine, Extern, Linker, Module, Store};

use crate::error::VmError;

/// Result of a WASM invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VmOutput {
    /// Call returned without trap.
    pub success: bool,
    /// `i32` return of `call` if present.
    pub return_value: Option<i32>,
    /// Bytes returned through `env.return_data`.
    pub return_data: Option<Vec<u8>>,
    /// Logs from `env.emit_log` and `env.emit_log_words`.
    pub logs: Vec<Log>,
    /// Remaining fuel (equals `gas_limit` minus consumed).
    pub gas_left: u64,
}

struct Host {
    state: StateDB,
    address: Address,
    caller: Address,
    logs: Vec<Log>,
    calldata: Vec<u8>,
    return_data: Vec<u8>,
}

fn read_word(caller: &Caller<'_, Host>, ptr: i32) -> Option<[u8; 32]> {
    let offset = usize::try_from(ptr).ok()?;
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else {
        return None;
    };
    let end = offset.checked_add(32)?;
    let slice = memory.data(caller).get(offset..end)?;
    let mut word = [0u8; 32];
    word.copy_from_slice(slice);
    Some(word)
}

fn write_word(caller: &mut Caller<'_, Host>, ptr: i32, word: &[u8; 32]) -> bool {
    let Ok(offset) = usize::try_from(ptr) else {
        return false;
    };
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else {
        return false;
    };
    let Some(end) = offset.checked_add(32) else {
        return false;
    };
    let Some(dst) = memory.data_mut(caller).get_mut(offset..end) else {
        return false;
    };
    dst.copy_from_slice(word);
    true
}

fn read_bytes(caller: &Caller<'_, Host>, ptr: i32, len: i32, max: usize) -> Option<Vec<u8>> {
    let len = usize::try_from(len).ok()?;
    if len > max {
        return None;
    }
    let offset = usize::try_from(ptr).ok()?;
    let Some(Extern::Memory(memory)) = caller.get_export("memory") else {
        return None;
    };
    let end = offset.checked_add(len)?;
    let slice = memory.data(caller).get(offset..end)?;
    Some(slice.to_vec())
}

fn decode_address(word: &[u8; 32]) -> Option<Address> {
    if word[..12].iter().any(|b| *b != 0) {
        return None;
    }
    let mut bytes = [0u8; 20];
    bytes.copy_from_slice(&word[12..]);
    Some(Address::from_bytes(bytes))
}

fn ledger_code(err: LedgerError) -> i32 {
    match err {
        LedgerError::InsufficientBalance | LedgerError::InsufficientSupply => 1,
        LedgerError::Overflow => 3,
        LedgerError::InvalidArgument | LedgerError::LimitReached => 2,
    }
}

fn slot_key(slot: i32) -> H256 {
    let mut bytes = [0u8; 32];
    bytes[28..32].copy_from_slice(&slot.to_be_bytes());
    H256::from_bytes(bytes)
}

fn topic_from_i32(topic: i32) -> H256 {
    let mut bytes = [0u8; 32];
    bytes[28..32].copy_from_slice(&topic.to_be_bytes());
    H256::from_bytes(bytes)
}

/// wasmi engine wrapper.
pub struct WasmVm {
    engine: Engine,
    modules: Mutex<HashMap<Vec<u8>, Module>>,
}

impl Default for WasmVm {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmVm {
    /// Default wasmi engine with fuel metering enabled.
    #[must_use]
    pub fn new() -> Self {
        let mut config = Config::default();
        config.consume_fuel(true);
        Self {
            engine: Engine::new(&config),
            modules: Mutex::new(HashMap::new()),
        }
    }

    /// Load `code`, instantiate with host imports, call `call`.
    ///
    /// `gas_limit` is remaining gas after intrinsic. Zero fuel cannot execute
    /// instructions (fuel metering is always on).
    ///
    /// # Errors
    ///
    /// [`VmError`] on invalid modules, missing exports, traps, or out-of-fuel.
    pub fn execute(
        &self,
        code: &[u8],
        state: &StateDB,
        address: Address,
        gas_limit: u64,
        input: &[u8],
    ) -> Result<VmOutput, VmError> {
        self.execute_with_caller(code, state, address, address, gas_limit, input)
    }

    /// Load `code`, instantiate with host imports, call `call`, exposing the
    /// transaction sender as `caller`.
    ///
    /// `gas_limit` is remaining gas after intrinsic. Zero fuel cannot execute
    /// instructions (fuel metering is always on).
    ///
    /// # Errors
    ///
    /// [`VmError`] on invalid modules, missing exports, traps, or out-of-fuel.
    pub fn execute_with_caller(
        &self,
        code: &[u8],
        state: &StateDB,
        address: Address,
        caller: Address,
        gas_limit: u64,
        input: &[u8],
    ) -> Result<VmOutput, VmError> {
        let module = {
            let cached = self
                .modules
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(code)
                .cloned();
            if let Some(module) = cached {
                module
            } else {
                let module = Module::new(&self.engine, code)
                    .map_err(|e| VmError::InvalidModule(e.to_string()))?;
                let mut cache = self.modules.lock().unwrap_or_else(|e| e.into_inner());
                if cache.len() >= 64 {
                    cache.clear();
                }
                cache.insert(code.to_vec(), module.clone());
                module
            }
        };
        let mut store = Store::new(
            &self.engine,
            Host {
                state: state.clone(),
                address,
                caller,
                logs: Vec::new(),
                calldata: input.to_vec(),
                return_data: Vec::new(),
            },
        );
        store
            .set_fuel(gas_limit)
            .map_err(|e| VmError::Instantiate(e.to_string()))?;
        let mut linker = Linker::new(&self.engine);

        linker
            .func_wrap(
                "env",
                "storage_get",
                |caller: Caller<'_, Host>, slot: i32| -> i64 {
                    let host = caller.data();
                    let val = host.state.get_storage(&host.address, &slot_key(slot));
                    val.0[0] as i64
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "storage_set",
                |mut caller: Caller<'_, Host>, slot: i32, value: i64| {
                    let host = caller.data_mut();
                    host.state
                        .set_storage(host.address, slot_key(slot), U256::from(value as u64));
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "emit_log",
                |mut caller: Caller<'_, Host>, topic: i32| {
                    let host = caller.data_mut();
                    let addr = host.address;
                    host.logs.push(Log {
                        address: addr,
                        topics: vec![topic_from_i32(topic)],
                        data: Bytes::new(),
                    });
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap("env", "calldata_len", |caller: Caller<'_, Host>| -> i32 {
                caller.data().calldata.len() as i32
            })
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "calldata_at",
                |caller: Caller<'_, Host>, index: i32| -> i32 {
                    caller
                        .data()
                        .calldata
                        .get(index as usize)
                        .copied()
                        .map(i32::from)
                        .unwrap_or(0)
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "caller",
                |mut caller: Caller<'_, Host>, out_ptr: i32| -> i32 {
                    let word = caller.data().caller.to_h256().to_bytes();
                    if write_word(&mut caller, out_ptr, &word) {
                        0
                    } else {
                        2
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_get",
                |mut caller: Caller<'_, Host>, key_ptr: i32, out_ptr: i32| -> i32 {
                    let Some(key) = read_word(&caller, key_ptr) else {
                        return 2;
                    };
                    let value = {
                        let host = caller.data();
                        ivory_ledger::entry_get(&host.state, host.address, H256::from_bytes(key))
                    };
                    match value {
                        Some(value) => {
                            if write_word(&mut caller, out_ptr, &value.to_be_bytes()) {
                                1
                            } else {
                                2
                            }
                        }
                        None => 0,
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_set",
                |caller: Caller<'_, Host>, key_ptr: i32, value_ptr: i32| -> i32 {
                    let Some(key) = read_word(&caller, key_ptr) else {
                        return 2;
                    };
                    let Some(value) = read_word(&caller, value_ptr) else {
                        return 2;
                    };
                    let host = caller.data();
                    match ivory_ledger::entry_set(
                        &host.state,
                        host.address,
                        H256::from_bytes(key),
                        U256::from_be_bytes(value),
                    ) {
                        Ok(()) => 0,
                        Err(err) => ledger_code(err),
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_balance",
                |mut caller: Caller<'_, Host>,
                 asset_ptr: i32,
                 holder_ptr: i32,
                 out_ptr: i32|
                 -> i32 {
                    let Some(asset) = read_word(&caller, asset_ptr) else {
                        return 2;
                    };
                    let Some(holder_word) = read_word(&caller, holder_ptr) else {
                        return 2;
                    };
                    let Some(holder) = decode_address(&holder_word) else {
                        return 2;
                    };
                    let value = {
                        let host = caller.data();
                        ivory_ledger::balance(
                            &host.state,
                            host.address,
                            H256::from_bytes(asset),
                            holder,
                        )
                    };
                    if write_word(&mut caller, out_ptr, &value.to_be_bytes()) {
                        0
                    } else {
                        2
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_supply",
                |mut caller: Caller<'_, Host>, asset_ptr: i32, out_ptr: i32| -> i32 {
                    let Some(asset) = read_word(&caller, asset_ptr) else {
                        return 2;
                    };
                    let value = {
                        let host = caller.data();
                        ivory_ledger::supply(&host.state, host.address, H256::from_bytes(asset))
                    };
                    if write_word(&mut caller, out_ptr, &value.to_be_bytes()) {
                        0
                    } else {
                        2
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_transfer",
                |caller: Caller<'_, Host>,
                 asset_ptr: i32,
                 from_ptr: i32,
                 to_ptr: i32,
                 amount_ptr: i32|
                 -> i32 {
                    let Some(asset) = read_word(&caller, asset_ptr) else {
                        return 2;
                    };
                    let Some(from_word) = read_word(&caller, from_ptr) else {
                        return 2;
                    };
                    let Some(from) = decode_address(&from_word) else {
                        return 2;
                    };
                    let Some(to_word) = read_word(&caller, to_ptr) else {
                        return 2;
                    };
                    let Some(to) = decode_address(&to_word) else {
                        return 2;
                    };
                    let Some(amount) = read_word(&caller, amount_ptr) else {
                        return 2;
                    };
                    let host = caller.data();
                    match ivory_ledger::transfer(
                        &host.state,
                        host.address,
                        H256::from_bytes(asset),
                        from,
                        to,
                        U256::from_be_bytes(amount),
                    ) {
                        Ok(()) => 0,
                        Err(err) => ledger_code(err),
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_mint",
                |caller: Caller<'_, Host>, asset_ptr: i32, to_ptr: i32, amount_ptr: i32| -> i32 {
                    let Some(asset) = read_word(&caller, asset_ptr) else {
                        return 2;
                    };
                    let Some(to_word) = read_word(&caller, to_ptr) else {
                        return 2;
                    };
                    let Some(to) = decode_address(&to_word) else {
                        return 2;
                    };
                    let Some(amount) = read_word(&caller, amount_ptr) else {
                        return 2;
                    };
                    let host = caller.data();
                    match ivory_ledger::mint(
                        &host.state,
                        host.address,
                        H256::from_bytes(asset),
                        to,
                        U256::from_be_bytes(amount),
                    ) {
                        Ok(()) => 0,
                        Err(err) => ledger_code(err),
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "ledger_burn",
                |caller: Caller<'_, Host>, asset_ptr: i32, from_ptr: i32, amount_ptr: i32| -> i32 {
                    let Some(asset) = read_word(&caller, asset_ptr) else {
                        return 2;
                    };
                    let Some(from_word) = read_word(&caller, from_ptr) else {
                        return 2;
                    };
                    let Some(from) = decode_address(&from_word) else {
                        return 2;
                    };
                    let Some(amount) = read_word(&caller, amount_ptr) else {
                        return 2;
                    };
                    let host = caller.data();
                    match ivory_ledger::burn(
                        &host.state,
                        host.address,
                        H256::from_bytes(asset),
                        from,
                        U256::from_be_bytes(amount),
                    ) {
                        Ok(()) => 0,
                        Err(err) => ledger_code(err),
                    }
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "return_data",
                |mut caller: Caller<'_, Host>, ptr: i32, len: i32| -> i32 {
                    let Some(bytes) = read_bytes(&caller, ptr, len, 1_048_576) else {
                        return 2;
                    };
                    caller.data_mut().return_data = bytes;
                    0
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        linker
            .func_wrap(
                "env",
                "emit_log_words",
                |mut caller: Caller<'_, Host>,
                 topics_ptr: i32,
                 topics_count: i32,
                 data_ptr: i32,
                 data_len: i32|
                 -> i32 {
                    let Ok(count) = usize::try_from(topics_count) else {
                        return 2;
                    };
                    if count > 16 || topics_ptr < 0 {
                        return 2;
                    }
                    let Some(data) = read_bytes(&caller, data_ptr, data_len, 65_536) else {
                        return 2;
                    };
                    let Some(topics_bytes) =
                        read_bytes(&caller, topics_ptr, topics_count.saturating_mul(32), 512)
                    else {
                        return 2;
                    };
                    let mut topics = Vec::with_capacity(count);
                    for chunk in topics_bytes.chunks_exact(32) {
                        let mut word = [0u8; 32];
                        word.copy_from_slice(chunk);
                        topics.push(H256::from_bytes(word));
                    }
                    let host = caller.data_mut();
                    let address = host.address;
                    host.logs.push(Log {
                        address,
                        topics,
                        data: Bytes::from_vec(data),
                    });
                    0
                },
            )
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        let instance = linker
            .instantiate(&mut store, &module)
            .map_err(|e| VmError::Instantiate(e.to_string()))?
            .start(&mut store)
            .map_err(|e| VmError::Instantiate(e.to_string()))?;

        let Some(func) = instance.get_func(&store, "call") else {
            let gas_left = remaining_fuel(&store, gas_limit);
            return Ok(VmOutput {
                success: true,
                return_value: None,
                return_data: None,
                logs: store.into_data().logs,
                gas_left,
            });
        };

        let call_result = if let Ok(typed) = func.typed::<(), i32>(&store) {
            typed.call(&mut store, ()).map(Some)
        } else if let Ok(typed) = func.typed::<(), ()>(&store) {
            typed.call(&mut store, ()).map(|()| None)
        } else {
            return Err(VmError::Export(
                "call must have type () -> i32 or () -> ()".into(),
            ));
        };

        match call_result {
            Ok(return_value) => {
                let gas_left = remaining_fuel(&store, gas_limit);
                let data = store.into_data();
                let return_data = if data.return_data.is_empty() {
                    None
                } else {
                    Some(data.return_data)
                };
                Ok(VmOutput {
                    success: true,
                    return_value,
                    return_data,
                    logs: data.logs,
                    gas_left,
                })
            }
            Err(e) => Err(VmError::Trap(e.to_string())),
        }
    }
}

fn remaining_fuel(store: &Store<Host>, _gas_limit: u64) -> u64 {
    store.get_fuel().unwrap_or(0)
}
