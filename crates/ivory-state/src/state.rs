//! In-memory state database.

use std::collections::HashMap;
use std::sync::Arc;

use ivory_core::Account;
use ivory_primitives::{Address, Bytes, H256, U256, keccak256};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::trie::{TrieProof, patricia_nodes, patricia_root, prove};

/// Serializable account / storage / code maps (persist + archive reload).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct StateSnapshot {
    /// Non-empty accounts.
    pub accounts: Vec<(Address, Account)>,
    /// Non-zero storage slots.
    pub storage: Vec<(Address, H256, U256)>,
    /// Contract bytecode.
    pub code: Vec<(Address, Bytes)>,
}

#[derive(Clone, Debug, Default)]
struct StateInner {
    accounts: HashMap<Address, Account>,
    storage: HashMap<Address, HashMap<H256, U256>>,
    code: HashMap<Address, Bytes>,
}

#[derive(Clone, Debug)]
enum Undo {
    Account(Address, Option<Account>),
    Storage(Address, H256, Option<U256>),
    Code(Address, Option<Bytes>),
}

#[derive(Default)]
struct Journal {
    active: bool,
    entries: Vec<Undo>,
}

/// In-memory account and storage maps.
///
/// [`Clone`] shares the same underlying state (cheap `Arc` handle) so the
/// executor and RPC can observe one live state. Use [`StateDB::fork`] for an
/// isolated snapshot.
#[derive(Clone)]
pub struct StateDB {
    inner: Arc<RwLock<StateInner>>,
    journal: Arc<Mutex<Journal>>,
}

impl Default for StateDB {
    fn default() -> Self {
        Self::new()
    }
}

