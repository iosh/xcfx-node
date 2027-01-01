//! Polling state owned by the execution service, outside Runtime checkpoints.

use std::{
  collections::HashMap,
  ops::ControlFlow,
  sync::Arc,
  time::{Duration, Instant},
};

use cfx_types::{H128, H256, Space};
use primitives::{filter::LogFilter, log_entry::LocalizedLogEntry};

use crate::{
  chain::EpochRecord,
  logs::{
    EpochCursor, FilterChanges, LogChanges, LogFilterInput, LogIndexScope, LogQueryError,
    PendingTransactionFilter, visit_local_logs,
  },
  runtime::{ChainChange, EpochSelector, NodeRuntime},
};
use xcfx_execution::runtime_transaction::RuntimeTransaction;

pub(super) struct Filters {
  entries: HashMap<H128, Filter>,
  sequence: u64,
  idle_timeout: Duration,
}

struct Filter {
  kind: FilterKind,
  expires: Option<Instant>,
}

#[derive(Default)]
struct LogRetractions {
  oldest_epoch: Option<u64>,
  // Keep the two buffers out of every filter until eSpace needs them.
  espace: Option<Box<EspaceLogRetractions>>,
}

#[derive(Default)]
struct EspaceLogRetractions {
  local_epochs: Vec<Arc<EpochRecord>>,
  fork_logs: Vec<LocalizedLogEntry>,
}

enum FilterKind {
  Logs {
    filter: LogFilter,
    cursor: EpochCursor,
    reported_fork_logs: Vec<LocalizedLogEntry>,
    retractions: LogRetractions,
  },
  Blocks {
    space: Space,
    cursor: EpochCursor,
  },
  Pending {
    space: Space,
    hashes: Vec<H256>,
  },
  PendingEspace {
    transactions: Vec<RuntimeTransaction>,
  },
}

impl FilterKind {
  fn space(&self) -> Space {
    match self {
      Self::Logs { filter, .. } => filter.space,
      Self::Blocks { space, .. } | Self::Pending { space, .. } => *space,
      Self::PendingEspace { .. } => Space::Ethereum,
    }
  }
}

impl Filters {
  pub(super) fn new(idle_timeout: Duration) -> Self {
    Self {
      entries: HashMap::new(),
      sequence: 0,
      idle_timeout,
    }
  }

  pub(super) fn next_expiration(&self) -> Option<Instant> {
    self
      .entries
      .values()
      .filter_map(|filter| filter.expires)
      .min()
  }

  pub(super) fn evict(&mut self) {
    let now = Instant::now();
    self
      .entries
      .retain(|_, filter| filter.expires.is_none_or(|expiry| expiry > now));
  }

  fn insert(&mut self, kind: FilterKind) -> H128 {
    self.evict();
    self.sequence = self
      .sequence
      .checked_add(1)
      .expect("filter ID space exhausted");
    let id = H128::from_low_u64_be(self.sequence);
    self.entries.insert(
      id,
      Filter {
        kind,
        expires: Instant::now().checked_add(self.idle_timeout),
      },
    );
    id
  }

  fn get(&mut self, space: Space, id: H128) -> Result<&mut FilterKind, LogQueryError> {
    self.evict();
    let filter = self
      .entries
      .get_mut(&id)
      .filter(|filter| filter.kind.space() == space)
      .ok_or(LogQueryError::FilterNotFound)?;
    filter.expires = Instant::now().checked_add(self.idle_timeout);
    Ok(&mut filter.kind)
  }

  pub(super) fn new_logs(
    &mut self,
    runtime: &NodeRuntime,
    input: LogFilterInput,
  ) -> Result<H128, LogQueryError> {
    let filter = runtime.prepare_log_filter(input)?;
    let cursor = EpochCursor::new(
      runtime
        .epoch_height(EpochSelector::LatestState)
        .saturating_sub(1),
    );
    Ok(self.insert(FilterKind::Logs {
      filter,
      cursor,
      reported_fork_logs: Vec::new(),
      retractions: LogRetractions::default(),
    }))
  }

  pub(super) fn new_blocks(&mut self, runtime: &NodeRuntime, space: Space) -> H128 {
    let cursor = EpochCursor::new(runtime.epoch_height(EpochSelector::LatestState));
    self.insert(FilterKind::Blocks { space, cursor })
  }

  pub(super) fn new_pending(&mut self, kind: PendingTransactionFilter) -> H128 {
    self.insert(match kind {
      PendingTransactionFilter::Hashes(space) => FilterKind::Pending {
        space,
        hashes: Vec::new(),
      },
      PendingTransactionFilter::FullEspace => FilterKind::PendingEspace {
        transactions: Vec::new(),
      },
    })
  }

