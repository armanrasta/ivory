//! Generic contract-owned ledger: key/value entries, balances, and supplies.
//!
//! Every contract owns its own ledger namespace inside its account storage.
//! Business rules (admin, caps, freezes, credit workflows) belong in the
//! contract, not here.

use ivory_primitives::{Address, H256, U256, keccak256};
use ivory_state::StateDB;
use thiserror::Error;

const DOMAIN: &[u8] = b"ivory.ledger.v1";
const MAX_LIST: u64 = 100_000;

/// Generic ledger errors returned to callers and the VM host.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum LedgerError {
    #[error("invalid ledger argument")]
    InvalidArgument,
    #[error("insufficient balance")]
    InsufficientBalance,
    #[error("insufficient supply")]
    InsufficientSupply,
    #[error("ledger overflow")]
    Overflow,
    #[error("ledger list limit reached")]
    LimitReached,
}

/// One generic contract entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerEntry {
    pub key: H256,
    pub value: U256,
}

/// One contract-owned asset supply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LedgerAsset {
    pub asset: H256,
    pub supply: U256,
}

fn slot(parts: &[&[u8]]) -> H256 {
    let mut buf = Vec::with_capacity(DOMAIN.len() + parts.len() * 4 + 64);
    buf.extend_from_slice(DOMAIN);
    for part in parts {
        buf.extend_from_slice(&(part.len() as u32).to_be_bytes());
        buf.extend_from_slice(part);
    }
    keccak256(&buf)
}

fn entry_value_slot(key: H256) -> H256 {
    slot(&[b"entry_value", key.as_bytes()])
}
fn entry_present_slot(key: H256) -> H256 {
    slot(&[b"entry_present", key.as_bytes()])
}
fn entry_count_slot() -> H256 {
    slot(&[b"entry_count"])
}
fn entry_index_slot(index: u64) -> H256 {
    slot(&[b"entry_index", &index.to_be_bytes()])
}
fn balance_slot(asset: H256, holder: Address) -> H256 {
    slot(&[b"balance", asset.as_bytes(), holder.as_bytes()])
}
fn supply_slot(asset: H256) -> H256 {
    slot(&[b"supply", asset.as_bytes()])
}
fn asset_present_slot(asset: H256) -> H256 {
    slot(&[b"asset_present", asset.as_bytes()])
}
fn asset_count_slot() -> H256 {
    slot(&[b"asset_count"])
}
fn asset_index_slot(index: u64) -> H256 {
    slot(&[b"asset_index", &index.to_be_bytes()])
}

fn h256_to_u256(value: H256) -> U256 {
    U256::from_be_bytes(*value.as_bytes())
}

fn u256_to_h256(value: U256) -> H256 {
    H256::from_bytes(value.to_be_bytes())
}

/// Read a contract entry. `None` means the key was never set.
#[must_use]
pub fn entry_get(state: &StateDB, contract: Address, key: H256) -> Option<U256> {
    if state
        .get_storage(&contract, &entry_present_slot(key))
        .is_zero()
    {
        return None;
    }
    Some(state.get_storage(&contract, &entry_value_slot(key)))
}

/// Set a contract entry; first write indexes it for listing.
///
/// # Errors
///
/// [`LedgerError::InvalidArgument`] for an empty key or zero contract, or
/// [`LedgerError::LimitReached`] when the entry list is full.
pub fn entry_set(
    state: &StateDB,
    contract: Address,
    key: H256,
    value: U256,
) -> Result<(), LedgerError> {
    if contract.is_zero() || key.is_zero() {
        return Err(LedgerError::InvalidArgument);
    }
    let present = entry_present_slot(key);
    if state.get_storage(&contract, &present).is_zero() {
        let count = state.get_storage(&contract, &entry_count_slot()).low_u64();
        if count >= MAX_LIST {
            return Err(LedgerError::LimitReached);
        }
        state.set_storage(contract, present, U256::ONE);
        state.set_storage(contract, entry_index_slot(count), h256_to_u256(key));
        state.set_storage(contract, entry_count_slot(), U256::from(count + 1));
    }
    state.set_storage(contract, entry_value_slot(key), value);
    Ok(())
}

/// List all entries for a contract in insertion order.
#[must_use]
pub fn list_entries(state: &StateDB, contract: Address) -> Vec<LedgerEntry> {
    let count = state
        .get_storage(&contract, &entry_count_slot())
        .low_u64()
        .min(MAX_LIST);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let key = u256_to_h256(state.get_storage(&contract, &entry_index_slot(i)));
        if state
            .get_storage(&contract, &entry_present_slot(key))
            .is_zero()
        {
            continue;
        }
        out.push(LedgerEntry {
            key,
            value: state.get_storage(&contract, &entry_value_slot(key)),
        });
    }
    out
}

