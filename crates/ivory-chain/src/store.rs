//! In-memory block index and canonical head.

use std::collections::HashMap;

use ivory_consensus::{ConsensusEngine, PoAConsensus};
use ivory_core::{Block, BlockHeader, Transaction};
use ivory_primitives::{Address, H256};
use ivory_state::StateDB;
use parking_lot::RwLock;

use crate::error::ChainError;

/// Where a transaction was included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TxLocation {
    /// Containing block hash.
    pub block_hash: H256,
    /// Block number.
    pub block_number: u64,
    /// Index in `block.transactions`.
    pub index: usize,
}

/// Contract deployment indexed from canonical receipts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContractDeployment {
    /// Created contract address.
    pub address: Address,
    /// Containing block hash.
    pub block_hash: H256,
    /// Block number.
    pub block_number: u64,
    /// Deployment transaction hash.
    pub tx_hash: H256,
}

/// Result of inserting a block into [`BlockStore`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InsertOutcome {
    /// Hash of the inserted block.
    pub hash: H256,
    /// Canonical head before this insert.
    pub old_head: Option<H256>,
    /// Canonical head after this insert.
    pub new_head: H256,
    /// Common ancestor of `old_head` and `new_head` (the new block if first).
    pub ancestor: H256,
    /// Whether the canonical head moved.
    pub head_changed: bool,
}

/// Indexed blocks plus optional per-block state snapshots.
pub struct BlockStore {
    by_hash: RwLock<HashMap<H256, Block>>,
    /// Canonical hash at each height (longest-chain view).
    by_number: RwLock<HashMap<u64, H256>>,
    head: RwLock<Option<H256>>,
    snapshots: RwLock<HashMap<H256, StateDB>>,
    tx_index: RwLock<HashMap<H256, TxLocation>>,
    deployments: RwLock<Vec<ContractDeployment>>,
    consensus: PoAConsensus,
}

impl BlockStore {
    /// Empty store that validates headers with `consensus`.
    #[must_use]
    pub fn new(consensus: PoAConsensus) -> Self {
        Self {
            by_hash: RwLock::new(HashMap::new()),
            by_number: RwLock::new(HashMap::new()),
            head: RwLock::new(None),
            snapshots: RwLock::new(HashMap::new()),
            tx_index: RwLock::new(HashMap::new()),
            deployments: RwLock::new(Vec::new()),
            consensus,
        }
    }

    /// Hash of the canonical tip.
    #[must_use]
    pub fn head(&self) -> Option<H256> {
        *self.head.read()
    }

    /// Canonical tip block.
    #[must_use]
    pub fn head_block(&self) -> Option<Block> {
        let hash = self.head()?;
        self.get_block(&hash)
    }

    /// Look up a block by hash.
    #[must_use]
    pub fn get_block(&self, hash: &H256) -> Option<Block> {
        self.by_hash.read().get(hash).cloned()
    }

    /// Canonical block at `number`.
    #[must_use]
    pub fn get_block_by_number(&self, number: u64) -> Option<Block> {
        let hash = self.by_number.read().get(&number).copied()?;
        self.get_block(&hash)
    }

    /// Look up an included transaction by hash.
    #[must_use]
    pub fn get_transaction(&self, hash: &H256) -> Option<(Transaction, TxLocation)> {
        let loc = *self.tx_index.read().get(hash)?;
        let block = self.get_block(&loc.block_hash)?;
        let tx = block.transactions.get(loc.index)?.clone();
        Some((tx, loc))
    }

    /// Isolated snapshot recorded after `hash` was applied.
    #[must_use]
    pub fn state_at(&self, hash: &H256) -> Option<StateDB> {
        self.snapshots.read().get(hash).map(StateDB::fork)
    }

    /// Read-only shared view of the snapshot recorded after `hash` was applied.
    ///
    /// Callers must fork before mutating.
    #[must_use]
    pub fn state_view_at(&self, hash: &H256) -> Option<StateDB> {
        self.snapshots.read().get(hash).cloned()
    }

    /// Canonical contract deployments in block/transaction order.
    #[must_use]
    pub fn contract_deployments(&self) -> Vec<ContractDeployment> {
        self.deployments.read().clone()
    }

