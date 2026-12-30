//! Persist canonical blocks under `--data-dir` via RocksDB.

use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use ivory_chain::BlockStore;
use ivory_core::{Block, BlockHeader, empty_list_roots};
use ivory_primitives::H256;
use ivory_state::{StateDB, StateSnapshot};
use ivory_storage::RocksDbBackend;

const KEY_HEAD: &[u8] = b"head";

/// On-disk canonical chain (blocks by hash, height index, head).
pub struct ChainPersist {
    db: RocksDbBackend,
    archive: bool,
    archive_keep: u64,
    cleanup_done: Mutex<bool>,
}

impl ChainPersist {
    /// Open (or create) `{data-dir}/chain` (archive all bodies).
    ///
    /// # Errors
    ///
    /// RocksDB open failures.
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_with(path, true, 256)
    }

    /// Open with archive policy.
    ///
    /// # Errors
    ///
    /// RocksDB open failures.
    pub fn open_with(path: &Path, archive: bool, archive_keep: u64) -> Result<Self> {
        std::fs::create_dir_all(path).with_context(|| format!("mkdir {}", path.display()))?;
        let db = RocksDbBackend::open(path).context("open chain rocksdb")?;
        Ok(Self {
            db,
            archive,
            archive_keep: archive_keep.max(1),
            cleanup_done: Mutex::new(false),
        })
    }

    /// Whether all snapshots should be retained.
    #[must_use]
    pub const fn is_archive(&self) -> bool {
        self.archive
    }

    /// In-memory snapshot window when not archiving.
    #[must_use]
    pub const fn archive_keep(&self) -> u64 {
        self.archive_keep
    }

    /// Insert genesis into `store` from disk, or return `None` if the DB is empty.
    ///
    /// When a chain is present, `expected_genesis` must hash-equal the stored
    /// genesis (`genesis.json` vs last `ivory run`).
    ///
    /// # Errors
    ///
    /// IO, codec, genesis mismatch, or missing keys.
    pub fn load_into(&self, store: &BlockStore, expected_genesis: &Block) -> Result<Option<u64>> {
        let Some(head_raw) = self.db.get(KEY_HEAD).context("read head")? else {
            return Ok(None);
        };
        let head_hash = H256::from_slice(&head_raw).context("head hash length")?;
        let head = self
            .get_block(&head_hash)?
            .context("head block missing from store")?;

        // Follow parent links instead of trusting height keys so a crash
        // during metadata writes cannot splice two branches together.
        let mut chain: Vec<(H256, Option<Block>)> = vec![(head_hash, Some(head.clone()))];
        let mut cursor = head.header.clone();
        while cursor.number > 0 {
            let parent_hash = cursor.parent_hash;
            let parent_block = self.get_block(&parent_hash)?;
            let parent_header = match &parent_block {
                Some(block) => block.header.clone(),
                None => self
                    .get_header(&parent_hash)?
                    .context("canonical parent header missing from store")?,
            };
            if parent_header.number.saturating_add(1) != cursor.number {
                bail!("non-contiguous parent chain at height {}", cursor.number);
            }
            chain.push((parent_hash, parent_block));
            cursor = parent_header;
        }
        chain.reverse();
        let genesis_hash = chain[0].0;
        if genesis_hash != expected_genesis.hash() {
            bail!(
                "persisted genesis {} does not match genesis.json {}",
                genesis_hash.to_hex(),
                expected_genesis.hash().to_hex()
            );
        }
        let genesis = chain[0].1.clone().context("canonical genesis missing")?;
        store
            .insert_genesis(genesis)
            .context("reload genesis into memory")?;

        let hashes: Vec<H256> = chain.iter().map(|(h, _)| *h).collect();
        for (n, (hash, block)) in chain.into_iter().enumerate().skip(1) {
            if let Some(block) = block {
                store
                    .insert_block(block)
                    .with_context(|| format!("reload block {n}"))?;
            } else {
                let header = self
                    .get_header(&hash)?
                    .with_context(|| format!("pruned header {n} missing"))?;
                store
                    .insert_header(header)
                    .with_context(|| format!("reload header {n}"))?;
            }
        }
        for (n, hash) in hashes.iter().enumerate() {
            let Some(block) = store.get_block(hash) else {
                continue;
            };
            if let Some(snap) = self.get_snapshot(hash)? {
                if snap.root_hash() != block.header.state_root {
                    bail!("snapshot root mismatch at height {n}");
                }
                store.record_state(*hash, snap);
            }
        }
        Ok(Some(head.header.number))
    }

    /// Write the changed canonical suffix (and prune old data when not archiving).
    ///
    /// # Errors
    ///
    /// Serialization or RocksDB write failures.
    pub fn persist_canonical(&self, store: &BlockStore, _block: &Block) -> Result<()> {
        let Some(new_head) = store.head() else {
            return Ok(());
        };
        let Some(head_block) = store.get_block(&new_head) else {
            return Ok(());
        };
        let new_n = head_block.header.number;
        let old_head = self.read_head()?;
        let old_head_block = match old_head {
            Some(h) => match store.get_block(&h) {
                Some(b) => Some(b),
                None => self.get_block(&h)?,
            },
            None => None,
        };
        let old_n = old_head_block.as_ref().map(|b| b.header.number);

        let (_ancestor_n, old_suffix, new_suffix) =
            if let (Some(old_head), Some(old_block)) = (old_head, old_head_block.as_ref()) {
                if old_head == new_head {
                    (old_block.header.number, Vec::new(), Vec::new())
                } else if let Some((a_n, old_s, new_s)) = derive_suffix(store, old_head, new_head) {
                    (a_n, old_s, new_s)
                } else {
                    let path = self.canonical_hashes(store, new_head)?;
                    (0, Vec::new(), path)
                }
            } else {
                let path = self.canonical_hashes(store, new_head)?;
                (0, Vec::new(), path)
            };

        let cutoff = if self.archive {
            0
        } else {
            new_n.saturating_sub(self.archive_keep.saturating_sub(1))
        };
        let old_cutoff = match old_n {
            Some(n) if !self.archive => n.saturating_sub(self.archive_keep.saturating_sub(1)),
            Some(_) => 0,
            None => cutoff,
        };

        // Remember aged canonical hashes before overwriting height keys.
        let mut aged: Vec<(u64, H256)> = Vec::new();
        if !self.archive {
            let old_path = match old_head {
                Some(hash) => self.canonical_hashes(store, hash)?,
                None => Vec::new(),
            };
            if old_n.is_some() && cutoff > old_cutoff {
                for (height, hash) in &old_path {
                    if *height >= old_cutoff && *height < cutoff {
                        aged.push((*height, *hash));
                    }
                }
            }
            // Non-archive startup cleanup: heights already outside the window.
            let mut done = self.cleanup_done.lock().unwrap_or_else(|e| e.into_inner());
            if !*done {
                if let Some(n) = old_n {
                    let start = n.saturating_sub(self.archive_keep.saturating_sub(1));
                    for (height, hash) in &old_path {
                        if *height < start.min(n) {
                            aged.push((*height, *hash));
                        }
                    }
                }
                *done = true;
            }
        }

        // Persist snapshots/trie nodes for new canonical blocks in the kept window first.
        for (n, hash) in &new_suffix {
            if !self.archive && *n < cutoff && *n != 0 {
                continue;
            }
            let Some(block) = store.get_block(hash) else {
                continue;
            };
            if let Some(state) = store.state_view_at(hash) {
                self.write_snapshot_with_nodes(hash, &state)?;
                let _ = &block;
            }
        }
        self.db.flush().context("flush snapshots")?;

        // Write canonical block/header/height metadata.
        for (n, hash) in &new_suffix {
            let Some(block) = store.get_block(hash) else {
                continue;
            };
            let keep_body = self.archive || *n == 0 || new_n.saturating_sub(*n) < self.archive_keep;
            if keep_body && block_has_body(&block) {
                self.put_block(&block)?;
            } else {
                self.put_header(&block.header)?;
            }
            self.put_height(*n, *hash)?;
        }
        // Remove height keys above a shorter canonical head.
        if let Some(old_n) = old_n {
            for n in (new_n.saturating_add(1))..=old_n {
                self.db
                    .delete(&height_key(n))
                    .with_context(|| format!("delete stale height {n}"))?;
            }
        }
        self.db
            .put(KEY_HEAD, new_head.as_bytes())
            .context("write head")?;
        self.db.flush().context("flush head")?;

        // Cleanup old bodies/snapshots after the new head and snapshot are durable.
        let new_suffix_hashes: std::collections::HashSet<H256> =
            new_suffix.iter().map(|(_, h)| *h).collect();
        if !self.archive {
            for (height, hash) in &aged {
                self.delete_snapshot(hash)?;
                if *height > 0 {
                    let canonical_now = store
                        .get_block_by_number(*height)
                        .map(|b| b.hash())
                        .is_some_and(|h| h == *hash);
                    if canonical_now && let Some(block) = store.get_block(hash) {
                        self.put_header(&block.header)?;
                    }
                    self.db
                        .delete(&block_key(hash))
                        .context("drop pruned block body")?;
                }
            }
            for (n, hash) in &new_suffix {
                let keep_body = *n == 0 || new_n.saturating_sub(*n) < self.archive_keep;
                if !keep_body {
                    self.db
                        .delete(&block_key(hash))
                        .context("drop body of new pruned block")?;
                }
            }
            for (_, hash) in &old_suffix {
                if !new_suffix_hashes.contains(hash) {
                    self.delete_snapshot(hash)?;
                    self.db
                        .delete(&block_key(hash))
                        .context("delete reorged block body")?;
                }
            }
        } else {
            for (_, hash) in &old_suffix {
                if !new_suffix_hashes.contains(hash) {
                    self.delete_snapshot(hash)?;
                }
            }
        }
        self.db.flush().context("flush chain")?;
        Ok(())
    }

    fn canonical_hashes(&self, store: &BlockStore, tip: H256) -> Result<Vec<(u64, H256)>> {
        let mut out = Vec::new();
        let mut cursor = Some(tip);
        while let Some(hash) = cursor {
            let header = match store.get_block(&hash) {
                Some(block) => block.header,
                None => match self.get_header(&hash)? {
                    Some(header) => header,
                    None => break,
                },
            };
            let number = header.number;
            out.push((number, hash));
            if number == 0 {
                break;
            }
            if header.parent_hash.is_zero() {
                break;
            }
            cursor = Some(header.parent_hash);
        }
        out.reverse();
        Ok(out)
    }

    fn read_head(&self) -> Result<Option<H256>> {
        let Some(raw) = self.db.get(KEY_HEAD).context("read head")? else {
            return Ok(None);
        };
        Ok(H256::from_slice(&raw))
    }

    /// Persist Patricia account-trie nodes under `t` + hash.
    ///
    /// # Errors
    ///
    /// RocksDB write failures.
    pub fn persist_trie_nodes(&self, nodes: &[(H256, Vec<u8>)]) -> Result<()> {
        for (hash, bytes) in nodes {
            self.db
                .put(&trie_key(hash), bytes)
                .context("write trie node")?;
        }
        Ok(())
    }

    /// Load a persisted trie node.
    ///
    /// # Errors
    ///
    /// RocksDB read failures.
    pub fn get_trie_node(&self, hash: &H256) -> Result<Option<Vec<u8>>> {
        self.db.get(&trie_key(hash)).context("read trie node")
    }

    /// Persist a post-state snapshot so pruned bodies can be skipped on reload.
    ///
    /// # Errors
    ///
    /// Serialization or RocksDB write failures.
    pub fn persist_snapshot(&self, hash: &H256, state: &StateDB) -> Result<()> {
        let bytes = bincode::serialize(&state.to_snapshot()).context("encode state snapshot")?;
        self.db
            .put(&snapshot_key(hash), &bytes)
            .context("write state snapshot")?;
        Ok(())
    }

    fn write_snapshot_with_nodes(&self, hash: &H256, state: &StateDB) -> Result<()> {
        let nodes = state.trie_nodes();
        let existing_manifest = self.db.get(&manifest_key(hash)).context("read manifest")?;
        if existing_manifest.is_none() {
            let mut unique = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for (node_hash, bytes) in &nodes {
                if seen.insert(*node_hash) {
                    unique.push(*node_hash);
                    self.db
                        .put(&trie_key(node_hash), bytes)
                        .context("write trie node")?;
                    let count = self.read_ref_count(node_hash)?;
                    self.write_ref_count(node_hash, count.saturating_add(1))?;
                }
            }
            let manifest = bincode::serialize(&unique).context("encode manifest")?;
            self.db
                .put(&manifest_key(hash), &manifest)
                .context("write manifest")?;
        }
        self.persist_snapshot(hash, state)?;
        Ok(())
    }

    fn delete_snapshot(&self, hash: &H256) -> Result<()> {
        self.db
            .delete(&snapshot_key(hash))
            .context("delete state snapshot")?;
        if let Some(raw) = self.db.get(&manifest_key(hash)).context("read manifest")? {
            let hashes: Vec<H256> =
                bincode::deserialize(&raw).context("decode snapshot manifest")?;
            for node_hash in hashes {
                let count = self.read_ref_count(&node_hash)?;
                if count <= 1 {
                    self.db
                        .delete(&ref_key(&node_hash))
                        .context("delete trie refcount")?;
                    self.db
                        .delete(&trie_key(&node_hash))
                        .context("delete trie node")?;
                } else {
                    self.write_ref_count(&node_hash, count - 1)?;
                }
            }
        }
        self.db
            .delete(&manifest_key(hash))
            .context("delete snapshot manifest")?;
        Ok(())
    }

    fn read_ref_count(&self, hash: &H256) -> Result<u64> {
        Ok(self
            .db
            .get(&ref_key(hash))
            .context("read trie refcount")?
            .and_then(|raw| raw.try_into().ok().map(u64::from_be_bytes))
            .unwrap_or(0))
    }

    fn write_ref_count(&self, hash: &H256, count: u64) -> Result<()> {
        self.db
            .put(&ref_key(hash), &count.to_be_bytes())
            .context("write trie refcount")?;
        Ok(())
    }

    fn get_snapshot(&self, hash: &H256) -> Result<Option<StateDB>> {
        let Some(raw) = self.db.get(&snapshot_key(hash)).context("read snapshot")? else {
            return Ok(None);
        };
        let snap: StateSnapshot = bincode::deserialize(&raw).context("decode state snapshot")?;
        Ok(Some(StateDB::from_snapshot(snap)))
    }

    fn put_header(&self, header: &BlockHeader) -> Result<()> {
        let bytes = bincode::serialize(header).context("encode header")?;
        self.db
            .put(&header_key(&header.hash()), &bytes)
            .context("write header")?;
        Ok(())
    }

    fn get_header(&self, hash: &H256) -> Result<Option<BlockHeader>> {
        let Some(raw) = self.db.get(&header_key(hash)).context("read header")? else {
            return Ok(None);
        };
        let header = bincode::deserialize(&raw).context("decode header")?;
        Ok(Some(header))
    }

    fn put_block(&self, block: &Block) -> Result<()> {
        let bytes = bincode::serialize(block).context("encode block")?;
        self.db
            .put(&block_key(&block.hash()), &bytes)
            .context("write block")?;
        Ok(())
    }

    fn put_height(&self, number: u64, hash: H256) -> Result<()> {
        self.db
            .put(&height_key(number), hash.as_bytes())
            .with_context(|| format!("write height {number}"))?;
        Ok(())
    }

    fn get_block(&self, hash: &H256) -> Result<Option<Block>> {
        let Some(raw) = self.db.get(&block_key(hash)).context("read block")? else {
            return Ok(None);
        };
        let block = bincode::deserialize(&raw).context("decode block")?;
        Ok(Some(block))
    }
}