impl StateDB {
    /// Create an empty in-memory state.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(StateInner::default())),
            journal: Arc::new(Mutex::new(Journal::default())),
        }
    }

    /// Isolated deep copy (new maps). Mutations do not affect `self`.
    #[must_use]
    pub fn fork(&self) -> Self {
        Self {
            inner: Arc::new(RwLock::new(self.inner.read().clone())),
            journal: Arc::new(Mutex::new(Journal::default())),
        }
    }

    /// Overwrite this handle’s maps with a copy of `snapshot`.
    ///
    /// RPC and the executor that share `self` see the new contents.
    pub fn reset_from(&self, snapshot: &Self) {
        let copy = snapshot.inner.read().clone();
        *self.inner.write() = copy;
    }

    /// Start recording undo entries for one transaction.
    pub fn begin_transaction(&self) {
        let mut journal = self.journal.lock();
        journal.entries.clear();
        journal.active = true;
    }

    /// Keep mutations made since [`Self::begin_transaction`].
    pub fn commit_transaction(&self) {
        let mut journal = self.journal.lock();
        journal.entries.clear();
        journal.active = false;
    }

    /// Undo mutations made since [`Self::begin_transaction`].
    pub fn rollback_transaction(&self) {
        let entries = {
            let mut journal = self.journal.lock();
            journal.active = false;
            std::mem::take(&mut journal.entries)
        };
        if entries.is_empty() {
            return;
        }
        let mut inner = self.inner.write();
        for entry in entries.into_iter().rev() {
            match entry {
                Undo::Account(addr, old) => match old {
                    Some(account) => {
                        inner.accounts.insert(addr, account);
                    }
                    None => {
                        inner.accounts.remove(&addr);
                    }
                },
                Undo::Storage(addr, slot, old) => {
                    if let Some(value) = old {
                        inner.storage.entry(addr).or_default().insert(slot, value);
                    } else if let Some(slots) = inner.storage.get_mut(&addr) {
                        slots.remove(&slot);
                        if slots.is_empty() {
                            inner.storage.remove(&addr);
                        }
                    }
                }
                Undo::Code(addr, old) => match old {
                    Some(code) => {
                        inner.code.insert(addr, code);
                    }
                    None => {
                        inner.code.remove(&addr);
                    }
                },
            }
        }
    }

    fn record(&self, undo: Undo) {
        let mut journal = self.journal.lock();
        if journal.active {
            journal.entries.push(undo);
        }
    }

    /// Look up an account.
    #[must_use]
    pub fn get_account(&self, addr: &Address) -> Option<Account> {
        self.inner.read().accounts.get(addr).cloned()
    }

    /// Insert or replace an account (storage root is refreshed from slots).
    pub fn set_account(&self, addr: Address, mut account: Account) {
        let mut inner = self.inner.write();
        let old = inner.accounts.get(&addr).cloned();
        account.storage_root = storage_root(inner.storage.get(&addr));
        inner.accounts.insert(addr, account);
        drop(inner);
        self.record(Undo::Account(addr, old));
    }

    /// Read a storage slot. Missing slots are [`U256::ZERO`].
    #[must_use]
    pub fn get_storage(&self, addr: &Address, slot: &H256) -> U256 {
        self.inner
            .read()
            .storage
            .get(addr)
            .and_then(|slots| slots.get(slot))
            .copied()
            .unwrap_or(U256::ZERO)
    }

    /// Write a storage slot. Zero deletes the slot and refreshes `storage_root`.
    pub fn set_storage(&self, addr: Address, slot: H256, value: U256) {
        let mut inner = self.inner.write();
        let old_account = inner.accounts.get(&addr).cloned();
        let old_value = inner
            .storage
            .get(&addr)
            .and_then(|slots| slots.get(&slot))
            .copied();
        if value.is_zero() {
            if let Some(slots) = inner.storage.get_mut(&addr) {
                slots.remove(&slot);
                if slots.is_empty() {
                    inner.storage.remove(&addr);
                }
            }
        } else {
            inner.storage.entry(addr).or_default().insert(slot, value);
        }
        let root = storage_root(inner.storage.get(&addr));
        if let Some(acc) = inner.accounts.get_mut(&addr) {
            acc.storage_root = root;
        } else if root != H256::ZERO {
            let mut acc = Account::new();
            acc.storage_root = root;
            inner.accounts.insert(addr, acc);
        }
        drop(inner);
        self.record(Undo::Account(addr, old_account));
        self.record(Undo::Storage(addr, slot, old_value));
    }

    /// Contract bytecode for `addr` (empty if none).
    #[must_use]
    pub fn get_code(&self, addr: &Address) -> Vec<u8> {
        self.inner
            .read()
            .code
            .get(addr)
            .map(|b| b.as_slice().to_vec())
            .unwrap_or_default()
    }

    /// Store contract bytecode and update the account code hash.
    pub fn set_code(&self, addr: Address, code: Bytes) {
        let hash = keccak256(code.as_slice());
        let mut inner = self.inner.write();
        let old_account = inner.accounts.get(&addr).cloned();
        let old_code = inner.code.get(&addr).cloned();
        inner.code.insert(addr, code);
        if let Some(acc) = inner.accounts.get_mut(&addr) {
            acc.code_hash = hash;
        } else {
            let mut acc = Account::new();
            acc.code_hash = hash;
            inner.accounts.insert(addr, acc);
        }
        drop(inner);
        self.record(Undo::Account(addr, old_account));
        self.record(Undo::Code(addr, old_code));
    }

    /// Account-trie root.
    ///
    /// Empty state is [`crate::empty_root`], not a hardcoded `0x0` placeholder.
    #[must_use]
    pub fn root_hash(&self) -> H256 {
        let inner = self.inner.read();
        let mut pairs = Vec::new();
        for (addr, acc) in inner.accounts.iter() {
            if acc.is_empty() {
                continue;
            }
            let value = bincode::serialize(acc).expect("account bincode");
            pairs.push((addr.as_bytes().to_vec(), value));
        }
        patricia_root(&pairs)
    }

    /// Encoded Patricia nodes for the current account trie (for persist).
    #[must_use]
    pub fn trie_nodes(&self) -> Vec<(H256, Vec<u8>)> {
        patricia_nodes(&self.account_pairs()).1
    }

    /// Patricia proof for `addr` in the account trie.
    #[must_use]
    pub fn account_proof(&self, addr: &Address) -> TrieProof {
        prove(&self.account_pairs(), addr.as_bytes())
    }

    /// Patricia proof for `slot` in `addr`'s storage trie.
    #[must_use]
    pub fn storage_proof(&self, addr: &Address, slot: &H256) -> TrieProof {
        prove(&self.storage_pairs(*addr), slot.as_bytes())
    }

    /// Copy maps into a persistable snapshot.
    #[must_use]
    pub fn to_snapshot(&self) -> StateSnapshot {
        let inner = self.inner.read();
        let accounts = inner
            .accounts
            .iter()
            .map(|(a, acc)| (*a, acc.clone()))
            .collect();
        let mut storage = Vec::new();
        for (addr, slots) in &inner.storage {
            for (slot, value) in slots {
                if !value.is_zero() {
                    storage.push((*addr, *slot, *value));
                }
            }
        }
        let code = inner.code.iter().map(|(a, c)| (*a, c.clone())).collect();
        StateSnapshot {
            accounts,
            storage,
            code,
        }
    }

    /// Rebuild isolated state from [`StateSnapshot`].
    #[must_use]
    pub fn from_snapshot(snap: StateSnapshot) -> Self {
        let mut inner = StateInner::default();
        for (addr, account) in snap.accounts {
            inner.accounts.insert(addr, account);
        }
        for (addr, slot, value) in snap.storage {
            if !value.is_zero() {
                inner.storage.entry(addr).or_default().insert(slot, value);
            }
        }
        for (addr, code) in snap.code {
            inner.code.insert(addr, code);
        }
        Self {
            inner: Arc::new(RwLock::new(inner)),
            journal: Arc::new(Mutex::new(Journal::default())),
        }
    }

    fn account_pairs(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let inner = self.inner.read();
        let mut pairs = Vec::new();
        for (addr, acc) in inner.accounts.iter() {
            if acc.is_empty() {
                continue;
            }
            let value = bincode::serialize(acc).expect("account bincode");
            pairs.push((addr.as_bytes().to_vec(), value));
        }
        pairs
    }

    fn storage_pairs(&self, addr: Address) -> Vec<(Vec<u8>, Vec<u8>)> {
        let inner = self.inner.read();
        let Some(slots) = inner.storage.get(&addr) else {
            return Vec::new();
        };
        slots
            .iter()
            .filter(|(_, val)| !val.is_zero())
            .map(|(slot, val)| (slot.to_bytes().to_vec(), val.to_be_bytes().to_vec()))
            .collect()
    }
}

