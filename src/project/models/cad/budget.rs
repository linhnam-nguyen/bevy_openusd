use anyhow::{Result, ensure};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

// Application-level admission, not a filesystem quota. The lease stays owned
// during publication and cleanup, including after removal from the queue.
pub(super) const CAPACITY: u64 = 128 * 1024_u64.pow(3);

/// Shared application-level reservation pool enforcing a fixed byte capacity.
/// Not a filesystem quota.
pub(super) struct BudgetPool {
    capacity: u64,
    reserved: AtomicU64,
}

impl BudgetPool {
    pub(super) fn new(capacity: u64) -> Arc<Self> {
        Arc::new(Self {
            capacity,
            reserved: AtomicU64::new(0),
        })
    }

    pub(super) fn production() -> &'static Arc<Self> {
        static PRODUCTION: OnceLock<Arc<BudgetPool>> = OnceLock::new();
        PRODUCTION.get_or_init(|| Self::new(CAPACITY))
    }

    pub(super) fn reserve(self: &Arc<Self>, bytes: u64) -> Result<WorkspaceBudget> {
        ensure!(bytes > 0, "empty workspace budget");
        self.reserved
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                current
                    .checked_add(bytes)
                    .filter(|total| *total <= self.capacity)
            })
            .map_err(|_| anyhow::anyhow!("CAD workspace budget exhausted"))?;
        Ok(WorkspaceBudget {
            pool: Arc::clone(self),
            bytes,
        })
    }
}

/// Validate that combined input and output budgets are nonzero, do not
/// overflow, and fit within the shared workspace admission capacity.
pub(super) fn checked_reservation_bytes(
    max_input_bytes: u64,
    max_output_bytes: u64,
) -> Result<u64> {
    ensure!(
        max_input_bytes > 0 && max_output_bytes > 0,
        "CAD input and output budgets must be nonzero"
    );
    let total = max_input_bytes
        .checked_add(max_output_bytes)
        .ok_or_else(|| anyhow::anyhow!("CAD workspace budget overflow"))?;
    ensure!(
        total <= CAPACITY,
        "combined CAD input and output budgets exceed workspace capacity"
    );
    Ok(total)
}

pub(super) struct WorkspaceBudget {
    pool: Arc<BudgetPool>,
    bytes: u64,
}

impl WorkspaceBudget {
    pub(super) fn reserve(bytes: u64) -> Result<Self> {
        BudgetPool::production().reserve(bytes)
    }

    pub(super) fn shrink(&mut self, bytes: u64) {
        if bytes < self.bytes {
            self.pool
                .reserved
                .fetch_sub(self.bytes - bytes, Ordering::AcqRel);
            self.bytes = bytes;
        }
    }
}

impl Drop for WorkspaceBudget {
    fn drop(&mut self) {
        self.pool.reserved.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
