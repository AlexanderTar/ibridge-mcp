// SPDX-License-Identifier: Apache-2.0

//! One-time download links for large attachments, offered by the hosted server.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use ibridge_core::MessageId;

/// A link that sends one file in one request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadLink {
    /// The full `https` URL. It is a bearer credential for the file.
    pub url: String,
    /// How long the link works.
    pub expires_in: Duration,
}

/// What [`DownloadOffers::offer`] returns.
pub type OfferFuture<'a> = Pin<Box<dyn Future<Output = Option<DownloadLink>> + Send + 'a>>;

/// Mints download links. Only the hosted server has one: a local server saves files to disk.
pub trait DownloadOffers: Send + Sync {
    /// A link for `part` of message `id`, or `None` when none can be made. A refusal is not
    /// an error: the caller still has the pages.
    fn offer<'a>(&'a self, id: &'a MessageId, part: &'a str) -> OfferFuture<'a>;
}