fn block_has_body(block: &Block) -> bool {
    if !block.transactions.is_empty() {
        return true;
    }
    let (tx_root, rx_root) = empty_list_roots();
    block.header.transactions_root == tx_root && block.header.receipts_root == rx_root
}

fn derive_suffix(
    store: &BlockStore,
    old_head: H256,
    new_head: H256,
) -> Option<(u64, Vec<(u64, H256)>, Vec<(u64, H256)>)> {
    let mut old_cur = old_head;
    let mut new_cur = new_head;
    let mut old_n = store.get_block(&old_cur)?.header.number;
    let mut new_n = store.get_block(&new_cur)?.header.number;
    let mut old_suffix = Vec::new();
    let mut new_suffix = Vec::new();
    loop {
        if old_n > new_n {
            old_suffix.push((old_n, old_cur));
            if old_n == 0 {
                return None;
            }
            let parent = store.get_block(&old_cur)?.header.parent_hash;
            let pb = store.get_block(&parent)?;
            old_cur = parent;
            old_n = pb.header.number;
        } else if new_n > old_n {
            new_suffix.push((new_n, new_cur));
            if new_n == 0 {
                return None;
            }
            let parent = store.get_block(&new_cur)?.header.parent_hash;
            let pb = store.get_block(&parent)?;
            new_cur = parent;
            new_n = pb.header.number;
        } else if old_cur == new_cur {
            break;
        } else {
            old_suffix.push((old_n, old_cur));
            new_suffix.push((new_n, new_cur));
            if old_n == 0 {
                return None;
            }
            let op = store.get_block(&old_cur)?.header.parent_hash;
            let np = store.get_block(&new_cur)?.header.parent_hash;
            old_cur = op;
            new_cur = np;
            old_n = store.get_block(&old_cur)?.header.number;
            new_n = store.get_block(&new_cur)?.header.number;
        }
    }
    old_suffix.reverse();
    new_suffix.reverse();
    Some((old_n, old_suffix, new_suffix))
}

