use std::sync::{Arc, LazyLock};

use crate::{
  mpt::indexed_mpt_root, production_environment::PreparedProductionEnvironment,
  transaction_selector::BlockTransactionSelection,
};
use cfx_types::{Address, H256, SpaceMap, U256};
use cfxcore_pow::{PowComputer, pow_hash_to_quality};
use primitives::{
  Block, BlockHeader, BlockHeaderBuilder, Cip112TransitionHeight, block::BlockHeight,
  pos::PosBlockId,
};
use xcfx_execution::{chain_spec::ChainSpec, runtime_transaction::RuntimeTransaction};
use xcfx_fork::base::ExecutionCommitment;

static LOCAL_POW_COMPUTER: LazyLock<PowComputer> = LazyLock::new(|| PowComputer::new(false));

pub(crate) fn local_header_digest(header: &BlockHeader) -> H256 {
  let nonce = header.nonce();
  LOCAL_POW_COMPUTER.compute(&nonce, &header.problem_hash(), header.height())
}

pub(crate) fn local_header_quality(header: &BlockHeader) -> U256 {
  let digest = header
    .pow_hash
    .unwrap_or_else(|| local_header_digest(header));
  pow_hash_to_quality(&digest, &header.nonce())
}

/// Inputs needed to extend a local block or a fixed remote pivot.
/// The remote hash is preserved without reconstructing a header or block body.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BlockParent {
  pub(crate) hash: H256,
  pub(crate) height: BlockHeight,
  pub(crate) timestamp: u64,
  pub(crate) author: Address,
  pub(crate) gas_limit: U256,
  pub(crate) base_price: Option<SpaceMap<U256>>,
  pub(crate) pos_reference: PosBlockId,
}

impl BlockParent {
  pub(crate) fn from_header(header: &BlockHeader) -> Self {
    Self {
      hash: header.hash(),
      height: header.height(),
      timestamp: header.timestamp(),
      author: *header.author(),
      gas_limit: *header.gas_limit(),
      base_price: header.base_price(),
      pos_reference: header
        .pos_reference()
        .expect("a committed execution parent must contain a PoS reference"),
    }
  }
}

/// A Runtime block keeps local transaction identity separate from the
/// optional standard fork representation.
#[derive(Clone, Debug)]
pub struct RuntimeBlock(Arc<RuntimeBlockInner>);

#[derive(Debug)]
struct RuntimeBlockInner {
  representation: BlockRepresentation,
  transactions: Vec<RuntimeTransaction>,
}

#[derive(Debug)]
enum BlockRepresentation {
  /// A block whose body can be represented by the fork's standard `Block`.
  Standard(Block),
  /// A local block that intentionally has no standard fork body.
  Local(BlockHeader),
}

impl RuntimeBlock {
  fn new(representation: BlockRepresentation, transactions: Vec<RuntimeTransaction>) -> Self {
    Self(Arc::new(RuntimeBlockInner {
      representation,
      transactions,
    }))
  }

