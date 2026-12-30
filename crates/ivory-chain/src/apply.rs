//! Import a sealed block: validate, verify signatures, execute, then follow head.

use std::collections::{HashMap, HashSet};

use ivory_core::{Block, Receipt, Transaction};
use ivory_executor::{ExecutionContext, Executor};
use ivory_primitives::H256;
use ivory_state::StateDB;
use ivory_txpool::TransactionPool;

use crate::error::ChainError;
use crate::store::{BlockStore, InsertOutcome};

/// Execute `block` on a fork of `state` and verify root, receipts, and gas.
///
/// # Errors
///
/// Execution failure, invalid signature, or any header/body/receipt mismatch.
pub fn replay_block(state: &StateDB, block: &Block) -> Result<StateDB, ChainError> {
    block.validate()?;
    validate_tx_signatures(block)?;
    let trial = state.fork();
    let exec = Executor::new(trial.clone()).with_block_gas_limit(block.header.gas_limit);
    let mut ctx = ExecutionContext::new(block.header.number, block.header.timestamp);
    let mut receipts = Vec::with_capacity(block.transactions.len());
    for tx in &block.transactions {
        receipts.push(exec.execute_transaction(tx, &mut ctx)?.receipt);
    }
    verify_execution(block, &trial, &receipts, ctx.gas_used)?;
    Ok(trial)
}

fn validate_tx_signatures(block: &Block) -> Result<(), ChainError> {
    for tx in &block.transactions {
        ivory_crypto::recover_sender(tx)
            .map_err(|_| ChainError::InvalidTransactionSignature(tx.hash()))?;
    }
    Ok(())
}

fn verify_execution(
    block: &Block,
    trial: &StateDB,
    receipts: &[Receipt],
    gas_used: u64,
) -> Result<(), ChainError> {
    if trial.root_hash() != block.header.state_root {
        return Err(ChainError::InvalidStateRoot);
    }
    if receipts != block.receipts {
        return Err(ChainError::InvalidReceipts);
    }
    if gas_used != block.header.gas_used {
        return Err(ChainError::InvalidGasUsed);
    }
    Ok(())
}

/// Validate `block`, execute it on a fork of the parent snapshot, verify state
/// root, receipts, and gas, insert it, and update live state and mempool.
///
/// # Errors
///
/// Unknown parent / parent snapshot, invalid signature, execution failure, or
/// validation mismatch.
pub fn import_and_apply(
    store: &BlockStore,
    live: &StateDB,
    pool: &TransactionPool,
    block: Block,
) -> Result<InsertOutcome, ChainError> {
    store.validate_block(&block)?;
    validate_tx_signatures(&block)?;

    let parent = block.header.parent_hash;
    let trial = store
        .state_at(&parent)
        .ok_or(ChainError::UnknownParentState)?;
    let exec = Executor::new(trial.clone()).with_block_gas_limit(block.header.gas_limit);
    let mut ctx = ExecutionContext::new(block.header.number, block.header.timestamp);
    let mut receipts = Vec::with_capacity(block.transactions.len());
    for tx in &block.transactions {
        receipts.push(exec.execute_transaction(tx, &mut ctx)?.receipt);
    }
    verify_execution(&block, &trial, &receipts, ctx.gas_used)?;
    let outcome = store.insert_block(block)?;
    store.record_state(outcome.hash, trial);
    if outcome.head_changed {
        apply_head_change(store, live, pool, &outcome);
    }
    Ok(outcome)
}

