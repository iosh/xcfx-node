//! Developer-facing node output sent to a shared asynchronous stderr writer.

use std::{
  collections::HashSet,
  ffi::OsStr,
  fmt::Write as _,
  io::{self, IsTerminal, Write},
  panic::{AssertUnwindSafe, catch_unwind},
  sync::{Arc, OnceLock},
};

use anstream::{AutoStream, ColorChoice};
use anstyle::{AnsiColor, Style};
use cfx_addr::{EncodingOptions, Network, cfx_addr_encode};
use cfx_types::{Address, H256, Space, U256};
use primitives::{Action, TransactionStatus};
use tracing_appender::non_blocking::{NonBlocking, NonBlockingBuilder, WorkerGuard};

use crate::{
  chain::{MinedBlockView, MinedTransactionView},
  config::LogColor,
  node::{MiningCause, MiningError, NodeEvent},
  runtime::{
    BlockPreparationError, ChainChange, ChainChangeReason, PoolDropReason,
    RuntimeBlockProductionError,
  },
};
use xcfx_execution::runtime_transaction::{RuntimeTransaction, created_contract_address};

use super::protocol::RpcError;

struct LogWriter {
  writer: NonBlocking,
  _guard: WorkerGuard,
}

// stderr is process-owned. The guard must not run a blocking flush from a node's
// close or GC path; neither the writer nor its queued strings retain a node.
static STDERR_WRITER: OnceLock<LogWriter> = OnceLock::new();

fn stderr_writer() -> Option<NonBlocking> {
  // The dependency panics if its worker cannot be spawned. Logging is best effort;
  // failure at this output boundary disables logs without changing node state.
  catch_unwind(AssertUnwindSafe(|| {
    STDERR_WRITER.get_or_init(|| {
      // Each record already contains its instance's resolved styles. The shared
      // adapter translates them for the terminal without applying a global policy.
      let output = AutoStream::new(io::stderr(), ColorChoice::Always);
      let (writer, guard) = NonBlockingBuilder::default()
        .thread_name("xcfx-logs")
        .finish(output);
      LogWriter {
        writer,
        _guard: guard,
      }
    })
  }))
  .ok()
  .map(|output| output.writer.clone())
}

#[derive(Clone, Copy, Default)]
struct Styles {
  error: Style,
  success: Style,
  pending: Style,
  heading: Style,
  secondary: Style,
}

impl Styles {
  fn new(color: LogColor) -> Self {
    let enabled = match color {
      LogColor::Auto => {
        io::stderr().is_terminal()
          && std::env::var_os("CI").is_none()
          && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
          && std::env::var_os("TERM").as_deref() != Some(OsStr::new("dumb"))
      }
      LogColor::Always => true,
      LogColor::Never => false,
    };
    if !enabled {
      return Self::default();
    }
    Self {
      error: AnsiColor::Red.on_default().bold(),
      success: AnsiColor::Green.on_default(),
      pending: AnsiColor::Yellow.on_default(),
      heading: AnsiColor::Cyan.on_default().bold(),
      secondary: Style::new().dimmed(),
    }
  }
}

const DETAIL_INDENT: &str = "          ";
const FIELD_INDENT: &str = "            ";

/// Output settings captured before the node configuration is moved into startup.
pub(super) struct LogSettings {
  pub(super) color: LogColor,
  pub(super) label: Option<String>,
}

#[derive(Clone)]
pub(super) struct Logger {
  prefix: Option<Arc<str>>,
  network: Network,
  writer: NonBlocking,
  styles: Styles,
}

impl Logger {
  pub(super) fn new(settings: LogSettings, network: Network) -> Option<Self> {
    let prefix = settings
      .label
      .filter(|label| !label.is_empty())
      .map(|label| Arc::<str>::from(format!("[{}] ", label.escape_debug())));
    Some(Self {
      prefix,
      network,
      writer: stderr_writer()?,
      styles: Styles::new(settings.color),
    })
  }

  fn write(&self, text: String) {
    if text.is_empty() {
      return;
    }
    // A complete record occupies one queue item, keeping multi-line summaries
    // together even when several instances write concurrently.
    let _ = self.writer.clone().write_all(text.as_bytes());
  }

  fn write_prefix(&self, text: &mut String) {
    if let Some(prefix) = &self.prefix {
      let secondary = self.styles.secondary;
      let _ = write!(text, "{secondary}{prefix}{secondary:#}");
    }
  }

