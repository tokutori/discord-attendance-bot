//! Concurrency control for monthly exports (#69).
//!
//! One export renders up to ten files, PDF and Excel rendering
//! included, so unbounded concurrent exports would multiply CPU and
//! memory use and the traffic towards Discord. At most
//! [`MAX_CONCURRENT_EXPORTS`] exports run at once in this process,
//! and at most one per user.
//!
//! Rejection is immediate rather than queued: an export command
//! waits on an interaction whose follow-up window is finite, so a
//! queued request could expire before it even started. The caller
//! tells the user why and lets them retry.

use std::collections::HashSet;

/// Maximum number of exports running at the same time in this
/// process. Files are generated and sent one at a time within an
/// export, so this also bounds the memory multiplier.
pub const MAX_CONCURRENT_EXPORTS: usize = 2;

/// Why an export was not started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reject {
    /// The same user already has an export running.
    AlreadyRunningForUser,
    /// Other users' exports occupy every slot.
    CapacityReached,
}

#[derive(Debug)]
pub struct ExportControl {
    slots: tokio::sync::Semaphore,
    active_users: std::sync::Mutex<HashSet<i64>>,
}

impl ExportControl {
    pub fn new() -> Self {
        Self::with_capacity(MAX_CONCURRENT_EXPORTS)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self {
            slots: tokio::sync::Semaphore::new(capacity),
            active_users: std::sync::Mutex::new(HashSet::new()),
        }
    }

    /// Tries to start an export for `user_id`. On success the returned
    /// permit holds the slot and the per-user claim until dropped,
    /// including on error and panic paths.
    pub fn try_acquire(&self, user_id: i64) -> Result<ExportPermit<'_>, Reject> {
        {
            let users = self
                .active_users
                .lock()
                .map_err(|_| Reject::AlreadyRunningForUser)?;
            if users.contains(&user_id) {
                return Err(Reject::AlreadyRunningForUser);
            }
        }
        let slot = self
            .slots
            .try_acquire()
            .map_err(|_| Reject::CapacityReached)?;
        let mut users = self
            .active_users
            .lock()
            .map_err(|_| Reject::AlreadyRunningForUser)?;
        if !users.insert(user_id) {
            return Err(Reject::AlreadyRunningForUser);
        }
        Ok(ExportPermit {
            _slot: slot,
            control: self,
            user_id,
        })
    }
}

impl Default for ExportControl {
    fn default() -> Self {
        Self::new()
    }
}

/// RAII guard for one running export; see [`ExportControl::try_acquire`].
#[derive(Debug)]
pub struct ExportPermit<'a> {
    _slot: tokio::sync::SemaphorePermit<'a>,
    control: &'a ExportControl,
    user_id: i64,
}

impl Drop for ExportPermit<'_> {
    fn drop(&mut self) {
        if let Ok(mut users) = self.control.active_users.lock() {
            users.remove(&self.user_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_user_cannot_run_two_exports_at_once() {
        let control = ExportControl::new();
        let first = control.try_acquire(7).unwrap();
        assert_eq!(
            control.try_acquire(7).unwrap_err(),
            Reject::AlreadyRunningForUser
        );
        drop(first);
        assert!(control.try_acquire(7).is_ok());
    }

    #[test]
    fn capacity_is_shared_across_users_and_released_on_drop() {
        let control = ExportControl::with_capacity(2);
        let first = control.try_acquire(1).unwrap();
        let _second = control.try_acquire(2).unwrap();
        assert_eq!(control.try_acquire(3).unwrap_err(), Reject::CapacityReached);
        drop(first);
        assert!(control.try_acquire(3).is_ok());
    }
}