/// Balance of `holder` for `asset` in `contract`.
#[must_use]
pub fn balance(state: &StateDB, contract: Address, asset: H256, holder: Address) -> U256 {
    if contract.is_zero() || asset.is_zero() || holder.is_zero() {
        return U256::ZERO;
    }
    state.get_storage(&contract, &balance_slot(asset, holder))
}

/// Total supply of `asset` in `contract`.
#[must_use]
pub fn supply(state: &StateDB, contract: Address, asset: H256) -> U256 {
    if contract.is_zero() || asset.is_zero() {
        return U256::ZERO;
    }
    state.get_storage(&contract, &supply_slot(asset))
}

fn ensure_asset(state: &StateDB, contract: Address, asset: H256) -> Result<(), LedgerError> {
    if !state
        .get_storage(&contract, &asset_present_slot(asset))
        .is_zero()
    {
        return Ok(());
    }
    let count = state.get_storage(&contract, &asset_count_slot()).low_u64();
    if count >= MAX_LIST {
        return Err(LedgerError::LimitReached);
    }
    state.set_storage(contract, asset_present_slot(asset), U256::ONE);
    state.set_storage(contract, asset_index_slot(count), h256_to_u256(asset));
    state.set_storage(contract, asset_count_slot(), U256::from(count + 1));
    Ok(())
}

/// Mint `amount` of `asset` to `holder`.
///
/// # Errors
///
/// [`LedgerError::InvalidArgument`] for zero values/addresses,
/// [`LedgerError::Overflow`] on checked math overflow, or
/// [`LedgerError::LimitReached`] when the asset list is full.
pub fn mint(
    state: &StateDB,
    contract: Address,
    asset: H256,
    holder: Address,
    amount: U256,
) -> Result<(), LedgerError> {
    if contract.is_zero() || asset.is_zero() || holder.is_zero() || amount.is_zero() {
        return Err(LedgerError::InvalidArgument);
    }
    let new_supply = supply(state, contract, asset)
        .checked_add(amount)
        .ok_or(LedgerError::Overflow)?;
    let new_balance = balance(state, contract, asset, holder)
        .checked_add(amount)
        .ok_or(LedgerError::Overflow)?;
    ensure_asset(state, contract, asset)?;
    state.set_storage(contract, supply_slot(asset), new_supply);
    state.set_storage(contract, balance_slot(asset, holder), new_balance);
    Ok(())
}

/// Burn `amount` of `asset` from `holder`.
///
/// # Errors
///
/// [`LedgerError::InvalidArgument`] for zero values/addresses,
/// [`LedgerError::InsufficientBalance`], or [`LedgerError::InsufficientSupply`].
pub fn burn(
    state: &StateDB,
    contract: Address,
    asset: H256,
    holder: Address,
    amount: U256,
) -> Result<(), LedgerError> {
    if contract.is_zero() || asset.is_zero() || holder.is_zero() || amount.is_zero() {
        return Err(LedgerError::InvalidArgument);
    }
    let current_balance = balance(state, contract, asset, holder);
    if current_balance < amount {
        return Err(LedgerError::InsufficientBalance);
    }
    let current_supply = supply(state, contract, asset);
    if current_supply < amount {
        return Err(LedgerError::InsufficientSupply);
    }
    let remaining_balance = current_balance
        .checked_sub(amount)
        .ok_or(LedgerError::InsufficientBalance)?;
    let remaining_supply = current_supply
        .checked_sub(amount)
        .ok_or(LedgerError::InsufficientSupply)?;
    state.set_storage(contract, balance_slot(asset, holder), remaining_balance);
    state.set_storage(contract, supply_slot(asset), remaining_supply);
    Ok(())
}

