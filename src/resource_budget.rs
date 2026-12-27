//! Process-local resource limits shared by independently owned workers.

// Rust guideline compliant 2026-10-07
use std::io;

/// Bounds resources whose cleanup can outlive their mounted application.
///
/// Clones share one budget. A permit remains charged until its owner drops it,
/// allowing an asynchronous worker to retain capacity after its GUI pane closes.
#[derive(Clone, Debug)]
pub struct ResourceBudget {
    state: std::sync::Arc<BudgetState>,
}
#[derive(Debug)]
struct BudgetState {
    limit: usize,
    used: std::sync::atomic::AtomicUsize,
}

/// Holds reserved resource units until actual cleanup has finished.
#[derive(Debug)]
pub struct ResourcePermit {
    budget: ResourceBudget,
    amount: usize,
}
impl ResourceBudget {
    /// Creates a shared budget; zero capacity disables admission.
    pub fn new(limit: usize) -> Self {
        Self {
            state: std::sync::Arc::new(BudgetState {
                limit,
                used: std::sync::atomic::AtomicUsize::new(0),
            }),
        }
    }
    /// Acquires one slot without waiting on the GUI thread.
    ///
    /// # Errors
    /// Returns `WouldBlock` while all resource slots are held.
    pub fn try_acquire(&self) -> io::Result<ResourcePermit> {
        self.try_acquire_many(1)
    }
    /// Reserves multiple units, such as bytes retained by a queued payload.
    ///
    /// # Errors
    /// Returns `InvalidInput` for zero units and `WouldBlock` for capacity or arithmetic overflow.
    pub fn try_acquire_many(&self, amount: usize) -> io::Result<ResourcePermit> {
        use std::sync::atomic::Ordering;
        if amount == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "resource amount must be nonzero",
            ));
        }
        self.state
            .used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(amount)
                    .filter(|next| *next <= self.state.limit)
            })
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "application resource limit reached",
                )
            })?;
        Ok(ResourcePermit {
            budget: self.clone(),
            amount,
        })
    }
    /// Checks whether an acquisition of this size would currently succeed.
    ///
    /// Another holder can take the capacity first; only an acquired permit is a
    /// guarantee.
    #[cfg(any(feature = "vector-video", feature = "vector-audio"))]
    pub(crate) fn available(&self, amount: usize) -> bool {
        self.used()
            .checked_add(amount)
            .is_some_and(|next| next <= self.state.limit)
    }
    /// Returns the number of units currently held, including pending cleanup.
    pub fn used(&self) -> usize {
        self.state.used.load(std::sync::atomic::Ordering::Acquire)
    }
}
impl Drop for ResourcePermit {
    fn drop(&mut self) {
        self.budget
            .state
            .used
            .fetch_sub(self.amount, std::sync::atomic::Ordering::Release);
    }
}