    /// Store a deep copy of `state` keyed by block hash.
    pub fn record_state(&self, hash: H256, state: StateDB) {
        self.snapshots.write().insert(hash, state.fork());
    }

    /// Drop transaction/receipt bodies below `keep_from` unless `archive`.
    pub fn drop_bodies_below(&self, keep_from: u64, archive: bool) {
        if archive {
            return;
        }
        let mut by_hash = self.by_hash.write();
        for block in by_hash.values_mut() {
            if block.header.number < keep_from {
                block.transactions.clear();
                block.receipts.clear();
            }
        }
        drop(by_hash);
        self.tx_index
            .write()
            .retain(|_, loc| loc.block_number >= keep_from);
    }

    /// Drop snapshots that are not on the canonical path.
    pub fn prune_snapshots(&self) {
        let Some(head) = self.head() else {
            return;
        };
        let keep: std::collections::HashSet<H256> = self.chain_from(head).into_iter().collect();
        self.snapshots.write().retain(|h, _| keep.contains(h));
    }

    /// Canonical snapshots only, then drop bodies/snapshots older than `keep` heights.
    pub fn prune_snapshots_keep(&self, keep: u64) {
        self.prune_snapshots();
        let Some(head) = self.head_block() else {
            return;
        };
        let cutoff = head.header.number.saturating_sub(keep.saturating_sub(1));
        self.drop_bodies_below(cutoff, false);
        let keep_hashes: std::collections::HashSet<H256> = self
            .chain_from(head.hash())
            .into_iter()
            .filter(|h| self.get_block(h).is_some_and(|b| b.header.number >= cutoff))
            .collect();
        self.snapshots
            .write()
            .retain(|h, _| keep_hashes.contains(h));
    }

    /// Genesis-to-tip hashes for `tip` (parent walk).
    #[must_use]
    pub fn chain_from(&self, tip: H256) -> Vec<H256> {
        let mut path = Vec::new();
        let mut cur = Some(tip);
        let by_hash = self.by_hash.read();
        while let Some(h) = cur {
            let Some(block) = by_hash.get(&h) else {
                break;
            };
            path.push(h);
            if block.header.number == 0 {
                break;
            }
            cur = Some(block.header.parent_hash);
        }
        path.reverse();
        path
    }

    /// Deepest block that is an ancestor of both tips.
    #[must_use]
    pub fn common_ancestor(&self, a: H256, b: H256) -> Option<H256> {
        let sa: std::collections::HashSet<H256> = self.chain_from(a).into_iter().collect();
        self.chain_from(b)
            .into_iter()
            .rev()
            .find(|h| sa.contains(h))
    }

    /// Insert genesis (`number == 0`, `parent_hash == ZERO`).
    ///
    /// # Errors
    ///
    /// [`ChainError::InvalidGenesis`], consensus, or duplicate hash.
    pub fn insert_genesis(&self, block: Block) -> Result<InsertOutcome, ChainError> {
        if block.header.number != 0 || block.header.parent_hash != H256::ZERO {
            return Err(ChainError::InvalidGenesis);
        }
        self.consensus.validate_header(&block.header, None)?;
        block.validate()?;
        self.insert_validated(block)
    }

    /// Validate a candidate block against chain context without inserting it.
    ///
    /// # Errors
    ///
    /// Same parent/number/consensus/body checks as [`Self::insert_block`].
    pub fn validate_block(&self, block: &Block) -> Result<(), ChainError> {
        if block.header.number == 0 {
            if block.header.parent_hash != H256::ZERO {
                return Err(ChainError::InvalidGenesis);
            }
            self.consensus.validate_header(&block.header, None)?;
            block.validate()?;
            return Ok(());
        }
        let parent = self
            .get_block(&block.header.parent_hash)
            .ok_or(ChainError::UnknownParent)?;
        let expected = parent.header.number.saturating_add(1);
        if block.header.number != expected {
            return Err(ChainError::InvalidBlockNumber {
                expected,
                got: block.header.number,
            });
        }
        self.consensus
            .validate_header(&block.header, Some(&parent.header))?;
        block.validate()?;
        Ok(())
    }