fn apply_head_change(
    store: &BlockStore,
    live: &StateDB,
    pool: &TransactionPool,
    outcome: &InsertOutcome,
) {
    if let Some(post) = store.state_at(&outcome.new_head) {
        live.reset_from(&post);
    }
    let old_txs = outcome
        .old_head
        .map(|h| txs_after(store, h, outcome.ancestor))
        .unwrap_or_default();
    let new_txs = txs_after(store, outcome.new_head, outcome.ancestor);
    let new_hashes: HashSet<H256> = new_txs.iter().map(Transaction::hash).collect();
    let mut readd: HashMap<ivory_primitives::Address, Vec<Transaction>> = HashMap::new();
    for tx in old_txs {
        if !new_hashes.contains(&tx.hash()) {
            readd.entry(tx.from).or_default().push(tx);
        }
    }
    let mut senders: HashSet<ivory_primitives::Address> =
        new_txs.iter().map(|tx| tx.from).collect();
    senders.extend(readd.keys().copied());
    for sender in senders {
        let chain_nonce = live
            .get_account(&sender)
            .map(|a| a.nonce)
            .unwrap_or_default();
        pool.reconcile_sender(
            sender,
            chain_nonce,
            readd.remove(&sender).unwrap_or_default(),
        );
    }
}

fn txs_after(store: &BlockStore, tip: H256, ancestor: H256) -> Vec<Transaction> {
    let mut chunks = Vec::new();
    let mut cursor = Some(tip);
    while let Some(hash) = cursor {
        if hash == ancestor {
            break;
        }
        let Some(block) = store.get_block(&hash) else {
            break;
        };
        chunks.push(block.transactions);
        cursor = Some(block.header.parent_hash);
    }
    chunks.reverse();
    chunks.into_iter().flatten().collect()
}

#[cfg(test)]
mod tests {
    use ivory_consensus::{ConsensusEngine, PoAConsensus};
    use ivory_core::{Account, Block, BlockHeader, empty_list_roots, list_root};
    use ivory_crypto::{keypair_from_byte, signed_transfer};
    use ivory_primitives::{Address, Bytes, H256, SecretKey, Signature, U256};
    use ivory_state::StateDB;
    use ivory_txpool::TxOrigin;

    use super::*;
    use crate::producer::{BlockProducer, ProduceParams};
    use crate::store::BlockStore;

    fn miner_sk() -> SecretKey {
        keypair_from_byte(9).0
    }

    fn miner() -> Address {
        keypair_from_byte(9).2
    }

    fn addr(b: u8) -> Address {
        keypair_from_byte(b).2
    }

    fn poa() -> PoAConsensus {
        PoAConsensus::from_secret(&miner_sk()).unwrap()
    }

    fn funded(balance: u64) -> Account {
        let mut a = Account::new();
        a.balance = U256::from(balance);
        a
    }

    fn genesis(state: &StateDB) -> Block {
        let (tx_root, rx_root) = empty_list_roots();
        let mut header = BlockHeader {
            number: 0,
            parent_hash: H256::ZERO,
            timestamp: 1,
            miner: miner(),
            gas_limit: 30_000_000,
            gas_used: 0,
            state_root: state.root_hash(),
            transactions_root: tx_root,
            receipts_root: rx_root,
            difficulty: U256::ZERO,
            extra_data: Bytes::new(),
        };
        poa()
            .seal_header(&mut header, &miner(), &miner_sk())
            .unwrap();
        Block {
            header,
            transactions: Vec::new(),
            receipts: Vec::new(),
        }
    }

    fn transfer(from_seed: u8, to_seed: u8, nonce: u64) -> Transaction {
        signed_transfer(
            &keypair_from_byte(from_seed).0,
            addr(to_seed),
            nonce,
            U256::from(10u64),
            21_000,
        )
    }

    fn produce(parent: &Block, parent_state: StateDB, tx: Option<Transaction>, ts: u64) -> Block {
        let pool = TransactionPool::new();
        if let Some(tx) = tx {
            pool.add_transaction(tx, TxOrigin::Local).unwrap();
        }
        let exec = Executor::new(parent_state);
        BlockProducer::new()
            .produce_block(ProduceParams {
                parent,
                pool: &pool,
                executor: &exec,
                consensus: &poa(),
                miner: miner(),
                miner_key: &miner_sk(),
                timestamp: ts,
                max_txs: 8,
            })
            .unwrap()
    }

    fn setup() -> (BlockStore, StateDB, Block) {
        let state = StateDB::new();
        state.set_account(addr(1), funded(1_000_000));
        let g = genesis(&state);
        let store = BlockStore::new(poa());
        store.insert_genesis(g.clone()).unwrap();
        store.record_state(g.hash(), state.fork());
        let live = state.fork();
        (store, live, g)
    }