  /// Reconstructs a block after recovering its transaction identities.
  pub(crate) fn from_restored(
    header: BlockHeader,
    transactions: Vec<RuntimeTransaction>,
    standard: bool,
  ) -> Result<Self, &'static str> {
    let hashes = transactions
      .iter()
      .map(RuntimeTransaction::hash)
      .collect::<Vec<_>>();
    if *header.transactions_root() != indexed_mpt_root(hashes.iter().map(|hash| hash.as_bytes())) {
      return Err("block transactions root does not match its body");
    }
    let representation = if standard {
      let body = transactions
        .iter()
        .cloned()
        .map(RuntimeTransaction::into_signed_transaction)
        .collect::<Option<Vec<_>>>()
        .ok_or("a standard block contains an impersonated transaction")?;
      BlockRepresentation::Standard(Block::new(header, body))
    } else {
      BlockRepresentation::Local(header)
    };
    Ok(Self::new(representation, transactions))
  }

  /// Wraps a standard fork block and its Runtime transactions.
  /// Internal callers derive the transactions from this block in body order.
  fn from_parts(block: Block, transactions: Vec<RuntimeTransaction>) -> Self {
    let transaction_hashes = transactions
      .iter()
      .map(RuntimeTransaction::hash)
      .collect::<Vec<_>>();
    let transactions_root = indexed_mpt_root(transaction_hashes.iter().map(|hash| hash.as_bytes()));
    assert_eq!(
      *block.block_header.transactions_root(),
      transactions_root,
      "a standard Runtime block must commit its Runtime transaction hashes",
    );

    Self::new(BlockRepresentation::Standard(block), transactions)
  }

  /// Returns the standard fork block, if this Runtime block has one.
  pub fn standard_block(&self) -> Option<&Block> {
    match &self.0.representation {
      BlockRepresentation::Standard(block) => Some(block),
      BlockRepresentation::Local(_) => None,
    }
  }

  /// Returns the block header for either block representation.
  pub fn header(&self) -> &BlockHeader {
    match &self.0.representation {
      BlockRepresentation::Standard(block) => &block.block_header,
      BlockRepresentation::Local(header) => header,
    }
  }

  /// Returns the Runtime block identity derived from its header.
  pub fn hash(&self) -> cfx_types::H256 {
    self.header().hash()
  }
  pub fn transactions(&self) -> &[RuntimeTransaction] {
    &self.0.transactions
  }

  pub(crate) fn from_system_block(block: Block) -> Self {
    let transactions = block
      .transactions
      .iter()
      .cloned()
      .map(RuntimeTransaction::from_system)
      .collect();

    Self::from_parts(block, transactions)
  }
}

/// Constructs one local block without executing or committing it.
pub(crate) fn produce_block(
  parent: &BlockParent,
  selection: BlockTransactionSelection,
  chain_spec: &ChainSpec,
  prepared_environment: PreparedProductionEnvironment,
  deferred_commitment: &ExecutionCommitment,
  referee_hashes: Vec<H256>,
) -> RuntimeBlock {
  let params = chain_spec.machine().params();
  let epoch_height = selection.epoch_height();
  let block_gas_limit = prepared_environment.block_gas_limit();
  let base_price = *selection.base_price();
  let transactions = selection.into_transactions();

  let transaction_hashes = transactions
    .iter()
    .map(RuntimeTransaction::hash)
    .collect::<Vec<_>>();

  let transactions_root = indexed_mpt_root(transaction_hashes.iter().map(|hash| hash.as_bytes()));

  let custom = chain_spec.custom_prefix(epoch_height);
  let mut block_header = BlockHeaderBuilder::new()
    .with_parent_hash(parent.hash)
    .with_height(epoch_height)
    .with_timestamp(prepared_environment.timestamp())
    .with_author(prepared_environment.author())
    .with_transactions_root(transactions_root)
    .with_deferred_state_root(deferred_commitment.state_root.unwrap_or_default())
    .with_deferred_receipts_root(deferred_commitment.receipts_root)
    .with_deferred_logs_bloom_hash(deferred_commitment.logs_bloom_hash)
    .with_blame(0)
    .with_difficulty(prepared_environment.difficulty())
    .with_adaptive(false)
    .with_gas_limit(block_gas_limit)
    .with_referee_hashes(referee_hashes)
    .with_custom(custom)
    .with_nonce(U256::zero())
    .with_pos_reference(Some(parent.pos_reference))
    .with_base_price(Some(base_price))
    .build_with_cip112(Cip112TransitionHeight::new(
      params.transition_heights.cip112,
    ));
  block_header.pow_hash = Some(local_header_digest(&block_header));

  let representation = if transactions.iter().all(|tx| !tx.is_impersonated()) {
    let signed_transactions = transactions
      .iter()
      .cloned()
      .map(|tx| {
        tx.into_signed_transaction()
          .expect("non-impersonated transaction has a signed representation")
      })
      .collect();
    BlockRepresentation::Standard(Block::new(block_header, signed_transactions))
  } else {
    BlockRepresentation::Local(block_header)
  };

  RuntimeBlock::new(representation, transactions)
}
