//! Isolated call, gas estimation, access-list, and trace simulation over one fixed view.

mod access_list;
mod estimation;
mod observer;
mod overrides;
mod prepare;
#[cfg(test)]
mod tests;
mod validation;

pub use overrides::{
  AccountOverride, EnvironmentOverrides, SimulationOverrides, StateOverrides, StorageOverride,
};
pub use prepare::{SimulationEnv, SimulationRequest};

use cfx_executor::{
  executive::{
    ChargeCollateral, ExecutionError, ExecutionOutcome, ExecutiveContext, ToRepackError,
    TransactOptions, TransactSettings, TxDropError,
  },
  machine::Machine,
  observer::ExecutiveObserver,
};
use cfx_types::{Address, U256};
use cfx_vm_types::{Env, Spec};
use primitives::{
  AccessList, SignedTransaction, block::BlockHeight, transaction::TransactionError,
};
use thiserror::Error;
use xcfx_state::{State, balance::BalanceChangeError};

use crate::trace::{CallTreeCollector, ExecutionTrace};

use estimation::EvaluationOutcome;
use observer::{AccessListObserver, ExecutionObserver, ObservedExecution};
use prepare::SimulationOptions;

/// Outcome-level failure reported when a simulated transaction cannot complete.
#[derive(Debug, Error)]
pub enum SimulationFailure {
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

/// Errors produced while preparing, validating, or executing a [`Simulation`].
#[derive(Debug, Error)]
pub enum SimulationError {
  #[error("{0}")]
  InvalidInput(String),
  #[error(transparent)]
  Transaction(#[from] TransactionError),
  #[error("simulation state access failed")]
  State(#[from] cfx_statedb::Error),
  #[error(transparent)]
  Execution(Box<SimulationFailure>),
  #[error("{0}")]
  Limit(String),
}

impl From<SimulationFailure> for SimulationError {
  fn from(error: SimulationFailure) -> Self {
    Self::Execution(Box::new(error))
  }
}

impl From<BalanceChangeError> for SimulationError {
  fn from(error: BalanceChangeError) -> Self {
    match error {
      BalanceChangeError::State(error) => Self::State(error),
      other => Self::Limit(other.to_string()),
    }
  }
}

/// Gas and Core storage-collateral limits estimated by a simulation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransactionEstimate {
  pub gas_limit: U256,
  pub storage_limit: u64,
}

/// Result returned by [`Simulation::create_access_list`].
#[derive(Debug)]
pub struct AccessListResult {
  pub access_list: AccessList,
  pub gas_used: U256,
  pub error: Option<SimulationFailure>,
}

enum ObservedOutcome {
  NotExecuted(SimulationFailure),
  Failed(ExecutionError, ObservedExecution),
  Finished(ObservedExecution),
}

/// Owns one private state for the entire operation; no outcome publishes it.
/// Multi-pass execution restores this state's prepared baseline between rounds.
pub struct Simulation<'a> {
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
  /// Executes the call and returns raw EVM return data.
  pub fn call(mut self) -> Result<Vec<u8>, SimulationError> {
    match self.context.evaluate(&self.transaction)? {
      EvaluationOutcome::Finished(result) => Ok(result.output),
      EvaluationOutcome::NotExecuted(failure) | EvaluationOutcome::Failed { failure, .. } => {
        Err(failure.into())
      }
    }
  }

  /// Estimates required gas limit and Core storage collateral limit.
  pub fn estimate(mut self) -> Result<TransactionEstimate, SimulationError> {
    match self.context.evaluate(&self.transaction)? {
      EvaluationOutcome::Finished(result) => Ok(result.estimate),
      EvaluationOutcome::NotExecuted(failure) | EvaluationOutcome::Failed { failure, .. } => {
        Err(failure.into())
      }
    }
  }

  /// Executes the transaction once under [`CallTreeCollector`] and returns the neutral
  /// frame tree together with total transaction gas used.
  pub fn trace_execution(mut self) -> Result<(ExecutionTrace, U256), SimulationError> {
    let outcome = self.context.execute_with_observer(
      &self.transaction,
      ChargeCollateral::EstimateSender,
      CallTreeCollector::new(),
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
  ) -> Result<ObservedOutcome, SimulationError> {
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