fn height_key(number: u64) -> Vec<u8> {
    let mut key = Vec::with_capacity(9);
    key.push(b'h');
    key.extend_from_slice(&number.to_be_bytes());
    key
}

fn block_key(hash: &H256) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b'b');
    key.extend_from_slice(hash.as_bytes());
    key
}

fn header_key(hash: &H256) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b'H');
    key.extend_from_slice(hash.as_bytes());
    key
}

fn snapshot_key(hash: &H256) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b's');
    key.extend_from_slice(hash.as_bytes());
    key
}

fn manifest_key(hash: &H256) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b'm');
    key.extend_from_slice(hash.as_bytes());
    key
}

fn trie_key(hash: &H256) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b't');
    key.extend_from_slice(hash.as_bytes());
    key
}

fn ref_key(hash: &H256) -> Vec<u8> {
    let mut key = Vec::with_capacity(33);
    key.push(b'r');
    key.extend_from_slice(hash.as_bytes());
    key
}
#[cfg(test)]
mod tests {
    use ivory_chain::BlockStore;
    use ivory_consensus::{ConsensusEngine, PoAConsensus};
    use ivory_core::{Block, BlockHeader, empty_list_roots};
    use ivory_crypto::keypair_from_byte;
    use ivory_primitives::{Bytes, H256, U256};