    /// Validate an orphan candidate without parent context.
    ///
    /// # Errors
    ///
    /// Consensus, body-root, or transaction-signature failures.
    pub fn validate_orphan(&self, block: &Block) -> Result<(), ChainError> {
        if block.header.number == 0 {
            return Err(ChainError::InvalidGenesis);
        }
        self.consensus.validate_header(&block.header, None)?;
        block.validate()?;
        for tx in &block.transactions {
            ivory_crypto::recover_sender(tx)
                .map_err(|_| ChainError::InvalidTransactionSignature(tx.hash()))?;
        }
        Ok(())
    }

    /// Insert a descendant of a known parent.
    ///
    /// Updates the canonical head when this block’s height is greater than the
    /// current head, or equal height with a lexicographically smaller hash.
    ///
    /// # Errors
    ///
    /// Unknown parent, wrong number, duplicate, consensus, or [`ivory_core::Block::validate`].
    pub fn insert_block(&self, block: Block) -> Result<InsertOutcome, ChainError> {
        if block.header.number == 0 {
            return self.insert_genesis(block);
        }
        self.validate_block(&block)?;
        self.insert_validated(block)
    }

    /// Index a header without transaction/receipt bodies (light / pruned disk).
    ///
    /// # Errors
    ///
    /// Same parent/number/consensus checks as [`Self::insert_block`], but list
    /// roots are not compared to an empty body.
    pub fn insert_header(&self, header: BlockHeader) -> Result<InsertOutcome, ChainError> {
        if header.number == 0 {
            return Err(ChainError::InvalidGenesis);
        }
        let parent = self
            .get_block(&header.parent_hash)
            .ok_or(ChainError::UnknownParent)?;
        let expected = parent.header.number.saturating_add(1);
        if header.number != expected {
            return Err(ChainError::InvalidBlockNumber {
                expected,
                got: header.number,
            });
        }
        self.consensus
            .validate_header(&header, Some(&parent.header))?;
        self.insert_validated(Block {
            header,
            transactions: Vec::new(),
            receipts: Vec::new(),
        })
    }

    fn insert_validated(&self, block: Block) -> Result<InsertOutcome, ChainError> {
        let hash = block.hash();
        if self.by_hash.read().contains_key(&hash) {
            return Err(ChainError::DuplicateBlock);
        }
        let number = block.header.number;
        let parent_hash = block.header.parent_hash;
        let old_head = *self.head.read();
        {
            let mut by_hash = self.by_hash.write();
            if by_hash.contains_key(&hash) {
                return Err(ChainError::DuplicateBlock);
            }
            by_hash.insert(hash, block);
        }
        let head_moved = match self.maybe_update_canonical(hash, number) {
            Some(new_head) => new_head,
            None => old_head.expect("head exists when canonical copy not taken"),
        };
        let new_head = self.head().expect("head after insert");
        let head_changed = old_head != Some(new_head) && head_moved == new_head;
        let ancestor = if head_changed {
            match old_head {
                None => hash,
                Some(old) if parent_hash == old => old,
                Some(old) => self.common_ancestor(old, new_head).unwrap_or(hash),
            }
        } else {
            old_head.unwrap_or(new_head)
        };
        if head_changed {
            self.apply_canonical_change(old_head, new_head, ancestor);
        }
        Ok(InsertOutcome {
            hash,
            old_head,
            new_head,
            ancestor,
            head_changed,
        })
    }

