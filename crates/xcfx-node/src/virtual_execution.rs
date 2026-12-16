//! Isolated call, gas estimation, and access-list execution over one fixed view.

mod access_list;
mod estimation;
mod observer;
mod overrides;
mod prepare;
#[cfg(test)]
mod tests;
mod validation;

pub(crate) use overrides::{
  VirtualAccountOverride, VirtualEnvironmentOverrides, VirtualExecutionOverrides,
  VirtualStateOverrides, VirtualStorageOverride,
};
pub(crate) use prepare::{SimulationEnv, SimulationRequest};

use cfx_executor::{
  executive::{
    ChargeCollateral, ExecutionError, ExecutionOutcome, ExecutiveContext, ToRepackError,
    TransactOptions, TransactSettings, TxDropError,
  },
  machine::Machine,
  observer::ExecutiveObserver,
};
use xcfx_state::State;

use cfx_types::{Address, U256, U512};
use cfx_vm_types::{Env, Spec};
use primitives::{
  AccessList, SignedTransaction, block::BlockHeight, transaction::TransactionError,
};
use thiserror::Error;

use crate::{
  state::balance::BalanceChangeError,
  tracing::{ExecutionTrace, TraceCollector},
};

use estimation::EvaluationOutcome;
use prepare::SimulationOptions;

use observer::{AccessListObserver, ExecutionObserver, ObservedExecution};

#[derive(Debug, Error)]
pub(crate) enum SimulationFailure {
  #[error("transaction was not executed: {0:?}")]
  Drop(TxDropError),
  #[error("transaction was not executed: {0:?}")]
  Repack(ToRepackError),
  #[error("execution failed: {error:?}")]
  Execution {
    error: ExecutionError,
    output: Vec<u8>,
    // Present for Core, whose estimate RPC formats the observed unwind chain.
    errors: Option<Vec<(Address, String)>>,
  },
}

#[derive(Debug, Error)]
pub(crate) enum VirtualExecutionError {
  #[error("invalid Core address type bits in state override: {0:?}")]
  InvalidNativeOverrideAddress(Address),
  #[error("maxPriorityFeePerGas {priority_fee} exceeds maxFeePerGas {max_fee}")]
  InvalidFees { max_fee: U256, priority_fee: U256 },
  #[error(transparent)]
  Transaction(#[from] TransactionError),
  #[error("simulation state access failed")]
  State(#[from] cfx_statedb::Error),
  #[error(transparent)]
  Balance(#[from] BalanceChangeError),
  #[error(transparent)]
  Execution(Box<SimulationFailure>),
  #[error("the parent epoch height cannot advance for simulation")]
  EpochHeightExhausted,
  #[error("required storage limit cannot be represented: {required}")]
  StorageLimitOutOfRange { required: U512 },
}

impl From<SimulationFailure> for VirtualExecutionError {
  fn from(error: SimulationFailure) -> Self {
    Self::Execution(Box::new(error))
  }
}

pub(crate) struct TransactionEstimate {
  pub(crate) gas_limit: U256,
  pub(crate) storage_limit: u64,
}

pub(crate) struct AccessListResult {
  pub(crate) access_list: AccessList,
  pub(crate) gas_used: U256,
  pub(crate) error: Option<SimulationFailure>,
}

enum ObservedOutcome {
  NotExecuted(SimulationFailure),
  Failed(ExecutionError, ObservedExecution),
  Finished(ObservedExecution),
}

/// Owns one private state for the entire operation; no outcome publishes it.
/// Multi-pass execution restores this state's prepared baseline between rounds.
pub(crate) struct Simulation<'a> {
  context: SimulationContext<'a>,
  transaction: SignedTransaction,
}

struct SimulationContext<'a> {
  state: State<'static>,
  env: Env,
  spec: Spec,
  validation_height: BlockHeight,
  machine: &'a Machine,
  options: SimulationOptions,
}

impl Simulation<'_> {
  pub(crate) fn call(mut self) -> Result<Vec<u8>, VirtualExecutionError> {
    match self.context.evaluate(&self.transaction)? {
      EvaluationOutcome::Finished(result) => Ok(result.output),
      EvaluationOutcome::NotExecuted(failure) | EvaluationOutcome::Failed { failure, .. } => {
        Err(failure.into())
      }
    }
  }