    use super::*;

    fn sealed_genesis(ts: u64) -> Block {
        let (sk, _, miner) = keypair_from_byte(1);
        let poa = PoAConsensus::from_secret(&sk).unwrap();
        let (tx_root, rx_root) = empty_list_roots();
        let mut header = BlockHeader {
            number: 0,
            parent_hash: H256::ZERO,
            timestamp: ts,
            miner,
            gas_limit: 30_000_000,
            gas_used: 0,
            state_root: H256::ZERO,
            transactions_root: tx_root,
            receipts_root: rx_root,
            difficulty: U256::ZERO,
            extra_data: Bytes::new(),
        };
        poa.seal_header(&mut header, &miner, &sk).unwrap();
        Block {
            header,
            transactions: Vec::new(),
            receipts: Vec::new(),
        }
    }

    fn poa() -> PoAConsensus {
        PoAConsensus::from_secret(&keypair_from_byte(1).0).unwrap()
    }

    #[test]
    fn empty_db_loads_none() {
        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        let store = BlockStore::new(poa());
        let g = sealed_genesis(1);
        assert!(persist.load_into(&store, &g).unwrap().is_none());
    }

    #[test]
    fn persist_and_reload_genesis() {
        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        let g = sealed_genesis(1);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        persist.persist_canonical(&store, &g).unwrap();
        drop(persist);

        let persist = ChainPersist::open(dir.path()).unwrap();
        let store2 = BlockStore::new(poa());
        let loaded = persist.load_into(&store2, &g).unwrap();
        assert_eq!(loaded, Some(0));
        assert_eq!(store2.head(), Some(g.hash()));
    }

