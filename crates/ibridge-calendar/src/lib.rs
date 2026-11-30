// SPDX-License-Identifier: Apache-2.0

//! Calendar and reminders providers over `CalDAV`.

mod collections;
mod events;
mod guests;
mod ical;
mod limits;
mod recurrence;
mod reminders;
#[cfg(test)]
mod replay;
#[cfg(test)]
mod test_support;

#[cfg(test)]
mod integration;

use std::sync::Arc;

use ibridge_dav::DavClient;

pub use limits::{GuestLimits, GuestWindow};

/// iCloud calendars and reminders through one `CalDAV` client.
#[derive(Debug)]
pub struct CalDavProvider {
    client: DavClient,
    guests: Arc<GuestWindow>,
}

impl CalDavProvider {
    /// Wraps a signed-in `CalDAV` client. Guest caps are [`GuestLimits::default`]:
    /// 50 guests an event, 20 guest-adding writes an hour.
    #[must_use]
    pub fn new(client: DavClient) -> Self {
        Self::with_window(client, Arc::new(GuestWindow::new(GuestLimits::default())))
    }

    /// Wraps `client` and counts guest-adding writes in `guests`, which a host
    /// that rebuilds providers shares so one account keeps one cap.
    #[must_use]
    pub const fn with_window(client: DavClient, guests: Arc<GuestWindow>) -> Self {
        Self { client, guests }
    }
}