    fn apply_canonical_change(&self, old_head: Option<H256>, new_head: H256, ancestor: H256) {
        let Some(old_head) = old_head else {
            {
                let mut by_number = self.by_number.write();
                by_number.insert(0, new_head);
            }
            let mut tx_index = self.tx_index.write();
            self.index_block_txs(&mut tx_index, &new_head);
            drop(tx_index);
            let mut deployments = self.deployments.write();
            self.index_block_deployments(&mut deployments, &new_head);
            return;
        };
        let ancestor_number = self
            .get_block(&ancestor)
            .map(|b| b.header.number)
            .unwrap_or(0);
        let old_suffix = self.suffix_to_ancestor(old_head, ancestor, ancestor_number);
        let new_suffix = self.suffix_to_ancestor(new_head, ancestor, ancestor_number);
        let mut tx_index = self.tx_index.write();
        for (_, hash) in &old_suffix {
            if let Some(block) = self.get_block(hash) {
                for tx in &block.transactions {
                    tx_index.remove(&tx.hash());
                }
            }
        }
        for (_, hash) in &new_suffix {
            self.index_block_txs(&mut tx_index, hash);
        }
        drop(tx_index);
        {
            let mut deployments = self.deployments.write();
            let old_hashes: std::collections::HashSet<H256> =
                old_suffix.iter().map(|(_, h)| *h).collect();
            deployments.retain(|deployment| !old_hashes.contains(&deployment.block_hash));
            for (_, hash) in &new_suffix {
                self.index_block_deployments(&mut deployments, hash);
            }
        }
        let mut by_number = self.by_number.write();
        for (n, _) in &old_suffix {
            by_number.remove(n);
        }
        for (n, hash) in &new_suffix {
            by_number.insert(*n, *hash);
        }
    }

    fn suffix_to_ancestor(
        &self,
        tip: H256,
        ancestor: H256,
        ancestor_number: u64,
    ) -> Vec<(u64, H256)> {
        let mut suffix = Vec::new();
        let mut cursor = Some(tip);
        while let Some(hash) = cursor {
            if hash == ancestor {
                break;
            }
            let Some(block) = self.get_block(&hash) else {
                break;
            };
            if block.header.number < ancestor_number {
                break;
            }
            suffix.push((block.header.number, hash));
            cursor = Some(block.header.parent_hash);
        }
        suffix.reverse();
        suffix
    }

    fn index_block_txs(&self, tx_index: &mut HashMap<H256, TxLocation>, hash: &H256) {
        let Some(block) = self.get_block(hash) else {
            return;
        };
        let number = block.header.number;
        for (index, tx) in block.transactions.iter().enumerate() {
            tx_index.insert(
                tx.hash(),
                TxLocation {
                    block_hash: *hash,
                    block_number: number,
                    index,
                },
            );
        }
    }

    fn index_block_deployments(&self, deployments: &mut Vec<ContractDeployment>, hash: &H256) {
        let Some(block) = self.get_block(hash) else {
            return;
        };
        let block_number = block.header.number;
        for (tx, receipt) in block.transactions.iter().zip(block.receipts.iter()) {
            if tx.is_create() && receipt.status {
                deployments.push(ContractDeployment {
                    address: Address::create(&tx.from, tx.nonce),
                    block_hash: *hash,
                    block_number,
                    tx_hash: tx.hash(),
                });
            }
        }
    }