    #[test]
    fn persist_writes_patricia_nodes() {
        use ivory_core::Account;
        use ivory_state::StateDB;

        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        let g = sealed_genesis(1);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        let state = StateDB::new();
        let mut acc = Account::new();
        acc.balance = U256::from(7u64);
        state.set_account(keypair_from_byte(2).2, acc);
        store.record_state(g.hash(), state.fork());
        persist.persist_canonical(&store, &g).unwrap();
        let nodes = state.trie_nodes();
        assert!(!nodes.is_empty());
        for (hash, bytes) in &nodes {
            assert_eq!(
                persist.get_trie_node(hash).unwrap().as_deref(),
                Some(bytes.as_slice())
            );
        }
    }

    #[test]
    fn persist_reorg_reload_matches_replay() {
        use ivory_chain::{BlockProducer, ProduceParams, import_and_apply};
        use ivory_core::Account;
        use ivory_crypto::signed_transfer;
        use ivory_executor::Executor;
        use ivory_state::StateDB;
        use ivory_txpool::{TransactionPool, TxOrigin};

        let (sk, _, miner) = keypair_from_byte(9);
        let poa = PoAConsensus::from_secret(&sk).unwrap();
        let from = keypair_from_byte(1).2;
        let to_a = keypair_from_byte(2).2;
        let to_b = keypair_from_byte(3).2;

        let genesis_state = StateDB::new();
        let mut funded = Account::new();
        funded.balance = U256::from(1_000_000u64);
        genesis_state.set_account(from, funded);

        let (tx_root, rx_root) = empty_list_roots();
        let mut header = BlockHeader {
            number: 0,
            parent_hash: H256::ZERO,
            timestamp: 1,
            miner,
            gas_limit: 30_000_000,
            gas_used: 0,
            state_root: genesis_state.root_hash(),
            transactions_root: tx_root,
            receipts_root: rx_root,
            difficulty: U256::ZERO,
            extra_data: Bytes::new(),
        };
        poa.seal_header(&mut header, &miner, &sk).unwrap();
        let genesis = Block {
            header,
            transactions: Vec::new(),
            receipts: Vec::new(),
        };

        let store = BlockStore::new(poa.clone());
        store.insert_genesis(genesis.clone()).unwrap();
        store.record_state(genesis.hash(), genesis_state.fork());
        let live = genesis_state.fork();
        let pool = TransactionPool::new();

        let produce = |parent: &Block, parent_state: StateDB, to, ts| {
            let p = TransactionPool::new();
            p.add_transaction(
                signed_transfer(&keypair_from_byte(1).0, to, 0, U256::from(10u64), 21_000),
                TxOrigin::Local,
            )
            .unwrap();
            let exec = Executor::new(parent_state);
            BlockProducer::new()
                .produce_block(ProduceParams {
                    parent,
                    pool: &p,
                    executor: &exec,
                    consensus: &poa,
                    miner,
                    miner_key: &sk,
                    timestamp: ts,
                    max_txs: 8,
                })
                .unwrap()
        };

        let block_a = produce(&genesis, store.state_at(&genesis.hash()).unwrap(), to_a, 10);
        let block_b = produce(&genesis, store.state_at(&genesis.hash()).unwrap(), to_b, 11);
        import_and_apply(&store, &live, &pool, block_a).unwrap();
        import_and_apply(&store, &live, &pool, block_b.clone()).unwrap();

        let empty = TransactionPool::new();
        let exec = Executor::new(store.state_at(&block_b.hash()).unwrap());
        let block_b2 = BlockProducer::new()
            .produce_block(ProduceParams {
                parent: &block_b,
                pool: &empty,
                executor: &exec,
                consensus: &poa,
                miner,
                miner_key: &sk,
                timestamp: 12,
                max_txs: 8,
            })
            .unwrap();
        import_and_apply(&store, &live, &pool, block_b2.clone()).unwrap();

        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        persist.persist_canonical(&store, &block_b2).unwrap();
        drop(persist);

        let persist = ChainPersist::open(dir.path()).unwrap();
        let store2 = BlockStore::new(poa);
        persist.load_into(&store2, &genesis).unwrap();
        let replay = genesis_state.fork();
        let exec = Executor::new(replay.clone());
        let head_n = store2.head_block().unwrap().header.number;
        for n in 1..=head_n {
            let block = store2.get_block_by_number(n).unwrap();
            let mut ctx =
                ivory_executor::ExecutionContext::new(block.header.number, block.header.timestamp);
            for tx in &block.transactions {
                exec.execute_transaction(tx, &mut ctx).unwrap();
            }
        }
        assert_eq!(
            replay.get_account(&to_b).map(|a| a.balance),
            live.get_account(&to_b).map(|a| a.balance)
        );
        assert_eq!(
            replay.get_account(&from).unwrap().nonce,
            live.get_account(&from).unwrap().nonce
        );
        assert!(
            replay
                .get_account(&to_a)
                .is_none_or(|a| a.balance.is_zero())
        );
    }