  fn begin(&self, text: &mut String, style: Style, subject: &str) {
    self.write_prefix(text);
    let _ = write!(text, "{style}{subject:<8}{style:#}");
  }

  fn begin_detail(&self, text: &mut String, indent: &str) {
    self.write_prefix(text);
    text.push_str(indent);
  }

  pub(super) fn rpc_request(&self, space: Space, method: &str) {
    let style = self.styles.secondary;
    let mut text = String::new();
    self.begin(&mut text, style, space_name(space));
    let _ = writeln!(text, "{style}{}{style:#}", method.escape_debug());
    self.write(text);
  }

  pub(super) fn rpc_error(&self, space: Space, method: Option<&str>, error: &RpcError) {
    let style = self.styles.error;
    let mut text = String::new();
    self.begin(&mut text, style, space_name(space));
    let _ = writeln!(
      text,
      "{style}{} failed: {} (code {}){style:#}",
      method.unwrap_or("request").escape_debug(),
      error.message.escape_debug(),
      error.code
    );
    self.write(text);
  }

  pub(super) fn event(&self, event: &NodeEvent) {
    let mut text = String::new();
    match event {
      NodeEvent::BlockAccepted { block, .. } => {
        self.begin(&mut text, self.styles.heading, "block");
        let _ = write!(text, "accepted  height {}  ", block.header().height());
        write_transaction_count(&mut text, block.transactions().len());
        let _ = writeln!(text, "  {:#x}", block.hash());
      }
      NodeEvent::Committed { cause, outcome } => {
        self.chain_change(
          &mut text,
          &outcome.change,
          matches!(cause, MiningCause::Automatic(_)),
          &outcome
            .transaction_pool_updates
            .transactions_dropped_during_preparation,
        );
      }
      NodeEvent::HistoryChanged { change, .. } => {
        self.chain_change(&mut text, change, false, &[]);
      }
      NodeEvent::TransactionInserted { transaction, .. } => {
        let style = self.styles.pending;
        let space = transaction.space();
        self.begin(&mut text, self.styles.secondary, space_name(space));
        let _ = writeln!(text, "{style}tx pending{style:#} {:#x}", transaction.hash());
        self.begin_detail(&mut text, DETAIL_INDENT);
        text.push_str("from ");
        self.address(&mut text, space, transaction.sender());
        let _ = writeln!(text, "  nonce {}", transaction.nonce());
      }
      NodeEvent::MiningFailed { cause, error } => {
        let mode = match cause {
          MiningCause::Manual(_) => "manual",
          MiningCause::Automatic(_) => "automatic",
          MiningCause::Interval => "interval",
        };
        let style = self.styles.error;
        self.begin(&mut text, style, "mining");
        let _ = writeln!(
          text,
          "{style}{mode} mining failed: {}{style:#}",
          mining_error_message(error).escape_debug()
        );
      }
      NodeEvent::HiddenWhitelistRead(read) => {
        let style = self.styles.pending;
        self.begin(&mut text, self.styles.heading, "fork");
        let _ = writeln!(
          text,
          "{style}warning{style:#}  Fork epoch {} enables all-address sponsorship for {:#x}, \
           hiding the individual entry for {:#x}. Treating the hidden entry as unregistered. \
           Eligibility and who pays after disabling all-address sponsorship may differ. \
           Adding the entry charges new collateral. Deleting it cannot refund its hidden historical collateral.",
          read.epoch, read.contract, read.user,
        );
      }
      NodeEvent::StateSaveFailed(error) => {
        let style = self.styles.error;
        self.begin(&mut text, style, "state");
        let _ = writeln!(text, "{style}periodic state save failed: {error}{style:#}");
      }
      NodeEvent::Ready { .. } | NodeEvent::Observation { .. } => return,
    }
    self.write(text);
  }