  pub(super) fn uninstall(&mut self, space: Space, id: H128) -> bool {
    self.evict();
    if self
      .entries
      .get(&id)
      .is_none_or(|filter| filter.kind.space() != space)
    {
      return false;
    }
    self.entries.remove(&id).is_some()
  }

  pub(super) fn logs(
    &mut self,
    runtime: &NodeRuntime,
    space: Space,
    id: H128,
  ) -> Result<Vec<LocalizedLogEntry>, LogQueryError> {
    let FilterKind::Logs { filter, .. } = self.get(space, id)? else {
      return Err(LogQueryError::FilterNotFound);
    };
    runtime.filtered_logs(filter)
  }

  pub(super) fn changes(
    &mut self,
    runtime: &NodeRuntime,
    space: Space,
    id: H128,
  ) -> Result<FilterChanges, LogQueryError> {
    match self.get(space, id)? {
      FilterKind::Pending { hashes, .. } => Ok(FilterChanges::Hashes(std::mem::take(hashes))),
      FilterKind::PendingEspace { transactions } => Ok(FilterChanges::EspaceTransactions(
        std::mem::take(transactions),
      )),
      FilterKind::Blocks { cursor, space } => {
        let latest = runtime.epoch_height(EpochSelector::LatestState);
        let mut next = cursor.clone();
        let mut hashes = Vec::new();
        if let Some(start) = cursor.next_epoch() {
          for epoch in start..=latest {
            let view = runtime
              .epoch_at_height(epoch)
              .expect("a polling cursor stays within retained history");
            if next.report(epoch) {
              match space {
                Space::Native => hashes.extend(runtime.log_block_hashes(epoch)?),
                Space::Ethereum => hashes.push(view.epoch_id()),
              }
            }
          }
        }
        *cursor = next;
        Ok(FilterChanges::Hashes(hashes))
      }
      FilterKind::Logs {
        filter,
        cursor,
        reported_fork_logs,
        retractions,
      } => {
        let latest = runtime.epoch_height(EpochSelector::LatestState);
        let start = cursor.next_epoch();
        let mut next = cursor.clone();
        let mut added = Vec::new();
        if let Some(start) = start {
          for epoch in start..=latest {
            if next.report(epoch) {
              added.extend(runtime.poll_logs_in_epoch(epoch, filter)?);
            }
          }
        }
        // Consume retractions only after all reads succeed. A reset can move
        // the scan start below the oldest retracted epoch before the next poll.
        let retractions = std::mem::take(retractions);
        let reverted_from = retractions
          .oldest_epoch
          .map(|oldest| start.map_or(oldest, |next| next.min(oldest)));
        let mut removed = Vec::new();
        if let Some(espace) = retractions.espace {
          for view in espace.local_epochs {
            let _ = visit_local_logs(&view, filter, LogIndexScope::Epoch, |log| {
              removed.push(log);
              ControlFlow::Continue(())
            });
          }
          removed.extend(espace.fork_logs);
        }
        if filter.space == Space::Ethereum
          && let Some(base) = runtime.fork_base()
          && start == Some(base.anchor.epoch_height)
        {
          *reported_fork_logs = added
            .iter()
            .take_while(|log| log.epoch_number == base.anchor.epoch_height)
            .cloned()
            .collect();
        }
        *cursor = next;
        Ok(FilterChanges::Logs(LogChanges {
          reverted_from,
          removed,
          added,
        }))
      }
    }
  }

  pub(super) fn chain_changed(&mut self, change: &ChainChange) {
    if self.entries.is_empty() {
      return;
    }
    self.evict();
    for filter in self.entries.values_mut() {
      match &mut filter.kind {
        FilterKind::Logs {
          filter,
          cursor,
          reported_fork_logs,
          retractions,
        } => {
          let mut removed = cursor.retract(change);
          let Some(oldest) = removed.last() else {
            continue;
          };
          // Until a poll commits new reports, each retraction can only
          // remove an older part of the same reported range.
          retractions.oldest_epoch = Some(oldest.epoch_height());
          if filter.space == Space::Ethereum {
            let espace = retractions.espace.get_or_insert_default();
            // Retractions are newest first. Replacing the origin clears the
            // reported range, so its logs stay last until the next poll.
            if oldest.fork_base().is_some() {
              removed.pop();
              espace.fork_logs = std::mem::take(reported_fork_logs);
            }
            espace.local_epochs.extend(removed);
          }
        }
        FilterKind::Blocks { cursor, .. } => {
          cursor.retract(change);
        }
        FilterKind::Pending { .. } | FilterKind::PendingEspace { .. } => {}
      }
    }
  }