    fn maybe_update_canonical(&self, hash: H256, number: u64) -> Option<H256> {
        let mut head = self.head.write();
        let take = match *head {
            None => true,
            Some(head_hash) => {
                let head_num = {
                    let by_hash = self.by_hash.read();
                    by_hash
                        .get(&head_hash)
                        .map(|b| b.header.number)
                        .unwrap_or(0)
                };
                number > head_num || (number == head_num && hash < head_hash)
            }
        };
        if take {
            *head = Some(hash);
            Some(hash)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use ivory_consensus::{ConsensusEngine, PoAConsensus, encode_seals};
    use ivory_core::{Block, BlockHeader, empty_list_roots};
    use ivory_crypto::keypair_from_byte;
    use ivory_primitives::{Address, Bytes, H256, SecretKey, U256};

    use super::*;

    fn miner_sk() -> SecretKey {
        keypair_from_byte(1).0
    }

    fn miner() -> Address {
        keypair_from_byte(1).2
    }

    fn poa() -> PoAConsensus {
        PoAConsensus::from_secret(&miner_sk()).unwrap()
    }

    fn sealed_header(number: u64, parent: H256, ts: u64) -> BlockHeader {
        let (tx_root, rx_root) = empty_list_roots();
        let mut h = BlockHeader {
            number,
            parent_hash: parent,
            timestamp: ts,
            miner: miner(),
            gas_limit: 30_000_000,
            gas_used: 0,
            state_root: H256::ZERO,
            transactions_root: tx_root,
            receipts_root: rx_root,
            difficulty: U256::ZERO,
            extra_data: Bytes::new(),
        };
        poa().seal_header(&mut h, &miner(), &miner_sk()).unwrap();
        h
    }

    fn blk(number: u64, parent: H256, ts: u64) -> Block {
        Block {
            header: sealed_header(number, parent, ts),
            transactions: Vec::new(),
            receipts: Vec::new(),
        }
    }

    fn genesis() -> Block {
        blk(0, H256::ZERO, 1)
    }

    #[test]
    fn insert_genesis_sets_head() {
        let store = BlockStore::new(poa());
        let g = genesis();
        let hash = store.insert_genesis(g.clone()).unwrap().hash;
        assert_eq!(store.head(), Some(hash));
        assert_eq!(store.head_block().unwrap().hash(), hash);
        assert_eq!(store.get_block_by_number(0).unwrap().hash(), hash);
        assert_eq!(store.get_block(&hash).unwrap(), g);
    }

    #[test]
    fn genesis_wrong_number_rejected() {
        let store = BlockStore::new(poa());
        let mut g = genesis();
        g.header.number = 1;
        poa()
            .seal_header(&mut g.header, &miner(), &miner_sk())
            .unwrap();
        assert_eq!(store.insert_genesis(g), Err(ChainError::InvalidGenesis));
    }

    #[test]
    fn genesis_non_zero_parent_rejected() {
        let store = BlockStore::new(poa());
        let mut g = genesis();
        g.header.parent_hash = H256::from_bytes([9u8; 32]);
        poa()
            .seal_header(&mut g.header, &miner(), &miner_sk())
            .unwrap();
        assert_eq!(store.insert_genesis(g), Err(ChainError::InvalidGenesis));
    }

    #[test]
    fn linear_chain_three_blocks() {
        let store = BlockStore::new(poa());
        let g = genesis();
        let h0 = store.insert_genesis(g.clone()).unwrap().hash;
        let b1 = blk(1, h0, 2);
        let h1 = store.insert_block(b1).unwrap().hash;
        let b2 = blk(2, h1, 3);
        let h2 = store.insert_block(b2).unwrap().hash;
        assert_eq!(store.head(), Some(h2));
        assert_eq!(store.get_block_by_number(0).unwrap().hash(), h0);
        assert_eq!(store.get_block_by_number(1).unwrap().hash(), h1);
        assert_eq!(store.get_block_by_number(2).unwrap().hash(), h2);
    }

    #[test]
    fn duplicate_hash_rejected() {
        let store = BlockStore::new(poa());
        let g = genesis();
        store.insert_genesis(g.clone()).unwrap();
        assert_eq!(store.insert_genesis(g), Err(ChainError::DuplicateBlock));
    }

    #[test]
    fn unknown_parent_rejected() {
        let store = BlockStore::new(poa());
        store.insert_genesis(genesis()).unwrap();
        let orphan = blk(1, H256::from_bytes([3u8; 32]), 2);
        assert_eq!(store.insert_block(orphan), Err(ChainError::UnknownParent));
    }

    #[test]
    fn wrong_number_rejected() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        let bad = blk(2, h0, 2);
        assert_eq!(
            store.insert_block(bad),
            Err(ChainError::InvalidBlockNumber {
                expected: 1,
                got: 2
            })
        );
    }

    #[test]
    fn insert_block_zero_routes_to_genesis() {
        let store = BlockStore::new(poa());
        let hash = store.insert_block(genesis()).unwrap().hash;
        assert_eq!(store.head(), Some(hash));
    }

    #[test]
    fn fork_longer_branch_becomes_head() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        let a1 = blk(1, h0, 10);
        let ha1 = store.insert_block(a1).unwrap().hash;
        // Side branch from genesis with a different timestamp so hashes differ.
        let b1 = blk(1, h0, 11);
        let hb1 = store.insert_block(b1).unwrap().hash;
        assert_ne!(ha1, hb1);
        let b2 = blk(2, hb1, 12);
        let hb2 = store.insert_block(b2).unwrap().hash;
        assert_eq!(store.head(), Some(hb2));
        assert_eq!(store.get_block_by_number(1).unwrap().hash(), hb1);
        assert_eq!(store.get_block_by_number(2).unwrap().hash(), hb2);
    }