/// Transfer `amount` of `asset` from `from` to `to`.
///
/// # Errors
///
/// [`LedgerError::InvalidArgument`] for zero values/addresses,
/// [`LedgerError::InsufficientBalance`], or [`LedgerError::Overflow`].
pub fn transfer(
    state: &StateDB,
    contract: Address,
    asset: H256,
    from: Address,
    to: Address,
    amount: U256,
) -> Result<(), LedgerError> {
    if contract.is_zero() || asset.is_zero() || from.is_zero() || to.is_zero() || amount.is_zero() {
        return Err(LedgerError::InvalidArgument);
    }
    let from_balance = balance(state, contract, asset, from);
    if from_balance < amount {
        return Err(LedgerError::InsufficientBalance);
    }
    if from == to {
        return Ok(());
    }
    let to_balance = balance(state, contract, asset, to)
        .checked_add(amount)
        .ok_or(LedgerError::Overflow)?;
    let from_remaining = from_balance
        .checked_sub(amount)
        .ok_or(LedgerError::InsufficientBalance)?;
    state.set_storage(contract, balance_slot(asset, from), from_remaining);
    state.set_storage(contract, balance_slot(asset, to), to_balance);
    Ok(())
}

/// List all asset supplies for a contract in insertion order.
#[must_use]
pub fn list_assets(state: &StateDB, contract: Address) -> Vec<LedgerAsset> {
    let count = state
        .get_storage(&contract, &asset_count_slot())
        .low_u64()
        .min(MAX_LIST);
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        let asset = u256_to_h256(state.get_storage(&contract, &asset_index_slot(i)));
        if state
            .get_storage(&contract, &asset_present_slot(asset))
            .is_zero()
        {
            continue;
        }
        out.push(LedgerAsset {
            asset,
            supply: supply(state, contract, asset),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contract() -> Address {
        Address::from_bytes([1u8; 20])
    }
    fn asset() -> H256 {
        H256::from_bytes([2u8; 32])
    }
    fn alice() -> Address {
        Address::from_bytes([3u8; 20])
    }
    fn bob() -> Address {
        Address::from_bytes([4u8; 20])
    }

    #[test]
    fn entries_set_get_and_list() {
        let state = StateDB::new();
        let c = contract();
        let k1 = H256::from_bytes([9u8; 32]);
        let k2 = H256::from_bytes([8u8; 32]);
        assert_eq!(entry_get(&state, c, k1), None);
        entry_set(&state, c, k1, U256::from(10u64)).unwrap();
        entry_set(&state, c, k1, U256::from(11u64)).unwrap();
        entry_set(&state, c, k2, U256::ZERO).unwrap();
        assert_eq!(entry_get(&state, c, k1), Some(U256::from(11u64)));
        assert_eq!(entry_get(&state, c, k2), Some(U256::ZERO));
        let entries = list_entries(&state, c);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, k1);
        assert_eq!(entries[1].key, k2);
    }

    #[test]
    fn mint_transfer_burn_and_list() {
        let state = StateDB::new();
        let c = contract();
        mint(&state, c, asset(), alice(), U256::from(100u64)).unwrap();
        assert_eq!(balance(&state, c, asset(), alice()), U256::from(100u64));
        assert_eq!(supply(&state, c, asset()), U256::from(100u64));
        transfer(&state, c, asset(), alice(), bob(), U256::from(30u64)).unwrap();
        assert_eq!(balance(&state, c, asset(), alice()), U256::from(70u64));
        assert_eq!(balance(&state, c, asset(), bob()), U256::from(30u64));
        burn(&state, c, asset(), alice(), U256::from(20u64)).unwrap();
        assert_eq!(supply(&state, c, asset()), U256::from(80u64));
        let assets = list_assets(&state, c);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].asset, asset());
        assert_eq!(assets[0].supply, U256::from(80u64));
    }

    #[test]
    fn errors_do_not_write_state() {
        let state = StateDB::new();
        let c = contract();
        assert_eq!(
            mint(&state, c, asset(), alice(), U256::ZERO),
            Err(LedgerError::InvalidArgument)
        );
        assert_eq!(
            transfer(&state, c, asset(), alice(), bob(), U256::ONE),
            Err(LedgerError::InsufficientBalance)
        );
        mint(&state, c, asset(), alice(), U256::from(5u64)).unwrap();
        assert_eq!(
            burn(&state, c, asset(), alice(), U256::from(6u64)),
            Err(LedgerError::InsufficientBalance)
        );
        assert_eq!(balance(&state, c, asset(), alice()), U256::from(5u64));
        assert_eq!(supply(&state, c, asset()), U256::from(5u64));
    }

    #[test]
    fn self_transfer_is_noop() {
        let state = StateDB::new();
        let c = contract();
        mint(&state, c, asset(), alice(), U256::from(5u64)).unwrap();
        transfer(&state, c, asset(), alice(), alice(), U256::from(2u64)).unwrap();
        assert_eq!(balance(&state, c, asset(), alice()), U256::from(5u64));
    }
}
