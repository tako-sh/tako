//! Limits the encoded size and buffered memory of SQL responses.

use std::sync::Arc;

/// Bounds the encoded size of one response and, when the response shares a
/// host's buffer budget, reserves its bytes there as they are charged.
pub(crate) struct Budget {
    remaining: usize,
    shared: Option<Shared>,
}

/// Bytes reserved from a host's buffer budget for one response.
struct Shared {
    semaphore: Arc<tokio::sync::Semaphore>,
    held: Option<tokio::sync::OwnedSemaphorePermit>,
    /// Reserved but not yet charged.
    spare: usize,
    exhausted: bool,
}

/// Bytes reserved from the host at a time, so small rows do not each take
/// the semaphore.
const SHARED_CHUNK: usize = 64 * 1024;

impl Budget {
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            shared: None,
        }
    }

    /// A budget whose charges also reserve bytes from `semaphore`, without
    /// waiting: a charge fails when the host has no bytes left.
    pub(crate) fn shared(limit: usize, semaphore: Arc<tokio::sync::Semaphore>) -> Self {
        Self {
            remaining: limit,
            shared: Some(Shared {
                semaphore,
                held: None,
                spare: 0,
                exhausted: false,
            }),
        }
    }

    pub(crate) fn charge(&mut self, bytes: usize) -> bool {
        let Some(remaining) = self.remaining.checked_sub(bytes) else {
            return false;
        };
        if let Some(shared) = &mut self.shared
            && !shared.reserve(bytes)
        {
            return false;
        }
        self.remaining = remaining;
        true
    }

    /// Charges only this response's own limit, for results that must be
    /// returned although the host has no bytes left.
    pub(crate) fn charge_unshared(&mut self, bytes: usize) -> bool {
        let Some(remaining) = self.remaining.checked_sub(bytes) else {
            return false;
        };
        self.remaining = remaining;
        true
    }

    /// A charge failed because the host had no bytes left, rather than
    /// because this response reached its own limit.
    pub(crate) fn host_exhausted(&self) -> bool {
        self.shared.as_ref().is_some_and(|shared| shared.exhausted)
    }

    /// The bytes reserved from the host for what was charged. Holding the
    /// permit keeps them reserved, until the response has been sent.
    pub(crate) fn into_reservation(self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        let mut shared = self.shared?;
        let mut held = shared.held.take()?;
        // Return what was reserved ahead but never charged.
        if shared.spare > 0 {
            drop(held.split(shared.spare));
        }
        Some(held)
    }
}

impl Shared {
    fn reserve(&mut self, bytes: usize) -> bool {
        if self.exhausted {
            return false;
        }
        if let Some(spare) = self.spare.checked_sub(bytes) {
            self.spare = spare;
            return true;
        }
        let need = bytes - self.spare;
        // Ask for a chunk, and settle for exactly what is needed.
        let permit = [need.max(SHARED_CHUNK), need]
            .into_iter()
            .filter_map(|ask| u32::try_from(ask).ok().map(|n| (ask, n)))
            .find_map(|(ask, n)| {
                self.semaphore
                    .clone()
                    .try_acquire_many_owned(n)
                    .ok()
                    .map(|permit| (ask, permit))
            });
        let Some((ask, permit)) = permit else {
            self.exhausted = true;
            return false;
        };
        match &mut self.held {
            Some(held) => held.merge(permit),
            None => self.held = Some(permit),
        }
        self.spare = ask - need;
        true
    }
}

/// The JSON size of one column: an upper bound for its fixed fields, and the
/// exact length of its name and declared type.
pub(crate) fn col_size(name: Option<&str>, decltype: Option<&str>) -> usize {
    let text = |text: Option<&str>| text.map_or(4, escaped_len) + 2;
    32 + text(name) + text(decltype)
}

/// Length of `text` as a JSON string body: quotes and backslashes take two
/// bytes, control characters two or six.
pub(crate) fn escaped_len(text: &str) -> usize {
    text.len()
        + text
            .bytes()
            .map(|byte| match byte {
                b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 1,
                0x00..=0x1f => 5,
                _ => 0,
            })
            .sum::<usize>()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_budgets_reserve_what_they_charge_from_the_host() {
        let host = Arc::new(tokio::sync::Semaphore::new(100_000));
        let mut budget = Budget::shared(usize::MAX, host.clone());
        assert!(budget.charge(10));
        assert!(budget.charge(70_000));
        assert!(!budget.charge(40_000), "the host has no room left");
        assert!(budget.host_exhausted());
        // What was charged stays reserved; nothing more.
        let reservation = budget.into_reservation().unwrap();
        assert_eq!(reservation.num_permits(), 70_010);
        assert_eq!(host.available_permits(), 100_000 - 70_010);
        drop(reservation);
        assert_eq!(host.available_permits(), 100_000);
        // A response's own limit applies first, and is not the host's fault.
        let mut budget = Budget::shared(100, host.clone());
        assert!(!budget.charge(101));
        assert!(!budget.host_exhausted());
        assert!(budget.charge(100));
        drop(budget);
        assert_eq!(host.available_permits(), 100_000, "dropping releases");
    }
}