    #[test]
    fn equal_height_prefers_smaller_hash() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        let a = blk(1, h0, 10);
        let b = blk(1, h0, 11);
        let ha = a.hash();
        let hb = b.hash();
        let (first, second, smaller) = if ha < hb { (a, b, ha) } else { (b, a, hb) };
        store.insert_block(first).unwrap();
        store.insert_block(second).unwrap();
        assert_eq!(store.head(), Some(smaller));
        assert_eq!(store.get_block_by_number(1).unwrap().hash(), smaller);
    }

    #[test]
    fn missing_get_is_none() {
        let store = BlockStore::new(poa());
        assert!(store.get_block(&H256::ZERO).is_none());
        assert!(store.get_block_by_number(0).is_none());
        assert!(store.head().is_none());
        assert!(store.state_at(&H256::ZERO).is_none());
    }

    #[test]
    fn record_state_snapshot() {
        let store = BlockStore::new(poa());
        let hash = store.insert_genesis(genesis()).unwrap().hash;
        let db = StateDB::new();
        store.record_state(hash, db);
        assert!(store.state_at(&hash).is_some());
    }

    #[test]
    fn insert_reports_reorg_ancestor() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        let a1 = store.insert_block(blk(1, h0, 10)).unwrap();
        let b1 = store.insert_block(blk(1, h0, 11)).unwrap();
        let (head1, other1) = if store.head() == Some(a1.hash) {
            (a1, b1)
        } else {
            (b1, a1)
        };
        let taller = store.insert_block(blk(2, other1.hash, 12)).unwrap();
        assert!(taller.head_changed);
        assert_eq!(taller.old_head, Some(head1.hash));
        assert_eq!(taller.new_head, taller.hash);
        assert_eq!(taller.ancestor, h0);
    }

    #[test]
    fn prune_snapshots_drops_side_fork() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        store.record_state(h0, StateDB::new());
        let a1 = store.insert_block(blk(1, h0, 10)).unwrap().hash;
        store.record_state(a1, StateDB::new());
        let b1 = store.insert_block(blk(1, h0, 11)).unwrap().hash;
        store.record_state(b1, StateDB::new());
        let taller_parent = if store.head() == Some(a1) { b1 } else { a1 };
        let h2 = store.insert_block(blk(2, taller_parent, 12)).unwrap().hash;
        store.record_state(h2, StateDB::new());
        store.prune_snapshots();
        assert!(store.state_at(&h2).is_some());
        let loser = if taller_parent == a1 { b1 } else { a1 };
        assert!(store.state_at(&loser).is_none());
    }

    #[test]
    fn prune_snapshots_keep_drops_old_canonical_snapshot() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        store.record_state(h0, StateDB::new());
        let h1 = store.insert_block(blk(1, h0, 2)).unwrap().hash;
        store.record_state(h1, StateDB::new());
        let h2 = store.insert_block(blk(2, h1, 3)).unwrap().hash;
        store.record_state(h2, StateDB::new());
        store.prune_snapshots_keep(1);
        assert!(store.state_at(&h0).is_none());
        assert!(store.state_at(&h2).is_some());
    }

    #[test]
    fn insert_header_indexes_without_body() {
        let store = BlockStore::new(poa());
        let h0 = store.insert_genesis(genesis()).unwrap().hash;
        let header = sealed_header(1, h0, 4);
        let hash = header.hash();
        store.insert_header(header).unwrap();
        let got = store.get_block(&hash).unwrap();
        assert!(got.transactions.is_empty());
        assert_eq!(store.head(), Some(hash));
    }

    #[test]
    fn extra_data_without_seal_rejected() {
        let store = BlockStore::new(poa());
        let mut g = genesis();
        g.header.extra_data = Bytes::new();
        assert!(store.insert_genesis(g).is_err());
    }

    #[test]
    fn encode_seals_used_by_store_path() {
        let extra = encode_seals(1).unwrap();
        assert_eq!(extra.as_slice().len(), 64);
    }
}