    #[test]
    fn reorg_restores_balances() {
        let (store, live, g) = setup();
        let pool = TransactionPool::new();
        let block_a = produce(
            &g,
            store.state_at(&g.hash()).unwrap(),
            Some(transfer(1, 2, 0)),
            10,
        );
        let block_b = produce(
            &g,
            store.state_at(&g.hash()).unwrap(),
            Some(transfer(1, 3, 0)),
            11,
        );
        import_and_apply(&store, &live, &pool, block_a.clone()).unwrap();
        import_and_apply(&store, &live, &pool, block_b.clone()).unwrap();

        let block_b2 = produce(&block_b, store.state_at(&block_b.hash()).unwrap(), None, 12);
        import_and_apply(&store, &live, &pool, block_b2.clone()).unwrap();

        assert_eq!(store.head(), Some(block_b2.hash()));
        assert_eq!(
            live.get_account(&addr(3)).map(|a| a.balance),
            Some(U256::from(10u64))
        );
        assert!(
            live.get_account(&addr(2))
                .is_none_or(|a| a.balance.is_zero())
        );
        assert_eq!(live.get_account(&addr(1)).unwrap().nonce, 1);
    }

    #[test]
    fn bad_state_root_rejected() {
        let (store, live, g) = setup();
        let pool = TransactionPool::new();
        let mut block = produce(
            &g,
            store.state_at(&g.hash()).unwrap(),
            Some(transfer(1, 2, 0)),
            10,
        );
        block.header.state_root = H256::from_bytes([0x11; 32]);
        poa()
            .seal_header(&mut block.header, &miner(), &miner_sk())
            .unwrap();
        assert_eq!(
            import_and_apply(&store, &live, &pool, block),
            Err(ChainError::InvalidStateRoot)
        );
        assert_eq!(
            live.get_account(&addr(1)).unwrap().balance,
            U256::from(1_000_000u64)
        );
    }

    #[test]
    fn forged_signature_rejected_before_execution() {
        let (store, live, g) = setup();
        let pool = TransactionPool::new();
        let mut block = produce(
            &g,
            store.state_at(&g.hash()).unwrap(),
            Some(transfer(1, 2, 0)),
            10,
        );
        block.transactions[0].signature = Signature::zero();
        block.header.transactions_root = list_root(&block.transactions);
        block.receipts[0].tx_hash = block.transactions[0].hash();
        block.header.receipts_root = list_root(&block.receipts);
        poa()
            .seal_header(&mut block.header, &miner(), &miner_sk())
            .unwrap();
        let tx_hash = block.transactions[0].hash();
        assert_eq!(
            import_and_apply(&store, &live, &pool, block),
            Err(ChainError::InvalidTransactionSignature(tx_hash))
        );
        assert_eq!(
            live.get_account(&addr(1)).unwrap().balance,
            U256::from(1_000_000u64)
        );
    }

    #[test]
    fn forged_receipt_and_gas_rejected() {
        let (store, live, g) = setup();
        let pool = TransactionPool::new();
        let mut bad_receipt = produce(
            &g,
            store.state_at(&g.hash()).unwrap(),
            Some(transfer(1, 2, 0)),
            10,
        );
        bad_receipt.receipts[0].gas_used += 1;
        bad_receipt.header.receipts_root = list_root(&bad_receipt.receipts);
        poa()
            .seal_header(&mut bad_receipt.header, &miner(), &miner_sk())
            .unwrap();
        assert_eq!(
            import_and_apply(&store, &live, &pool, bad_receipt),
            Err(ChainError::InvalidReceipts)
        );

        let mut bad_gas = produce(
            &g,
            store.state_at(&g.hash()).unwrap(),
            Some(transfer(1, 2, 0)),
            10,
        );
        bad_gas.header.gas_used += 1;
        poa()
            .seal_header(&mut bad_gas.header, &miner(), &miner_sk())
            .unwrap();
        assert_eq!(
            import_and_apply(&store, &live, &pool, bad_gas),
            Err(ChainError::InvalidGasUsed)
        );
    }
}