  pub(super) fn transaction_inserted(&mut self, transaction: &RuntimeTransaction) {
    if self.entries.is_empty() {
      return;
    }
    self.evict();
    for filter in self.entries.values_mut() {
      match &mut filter.kind {
        FilterKind::Pending { space, hashes } if *space == transaction.space() => {
          hashes.push(transaction.hash())
        }
        FilterKind::PendingEspace { transactions } if transaction.space() == Space::Ethereum => {
          transactions.push(transaction.clone())
        }
        _ => {}
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::{
    node::source_chain_ids, runtime::RuntimeConfig, transaction_pool::TransactionPoolPolicy,
  };
  use cfx_rpc_eth_types::{Log, LogData};
  use cfx_statedb::global_params::TOTAL_GLOBAL_PARAMS;
  use cfx_types::{Address, U256};
  use primitives::{EpochNumber, filter::LogFilterParams};
  use xcfx_execution::chain_spec::ChainSpec;
  use xcfx_fork::test_support::{MockFork, base};

  #[test]
  fn espace_filter_retracts_only_polled_logs_after_replacing_a_fork() {
    let mut origin = base();
    // The replacement has the same height but a different pivot.
    origin.anchor.pivot_hash = H256::from_low_u64_be(0xdef);
    let ids = source_chain_ids(origin.anchor.network);
    let spec = Arc::new(ChainSpec::for_fork(ids, ids));
    let globals = [U256::zero(); TOTAL_GLOBAL_PARAMS];
    let address = Address::from([0x11; 20]);
    let log = |address, index: u64| Log {
      inner: LogData {
        address,
        topics: vec![H256::from_low_u64_be(42)],
        data: vec![1, 2, 3].into(),
      },
      block_hash: origin.anchor.pivot_hash,
      block_number: origin.anchor.epoch_height.into(),
      block_timestamp: Some(origin.anchor.timestamp.into()),
      transaction_hash: H256::from_low_u64_be(1),
      transaction_index: U256::zero(),
      log_index: Some(index.into()),
      transaction_log_index: Some(index.into()),
      removed: false,
    };
    let logs = vec![log(Address::zero(), 0), log(address, 1)];
    let remote = MockFork::with_espace_logs(origin, logs);
    let config = RuntimeConfig {
      chain_spec: Arc::clone(&spec),
      signing_keys: Default::default(),
      production_defaults: Default::default(),
      transaction_pool_policy: TransactionPoolPolicy::new(16),
      max_state_controls: 0,
      state_history_limit: None,
      confirmed_depth: 10,
      finalized_depth: 20,
    };
    let mut runtime =
      NodeRuntime::from_fork(config, remote.client.clone(), globals, Default::default())
        .expect("start fork");
    let mut filters = Filters::new(Duration::from_secs(60));
    let filter = LogFilter::EpochLogFilter {
      from_epoch: EpochNumber::LatestState,
      to_epoch: EpochNumber::LatestState,
      params: LogFilterParams {
        space: Space::Ethereum,
        address: Some(vec![address]),
        ..Default::default()
      },
    };
    let polled = filters
      .new_logs(&runtime, filter.clone().into())
      .expect("install");
    let queried = filters.new_logs(&runtime, filter.into()).expect("install");
    let poll = |filters: &mut Filters, runtime: &NodeRuntime, id| {
      let FilterChanges::Logs(changes) =
        filters.changes(runtime, Space::Ethereum, id).expect("poll")
      else {
        panic!("expected log changes");
      };
      changes
    };
    let added = poll(&mut filters, &runtime, polled).added;
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].log_index, 1);
    assert_eq!(
      filters
        .logs(&runtime, Space::Ethereum, queried)
        .expect("query"),
      added
    );
    assert!(poll(&mut filters, &runtime, polled).added.is_empty());

    let old_origin = Arc::downgrade(&runtime.latest_state_epoch());
    let replacement = MockFork::new(Vec::new(), None);
    let change = runtime
      .reset_to_fork(spec, replacement.client.clone(), globals, U256::zero())
      .expect("replace fork");
    drop(remote);
    filters.chain_changed(&change);
    drop(change);
    assert!(
      old_origin.upgrade().is_none(),
      "pending log retractions must release the old fork origin"
    );

    let reverted = poll(&mut filters, &runtime, polled);
    assert_eq!(reverted.reverted_from, Some(added[0].epoch_number));
    assert_eq!(reverted.removed, added);
    assert!(reverted.added.is_empty());
    assert!(poll(&mut filters, &runtime, polled).removed.is_empty());
    assert!(poll(&mut filters, &runtime, queried).removed.is_empty());
  }
}