  fn chain_change(
    &self,
    text: &mut String,
    change: &ChainChange,
    quiet_empty_blocks: bool,
    prepared_drops: &[RuntimeTransaction],
  ) {
    let additional_drops = unreported_preparation_drops(change, prepared_drops);
    let history = change.history();
    let visibility = change.visible_history();
    let operation = match change.reason() {
      ChainChangeReason::Advance => None,
      ChainChangeReason::Reorg => Some("reorganized"),
      ChainChangeReason::Revert => Some("snapshot restored"),
      ChainChangeReason::Reset => Some("reset"),
    };
    if let Some(operation) = operation {
      self.begin(text, self.styles.heading, "chain");
      let _ = write!(
        text,
        "{operation}  head epoch {}  epochs removed {}",
        history.new_head().epoch_height(),
        history.removed().len()
      );
      if change.reason() == ChainChangeReason::Reorg {
        let _ = write!(text, "  added {}", history.added().len());
      }
      text.push('\n');
    }

    if !visibility.removed().is_empty() {
      self.begin_detail(text, DETAIL_INDENT);
      if visibility.added().is_empty() {
        let _ = write!(
          text,
          "visible epoch {} -> {}",
          visibility.old_head().epoch_height(),
          visibility.new_head().epoch_height()
        );
      } else {
        let _ = write!(
          text,
          "visible history replaced  old epoch {}  new epoch {}",
          visibility.old_head().epoch_height(),
          visibility.new_head().epoch_height()
        );
      }
      let _ = writeln!(
        text,
        "  epochs removed {}  added {}",
        visibility.removed().len(),
        visibility.added().len()
      );
    }
    match change.reason() {
      ChainChangeReason::Revert => {
        self.begin_detail(text, DETAIL_INDENT);
        text.push_str("pool restored from snapshot\n");
      }
      ChainChangeReason::Reset => {
        self.begin_detail(text, DETAIL_INDENT);
        text.push_str("pool reset\n");
      }
      ChainChangeReason::Reorg => {
        self.begin_detail(text, DETAIL_INDENT);
        let _ = writeln!(
          text,
          "txs returned to pool {}  dropped {}",
          change.reinserted().len(),
          change.dropped().len() + additional_drops.len()
        );
      }
      ChainChangeReason::Advance => {}
    }

    // Registration and execution are different facts: an existing block may
    // execute again under a new pivot without appearing in accepted_blocks.
    for epoch in history.added() {
      for block in epoch.blocks() {
        if quiet_empty_blocks && block.transactions().is_empty() {
          continue;
        }
        self.block(text, &block);
      }
    }

    for epoch in visibility.added() {
      if !epoch
        .artifacts()
        .is_some_and(|artifacts| artifacts.has_executed_transactions())
      {
        continue;
      }
      self.begin(text, self.styles.heading, "chain");
      let _ = writeln!(
        text,
        "epoch {} receipts queryable  head epoch {}",
        epoch.epoch_height(),
        history.new_head().epoch_height()
      );
    }

    for dropped in change.dropped() {
      self.pool_drop(text, dropped.hash, &dropped.reason);
    }
    for transaction in additional_drops {
      let style = self.styles.pending;
      self.begin(text, style, "pool");
      let _ = writeln!(
        text,
        "{style}tx {:#x} dropped: rejected during block preparation{style:#}",
        transaction.hash()
      );
    }
  }

  fn pool_drop(&self, text: &mut String, hash: H256, reason: &PoolDropReason) {
    let style = self.styles.pending;
    self.begin(text, style, "pool");
    let _ = write!(text, "{style}tx {hash:#x} dropped: ");
    match reason {
      PoolDropReason::Invalid => text.push_str("invalid transaction"),
      PoolDropReason::ExecutionRejected => text.push_str("execution rejected"),
      PoolDropReason::StaleNonce => text.push_str("stale nonce"),
      PoolDropReason::ReplacedBy(replacement) => {
        let _ = write!(text, "replaced by {replacement:#x}");
      }
    }
    let _ = writeln!(text, "{style:#}");
  }

  fn block(&self, text: &mut String, block: &MinedBlockView) {
    self.begin(text, self.styles.heading, "block");
    let _ = write!(text, "epoch {}  ", block.epoch_height());
    match block.block_number() {
      Some(number) => {
        let _ = write!(text, "core block {number}  ");
      }
      None => text.push_str("not executed  "),
    }
    write_transaction_count(text, block.transactions().len());
    let _ = writeln!(text, "  {:#x}", block.hash());

    for index in 0..block.transactions().len() {
      let transaction = block
        .transaction_at(index)
        .expect("a block-body index has a retained transaction view");
      self.transaction(text, &transaction);
    }
  }