    #[test]
    fn load_refuses_bad_transactions_root() {
        use ivory_crypto::signed_transfer;

        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        let g = sealed_genesis(1);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        persist.persist_canonical(&store, &g).unwrap();
        drop(persist);

        let db = ivory_storage::RocksDbBackend::open(dir.path()).unwrap();
        let mut key = Vec::from([b'b']);
        key.extend_from_slice(g.hash().as_bytes());
        let mut bad = g.clone();
        bad.transactions.push(signed_transfer(
            &keypair_from_byte(2).0,
            keypair_from_byte(3).2,
            0,
            U256::from(1u64),
            21_000,
        ));
        db.put(&key, &bincode::serialize(&bad).unwrap()).unwrap();
        drop(db);

        let persist = ChainPersist::open(dir.path()).unwrap();
        let store2 = BlockStore::new(poa());
        assert!(
            persist.load_into(&store2, &g).is_err(),
            "replay must re-validate list roots"
        );
    }

    #[test]
    fn genesis_mismatch_errors() {
        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        let g = sealed_genesis(1);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        persist.persist_canonical(&store, &g).unwrap();
        drop(persist);

        let persist = ChainPersist::open(dir.path()).unwrap();
        let store2 = BlockStore::new(poa());
        let other = sealed_genesis(99);
        assert!(persist.load_into(&store2, &other).is_err());
    }

