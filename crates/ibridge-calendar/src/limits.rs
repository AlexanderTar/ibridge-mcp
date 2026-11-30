// SPDX-License-Identifier: Apache-2.0

//! Per-account caps on the guests an event write can email.
//!
//! iCloud emails every guest of an event it saves. These caps bound how many
//! people one account can make it email, and how often.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ibridge_core::CoreError;

/// How many guests one event may have, and how many guest-adding writes an hour allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct GuestLimits {
    /// Guests allowed on one event.
    pub max_guests: usize,
    /// Guest-adding writes allowed in a rolling hour.
    pub max_writes_per_hour: usize,
}

impl Default for GuestLimits {
    fn default() -> Self {
        Self {
            max_guests: 50,
            max_writes_per_hour: 20,
        }
    }
}

#[derive(Debug)]
struct Slot {
    id: u64,
    at: tokio::time::Instant,
}

#[derive(Debug, Default)]
struct Window {
    next_id: u64,
    taken: Vec<Slot>,
}

/// Rolling hour of guest-adding writes for one account.
///
/// A host that rebuilds providers shares one window per account through
/// [`crate::CalDavProvider::with_window`], so the cap holds across them.
#[derive(Debug)]
pub struct GuestWindow {
    limits: GuestLimits,
    state: Mutex<Window>,
}

/// One reserved write. Drop releases it. [`Self::commit`] keeps it.
pub(crate) struct Reservation<'a> {
    window: &'a GuestWindow,
    id: u64,
    armed: bool,
}

impl GuestWindow {
    /// An empty window with `limits`.
    #[must_use]
    pub fn new(limits: GuestLimits) -> Self {
        Self {
            limits,
            state: Mutex::new(Window::default()),
        }
    }

    /// Nothing is inside the rolling hour, so the window can be forgotten.
    #[must_use]
    pub fn is_idle(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.taken.iter().all(|slot| slot.at.elapsed() >= HOUR)
    }

    /// Refuses a guest list over the per-event cap or a write past the hourly cap.
    ///
    /// A refusal is not reserved. The returned reservation holds a slot until it
    /// is committed or dropped, so a write that fails does not count. The clock is
    /// [`tokio::time::Instant`], so a paused test clock can move the window.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidInput`] when `guests` is over the cap, and
    /// [`CoreError::RateLimited`] when this hour is full.
    pub(crate) fn admit(&self, guests: usize) -> Result<Reservation<'_>, CoreError> {
        if guests > self.limits.max_guests {
            return Err(CoreError::InvalidInput(format!(
                "an event may have at most {} guests",
                self.limits.max_guests
            )));
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.taken.retain(|slot| slot.at.elapsed() < HOUR);
        if state.taken.len() >= self.limits.max_writes_per_hour {
            let retry_after = state
                .taken
                .first()
                .map(|oldest| HOUR.saturating_sub(oldest.at.elapsed()));
            return Err(CoreError::RateLimited { retry_after });
        }
        let id = state.next_id;
        state.next_id = state.next_id.wrapping_add(1);
        state.taken.push(Slot {
            id,
            at: tokio::time::Instant::now(),
        });
        Ok(Reservation {
            window: self,
            id,
            armed: true,
        })
    }

    fn release(&self, id: u64) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.taken.retain(|slot| slot.id != id);
    }
}

const HOUR: Duration = Duration::from_hours(1);

impl Reservation<'_> {
    /// Keeps the slot: the server accepted the write.
    pub(crate) fn commit(mut self) {
        self.armed = false;
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.window.release(self.id);
        }
    }
}
