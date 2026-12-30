// crates/ivory-rpc/src/types.rs

//! RPC API types

use ivory_primitives::{Address, U256};
use serde::Deserialize;

/// Block number parameter
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum BlockNumberOrTag {
    /// Specific block number
    Number(u64),
    /// Block tag
    Tag(BlockTag),
}

/// Block tags
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlockTag {
    Latest,
    Earliest,
    Pending,
    Safe,
    Finalized,
}

/// Transaction request (for eth_call, eth_estimateGas)
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransactionRequest {
    pub from: Option<Address>,
    pub to: Option<Address>,
    pub gas: Option<U256>,
    pub gas_price: Option<U256>,
    pub value: Option<U256>,
    pub data: Option<String>,
    pub nonce: Option<U256>,
}