    fn sealed_child_root(parent: &Block, number: u64, ts: u64, state_root: H256) -> Block {
        let (tx_root, rx_root) = empty_list_roots();
        let (sk, _, miner) = keypair_from_byte(1);
        let poa = PoAConsensus::from_secret(&sk).unwrap();
        let mut header = BlockHeader {
            number,
            parent_hash: parent.hash(),
            timestamp: ts,
            miner,
            gas_limit: 30_000_000,
            gas_used: 0,
            state_root,
            transactions_root: tx_root,
            receipts_root: rx_root,
            difficulty: U256::ZERO,
            extra_data: Bytes::new(),
        };
        poa.seal_header(&mut header, &miner, &sk).unwrap();
        Block {
            header,
            transactions: Vec::new(),
            receipts: Vec::new(),
        }
    }

    #[test]
    fn persist_drops_old_bodies_when_not_archive() {
        use ivory_state::StateDB;

        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open_with(dir.path(), false, 1).unwrap();
        let g = sealed_genesis(1);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        store.record_state(g.hash(), StateDB::new());
        persist.persist_canonical(&store, &g).unwrap();
        let mid = StateDB::new();
        let mut acc = ivory_core::Account::new();
        acc.balance = U256::from(4u64);
        mid.set_account(keypair_from_byte(2).2, acc);
        let b1 = sealed_child_root(&g, 1, 2, mid.root_hash());
        store.insert_block(b1.clone()).unwrap();
        store.record_state(b1.hash(), mid.fork());
        persist.persist_canonical(&store, &b1).unwrap();
        let b1_nodes = mid.trie_nodes();
        assert!(!b1_nodes.is_empty());
        assert!(persist.get_snapshot(&b1.hash()).unwrap().is_some());
        assert!(persist.get_trie_node(&b1_nodes[0].0).unwrap().is_some());

        let b2 = sealed_child_root(&b1, 2, 3, StateDB::new().root_hash());
        store.insert_block(b2.clone()).unwrap();
        store.record_state(b2.hash(), StateDB::new());
        persist.persist_canonical(&store, &b2).unwrap();

        assert!(
            persist.get_block(&b1.hash()).unwrap().is_none(),
            "height 1 body must be deleted"
        );
        assert!(
            persist.get_header(&b1.hash()).unwrap().is_some(),
            "header must remain"
        );
        assert!(
            persist.get_snapshot(&b1.hash()).unwrap().is_none(),
            "old snapshot must be deleted"
        );
        for (hash, _) in &b1_nodes {
            assert!(
                persist.get_trie_node(hash).unwrap().is_none(),
                "aged snapshot trie nodes must be deleted"
            );
        }

        let store2 = BlockStore::new(poa());
        persist.load_into(&store2, &g).unwrap();
        assert_eq!(store2.head_block().unwrap().hash(), b2.hash());
        assert!(
            store2
                .get_block(&b1.hash())
                .unwrap()
                .transactions
                .is_empty()
        );
        assert!(store2.state_at(&b2.hash()).is_some());
        assert!(store2.state_at(&b1.hash()).is_none());
    }

    #[test]
    fn load_refuses_snapshot_root_mismatch() {
        use ivory_chain::BlockStore;
        use ivory_core::Account;
        use ivory_state::StateDB;

        let dir = tempfile::tempdir().unwrap();
        let persist = ChainPersist::open(dir.path()).unwrap();
        let g = sealed_genesis(1);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        let state = StateDB::new();
        let mut acc = Account::new();
        acc.balance = U256::from(7u64);
        state.set_account(keypair_from_byte(2).2, acc);
        store.record_state(g.hash(), state);
        persist.persist_canonical(&store, &g).unwrap();
        drop(persist);

        let db = ivory_storage::RocksDbBackend::open(dir.path()).unwrap();
        let mut key = Vec::from([b's']);
        key.extend_from_slice(g.hash().as_bytes());
        let bogus = StateDB::new().to_snapshot();
        db.put(&key, &bincode::serialize(&bogus).unwrap()).unwrap();
        drop(db);

        let persist = ChainPersist::open(dir.path()).unwrap();
        let store2 = BlockStore::new(poa());
        assert!(
            persist.load_into(&store2, &g).is_err(),
            "snapshot whose root differs from header must be rejected"
        );
    }
}