fn storage_root(slots: Option<&HashMap<H256, U256>>) -> H256 {
    let Some(slots) = slots else {
        return H256::ZERO;
    };
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = slots
        .iter()
        .filter(|(_, val)| !val.is_zero())
        .map(|(slot, val)| (slot.to_bytes().to_vec(), val.to_be_bytes().to_vec()))
        .collect();
    if pairs.is_empty() {
        return H256::ZERO;
    }
    patricia_root(&pairs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(byte: u8) -> Address {
        Address::from_bytes([byte; 20])
    }

    fn slot(byte: u8) -> H256 {
        H256::from_bytes([byte; 32])
    }

    #[test]
    fn missing_account_is_none() {
        let db = StateDB::new();
        assert!(db.get_account(&addr(1)).is_none());
    }

    #[test]
    fn set_and_get_account_roundtrip() {
        let db = StateDB::new();
        let mut account = Account::new();
        account.nonce = 3;
        account.balance = U256::from(42u64);
        db.set_account(addr(1), account.clone());
        assert_eq!(db.get_account(&addr(1)), Some(account));
    }

    #[test]
    fn accounts_are_isolated_by_address() {
        let db = StateDB::new();
        let mut a = Account::new();
        a.nonce = 1;
        let mut b = Account::new();
        b.nonce = 2;
        db.set_account(addr(1), a.clone());
        db.set_account(addr(2), b.clone());
        assert_eq!(db.get_account(&addr(1)), Some(a));
        assert_eq!(db.get_account(&addr(2)), Some(b));
    }

    #[test]
    fn missing_storage_is_zero() {
        let db = StateDB::new();
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::ZERO);
    }

    #[test]
    fn set_and_get_storage_roundtrip() {
        let db = StateDB::new();
        db.set_storage(addr(1), slot(1), U256::from(99u64));
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::from(99u64));
    }

    #[test]
    fn storage_overwrite() {
        let db = StateDB::new();
        db.set_storage(addr(1), slot(1), U256::from(1u64));
        db.set_storage(addr(1), slot(1), U256::from(2u64));
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::from(2u64));
    }

    #[test]
    fn storage_slots_are_isolated() {
        let db = StateDB::new();
        db.set_storage(addr(1), slot(1), U256::from(10u64));
        db.set_storage(addr(1), slot(2), U256::from(20u64));
        db.set_storage(addr(2), slot(1), U256::from(30u64));
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::from(10u64));
        assert_eq!(db.get_storage(&addr(1), &slot(2)), U256::from(20u64));
        assert_eq!(db.get_storage(&addr(2), &slot(1)), U256::from(30u64));
    }

    #[test]
    fn empty_root_is_empty_trie_not_placeholder() {
        let db = StateDB::new();
        assert_eq!(db.root_hash(), crate::empty_root());
        assert_ne!(db.root_hash(), H256::ZERO);
    }

    #[test]
    fn root_changes_on_account_and_storage() {
        let db = StateDB::new();
        let empty = db.root_hash();
        let mut acc = Account::new();
        acc.balance = U256::from(1u64);
        db.set_account(addr(1), acc);
        let with_acc = db.root_hash();
        assert_ne!(with_acc, empty);
        db.set_storage(addr(1), slot(1), U256::from(7u64));
        assert_ne!(db.root_hash(), with_acc);
        let acc = db.get_account(&addr(1)).unwrap();
        assert_ne!(acc.storage_root, H256::ZERO);
    }

    #[test]
    fn fork_is_isolated() {
        let db = StateDB::new();
        let mut acc = Account::new();
        acc.nonce = 1;
        db.set_account(addr(1), acc);
        let snap = db.fork();
        let mut acc2 = Account::new();
        acc2.nonce = 9;
        db.set_account(addr(1), acc2);
        assert_eq!(snap.get_account(&addr(1)).unwrap().nonce, 1);
        assert_eq!(db.get_account(&addr(1)).unwrap().nonce, 9);
    }

    #[test]
    fn reset_from_overwrites_live_handle() {
        let live = StateDB::new();
        let snap = StateDB::new();
        let mut acc = Account::new();
        acc.balance = U256::from(5u64);
        snap.set_account(addr(1), acc);
        live.reset_from(&snap);
        assert_eq!(
            live.get_account(&addr(1)).unwrap().balance,
            U256::from(5u64)
        );
        let mut other = Account::new();
        other.balance = U256::from(1u64);
        snap.set_account(addr(1), other);
        assert_eq!(
            live.get_account(&addr(1)).unwrap().balance,
            U256::from(5u64)
        );
    }

    #[test]
    fn clone_shares_underlying_maps() {
        let db = StateDB::new();
        let clone = db.clone();
        let mut account = Account::new();
        account.nonce = 9;
        clone.set_account(addr(1), account.clone());
        assert_eq!(db.get_account(&addr(1)), Some(account));
    }

    #[test]
    fn concurrent_reads_and_writes() {
        let db = StateDB::new();
        let writer = db.clone();
        let handle = std::thread::spawn(move || {
            let mut account = Account::new();
            account.balance = U256::from(5u64);
            writer.set_account(addr(1), account);
            writer.set_storage(addr(1), slot(1), U256::from(7u64));
        });
        db.set_storage(addr(2), slot(2), U256::from(8u64));
        handle.join().unwrap();
        assert_eq!(
            db.get_account(&addr(1)).map(|a| a.balance),
            Some(U256::from(5u64))
        );
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::from(7u64));
        assert_eq!(db.get_storage(&addr(2), &slot(2)), U256::from(8u64));
    }

    #[test]
    fn account_proof_verifies() {
        let db = StateDB::new();
        let mut acc = Account::new();
        acc.balance = U256::from(9u64);
        db.set_account(addr(1), acc.clone());
        let proof = db.account_proof(&addr(1));
        assert_eq!(proof.root, db.root_hash());
        let value = crate::verify(proof.root, addr(1).as_bytes(), &proof.nodes)
            .unwrap()
            .unwrap();
        let decoded: Account = bincode::deserialize(&value).unwrap();
        assert_eq!(decoded.balance, acc.balance);
        let missing = db.account_proof(&addr(9));
        assert!(missing.value.is_none());
        assert!(
            crate::verify(missing.root, addr(9).as_bytes(), &missing.nodes)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn snapshot_roundtrip() {
        let db = StateDB::new();
        let mut acc = Account::new();
        acc.nonce = 4;
        db.set_account(addr(1), acc);
        db.set_storage(addr(1), slot(1), U256::from(3u64));
        db.set_code(addr(1), Bytes::from_vec(vec![1, 2]));
        let restored = StateDB::from_snapshot(db.to_snapshot());
        assert_eq!(restored.get_account(&addr(1)).unwrap().nonce, 4);
        assert_eq!(restored.get_storage(&addr(1), &slot(1)), U256::from(3u64));
        assert_eq!(restored.get_code(&addr(1)), vec![1, 2]);
    }

    #[test]
    fn rollback_restores_account_storage_and_code() {
        let db = StateDB::new();
        let mut acc = Account::new();
        acc.nonce = 1;
        acc.balance = U256::from(100u64);
        db.set_account(addr(1), acc.clone());
        db.set_storage(addr(1), slot(1), U256::from(7u64));
        db.set_code(addr(1), Bytes::from_vec(vec![1]));
        let root = db.root_hash();

        db.begin_transaction();
        acc.nonce = 2;
        acc.balance = U256::from(50u64);
        db.set_account(addr(1), acc);
        db.set_storage(addr(1), slot(1), U256::from(9u64));
        db.set_storage(addr(1), slot(2), U256::from(10u64));
        db.set_code(addr(1), Bytes::from_vec(vec![2, 3]));
        db.rollback_transaction();

        assert_eq!(db.get_account(&addr(1)).unwrap().nonce, 1);
        assert_eq!(
            db.get_account(&addr(1)).unwrap().balance,
            U256::from(100u64)
        );
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::from(7u64));
        assert_eq!(db.get_storage(&addr(1), &slot(2)), U256::ZERO);
        assert_eq!(db.get_code(&addr(1)), vec![1]);
        assert_eq!(db.root_hash(), root);
    }

    #[test]
    fn commit_keeps_changes_and_set_code_updates_hash() {
        let db = StateDB::new();
        db.begin_transaction();
        db.set_storage(addr(1), slot(1), U256::from(7u64));
        db.set_code(addr(1), Bytes::from_vec(vec![1, 2]));
        db.commit_transaction();
        assert_eq!(db.get_account(&addr(1)).unwrap().nonce, 0);
        assert_ne!(db.get_account(&addr(1)).unwrap().code_hash, H256::ZERO);
        assert_eq!(
            db.get_account(&addr(1)).unwrap().code_hash,
            keccak256(&[1, 2])
        );
        assert_eq!(db.get_storage(&addr(1), &slot(1)), U256::from(7u64));
    }
}
