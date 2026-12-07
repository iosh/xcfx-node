use std::time::{SystemTime, UNIX_EPOCH};

use thiserror::Error;

use super::ProductionEnvironment;

/// Timestamp input for one candidate. Failed candidates leave active controls unchanged.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum BlockTimestamp {
  #[default]
  Default,
  Exact(u64),
  /// Adds to the candidate's time offset, while preserving a pending exact timestamp.
  Increment(u64),
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub(crate) enum ProductionTimeError {
  #[error("next block timestamp {proposed} is lower than parent timestamp {parent}")]
  TimestampBeforeParent { proposed: u64, parent: u64 },
  #[error("block timestamp is outside the supported u64 range")]
  TimestampOutOfRange,
  #[error("time offset is outside the supported range")]
  TimeOffsetOutOfRange,
}

fn unix_time_seconds() -> i128 {
  match SystemTime::now().duration_since(UNIX_EPOCH) {
    Ok(elapsed) => i128::from(elapsed.as_secs()),
    Err(error) => {
      let elapsed = error.duration();
      let fractional_second = if elapsed.subsec_nanos() == 0 { 0 } else { 1 };
      -(i128::from(elapsed.as_secs()) + fractional_second)
    }
  }
}

pub(crate) fn current_unix_timestamp() -> u64 {
  SystemTime::now()
    .duration_since(UNIX_EPOCH)
    .map_or(0, |elapsed| elapsed.as_secs())
}

pub(super) fn offset_at_timestamp(timestamp: u64) -> i128 {
  i128::from(timestamp) - unix_time_seconds()
}

impl ProductionEnvironment {
  pub(crate) fn for_block(
    &self,
    timestamp: BlockTimestamp,
    parent_timestamp: u64,
  ) -> Result<Self, ProductionTimeError> {
    let mut next = *self;
    match timestamp {
      BlockTimestamp::Default => {}
      BlockTimestamp::Exact(timestamp) => {
        next.set_next_block_timestamp(timestamp, parent_timestamp)?;
      }
      BlockTimestamp::Increment(increment) if self.next_block_timestamp.is_none() => {
        next.time_offset = self
          .time_offset
          .checked_add(i128::from(increment))
          .ok_or(ProductionTimeError::TimeOffsetOutOfRange)?;
      }
      BlockTimestamp::Increment(_) => {}
    }
    Ok(next)
  }

  /// Returns the accumulated wall-clock offset; unrepresentable results do not change it.
  pub(crate) fn increase_time(&mut self, increment: u64) -> Result<i64, ProductionTimeError> {
    let offset = self
      .time_offset
      .checked_add(i128::from(increment))
      .ok_or(ProductionTimeError::TimeOffsetOutOfRange)?;
    let result = i64::try_from(offset).map_err(|_| ProductionTimeError::TimeOffsetOutOfRange)?;
    self.time_offset = offset;
    Ok(result)
  }

  pub(crate) fn set_next_block_timestamp(
    &mut self,
    timestamp: u64,
    parent_timestamp: u64,
  ) -> Result<(), ProductionTimeError> {
    if timestamp < parent_timestamp {
      return Err(ProductionTimeError::TimestampBeforeParent {
        proposed: timestamp,
        parent: parent_timestamp,
      });
    }
    self.next_block_timestamp = Some(timestamp);
    Ok(())
  }

  pub(crate) fn set_block_timestamp_interval(&mut self, interval: u64) {
    self.block_timestamp_interval = Some(interval);
  }

  pub(crate) fn remove_block_timestamp_interval(&mut self) -> bool {
    self.block_timestamp_interval.take().is_some()
  }

  /// Produces the time state to publish only after successful block execution.
  pub(super) fn prepare_timestamp(
    &self,
    parent_timestamp: u64,
  ) -> Result<(u64, Self), ProductionTimeError> {
    let mut next = *self;
    let timestamp = if let Some(timestamp) = self.next_block_timestamp {
      next.time_offset = offset_at_timestamp(timestamp);
      timestamp
    } else if let Some(interval) = self.block_timestamp_interval {
      parent_timestamp
        .checked_add(interval)
        .ok_or(ProductionTimeError::TimestampOutOfRange)?
    } else {
      let proposed = unix_time_seconds()
        .checked_add(self.time_offset)
        .ok_or(ProductionTimeError::TimestampOutOfRange)?;
      if proposed < i128::from(parent_timestamp) {
        parent_timestamp
          .checked_add(1)
          .ok_or(ProductionTimeError::TimestampOutOfRange)?
      } else {
        u64::try_from(proposed).map_err(|_| ProductionTimeError::TimestampOutOfRange)?
      }
    };
    next.next_block_timestamp = None;
    Ok((timestamp, next))
  }

  /// Checks a pending exact timestamp against a newly selected execution parent.
  pub(crate) fn validate_next_block_timestamp(
    &self,
    parent_timestamp: u64,
  ) -> Result<(), ProductionTimeError> {
    if let Some(proposed) = self.next_block_timestamp
      && proposed < parent_timestamp
    {
      return Err(ProductionTimeError::TimestampBeforeParent {
        proposed,
        parent: parent_timestamp,
      });
    }
    Ok(())
  }

  /// Anchors an explicitly supplied block time, retaining the persistent interval.
  pub(crate) fn at_timestamp(&self, timestamp: u64) -> Self {
    let mut next = *self;
    next.time_offset = offset_at_timestamp(timestamp);
    next.next_block_timestamp = None;
    next
  }
}