  pub(crate) fn estimate(mut self) -> Result<TransactionEstimate, VirtualExecutionError> {
    match self.context.evaluate(&self.transaction)? {
      EvaluationOutcome::Finished(result) => Ok(result.estimate),
      EvaluationOutcome::NotExecuted(failure) | EvaluationOutcome::Failed { failure, .. } => {
        Err(failure.into())
      }
    }
  }

  pub(crate) fn trace_execution(mut self) -> Result<(ExecutionTrace, U256), VirtualExecutionError> {
    let outcome = self.context.execute_with_observer(
      &self.transaction,
      ChargeCollateral::EstimateSender,
      TraceCollector::new(),
    )?;

    match outcome {
      ExecutionOutcome::NotExecutedDrop(error) => Err(SimulationFailure::Drop(error).into()),
      ExecutionOutcome::NotExecutedToReconsiderPacking(error) => {
        Err(SimulationFailure::Repack(error).into())
      }
      ExecutionOutcome::Finished(mut executed)
      | ExecutionOutcome::ExecutionErrorBumpNonce(_, mut executed) => {
        let tx_gas_used = executed.gas_used;
        let trace = ExecutionTrace::take_from_executed(&mut executed);
        Ok((trace, tx_gas_used))
      }
    }
  }
}

impl SimulationContext<'_> {
  fn execute_with_observer<O: ExecutiveObserver>(
    &mut self,
    transaction: &SignedTransaction,
    collateral: ChargeCollateral,
    observer: O,
  ) -> cfx_statedb::Result<ExecutionOutcome> {
    // Saving finalizes overrides and clears warmth from reads after the previous restore.
    let saved = self.state.save();
    let mut env = self.env.clone();
    env.transaction_hash = transaction.hash();
    let outcome = ExecutiveContext::new(&mut self.state, &env, self.machine, &self.spec).transact(
      transaction,
      TransactOptions {
        observer,
        settings: TransactSettings {
          charge_collateral: collateral,
          charge_gas: self.options.charge_gas(),
          check_base_price: self.options.has_price(),
          check_epoch_bound: false,
          forbid_eoa_with_code: false,
        },
      },
    )?;
    // Restore is only for further rounds. A database failure returns above;
    // the caller then drops the whole private State, including checkpoints.
    self.state.update_state_post_tx_execution(false);
    self.state.restore(saved);
    Ok(outcome)
  }

  fn transact(
    &mut self,
    transaction: &SignedTransaction,
    collateral: ChargeCollateral,
    access_list: Option<AccessListObserver>,
  ) -> Result<ObservedOutcome, VirtualExecutionError> {
    let outcome = self.execute_with_observer(
      transaction,
      collateral,
      ExecutionObserver::new(transaction.space(), access_list),
    )?;
    Ok(match outcome {
      ExecutionOutcome::NotExecutedDrop(error) => {
        ObservedOutcome::NotExecuted(SimulationFailure::Drop(error))
      }
      ExecutionOutcome::NotExecutedToReconsiderPacking(error) => {
        ObservedOutcome::NotExecuted(SimulationFailure::Repack(error))
      }
      ExecutionOutcome::ExecutionErrorBumpNonce(error, executed) => {
        ObservedOutcome::Failed(error, ObservedExecution::new(executed, &self.state)?)
      }
      ExecutionOutcome::Finished(executed) => {
        ObservedOutcome::Finished(ObservedExecution::new(executed, &self.state)?)
      }
    })
  }
}