  fn transaction(&self, text: &mut String, view: &MinedTransactionView) {
    let transaction = view.transaction();
    let space = transaction.space();
    self.begin_detail(text, DETAIL_INDENT);
    let _ = writeln!(text, "{} tx {:#x}", space_name(space), view.hash());

    let receipt = view.receipt();
    self.begin_detail(text, FIELD_INDENT);
    match &receipt {
      Some(receipt) => {
        let (outcome, style) = match receipt.receipt().outcome_status {
          TransactionStatus::Success => ("success", self.styles.success),
          TransactionStatus::Failure => ("failed", self.styles.error),
          TransactionStatus::Skipped => ("skipped", self.styles.pending),
        };
        let _ = writeln!(
          text,
          "execution {style}{outcome}{style:#}  gas used {}",
          receipt.gas_used()
        );
      }
      None => {
        let style = self.styles.pending;
        let _ = writeln!(text, "execution {style}not executed{style:#}");
      }
    }

    self.begin_detail(text, FIELD_INDENT);
    text.push_str("from ");
    self.address(text, space, transaction.sender());
    let _ = writeln!(text, "  nonce {}", transaction.nonce());

    self.begin_detail(text, FIELD_INDENT);
    text.push_str("to   ");
    match transaction.transaction().action() {
      Action::Call(to) => self.address(text, space, to),
      Action::Create => text.push_str("contract creation"),
    }
    text.push_str("  value ");
    write_cfx(text, transaction.value());
    text.push('\n');

    let Some(receipt) = receipt else {
      return;
    };
    if let Some(error) = receipt.execution_error_message() {
      let style = self.styles.error;
      self.begin_detail(text, FIELD_INDENT);
      let _ = writeln!(text, "{style}error {}{style:#}", error.escape_debug());
    }
    if let Some(created) = created_contract_address(
      transaction.transaction(),
      transaction.sender(),
      receipt.receipt().outcome_status,
    ) {
      self.begin_detail(text, FIELD_INDENT);
      text.push_str("created ");
      self.address(text, space, created);
      text.push('\n');
    }
  }

  fn address(&self, text: &mut String, space: Space, address: Address) {
    match space {
      Space::Native => {
        let encoded = cfx_addr_encode(address.as_bytes(), self.network, EncodingOptions::Simple)
          .expect("a 20-byte address and canonical network must encode as a Core address");
        text.push_str(&encoded);
      }
      Space::Ethereum => {
        let _ = write!(text, "{address:#x}");
      }
    }
  }
}

/// A branch commit may also report a preparation rejection during pool
/// reconciliation. Use the same deduplicated set for the count and the records.
fn unreported_preparation_drops<'a>(
  change: &ChainChange,
  prepared: &'a [RuntimeTransaction],
) -> Vec<&'a RuntimeTransaction> {
  if prepared.is_empty() {
    return Vec::new();
  }
  let mut reported: HashSet<_> = change.dropped().iter().map(|drop| drop.hash).collect();
  prepared
    .iter()
    .filter(|transaction| reported.insert(transaction.hash()))
    .collect()
}

fn write_transaction_count(text: &mut String, count: usize) {
  match count {
    0 => text.push_str("empty"),
    1 => text.push_str("1 tx"),
    count => {
      let _ = write!(text, "{count} txs");
    }
  }
}

/// Writes an exact CFX amount, trimming fractional zeros with integer arithmetic.
fn write_cfx(text: &mut String, drip: &U256) {
  let unit = U256::from(1_000_000_000_000_000_000u64);
  let whole = *drip / unit;
  // The remainder is below 10^18 and therefore fits u64.
  let mut fraction = (*drip % unit).low_u64();
  let _ = write!(text, "{whole}");
  if fraction != 0 {
    let mut precision = 18;
    while fraction.is_multiple_of(10) {
      fraction /= 10;
      precision -= 1;
    }
    let _ = write!(text, ".{fraction:0precision$}");
  }
  text.push_str(" CFX");
}

fn space_name(space: Space) -> &'static str {
  match space {
    Space::Native => "core",
    Space::Ethereum => "espace",
  }
}

fn mining_error_message(error: &MiningError) -> String {
  match error {
    MiningError::Production(
      RuntimeBlockProductionError::State(_)
      | RuntimeBlockProductionError::Preparation(BlockPreparationError::State(_)),
    ) => "State access failed during block production".into(),
    MiningError::Request(error) => RpcError::from(error).message,
    // Fork reads and time/position errors already have safe Display contracts.
    error => error.to_string(),
  }
}
