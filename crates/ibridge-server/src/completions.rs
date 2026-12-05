// SPDX-License-Identifier: Apache-2.0

//! Suggestions for the prompt arguments that name a contact, a calendar or a mailbox.
//!
//! Suggesting never fails: an unknown prompt or argument, a service that is off and an error
//! from iCloud all give no suggestions. Neither what was typed nor what is suggested is
//! logged. What was read is used again for a minute, so typing on does not read iCloud per key.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use ibridge_core::{
    CalendarProvider, ContactQuery, ContactsProvider, CoreError, RemindersProvider,
};
use rmcp::model::{CompleteRequestParams, CompletionInfo, ErrorData, Reference};
use tokio::time::Instant;

use crate::handler::IbridgeServer;
use crate::mail_api::MailApi;
use crate::sanitize::strip_hidden;

/// How long names read from iCloud are used again, and a failed read is not retried.
const TTL: Duration = Duration::from_secs(60);
/// The most reads kept at once. A caller picks what is searched for, so this is bounded.
const MAX_READS: usize = 32;
/// The most contacts one search returns.
const SEARCH_LIMIT: u32 = 100;

/// What an argument names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Naming {
    Contact,
    Calendar,
    Mailbox,
}

impl Naming {
    /// The tool that reads the same names. Without it there is nothing to suggest.
    const fn tool(self) -> &'static str {
        match self {
            Self::Contact => "contacts_search",
            Self::Calendar => "calendar_list_calendars",
            Self::Mailbox => "mail_list_mailboxes",
        }
    }
}

/// Each prompt argument that gets suggestions, and what it names.
const COMPLETABLE: &[(&str, &str, Naming)] = &[
    ("look_up_contact", "name", Naming::Contact),
    ("review_upcoming_week", "calendar", Naming::Calendar),
    ("schedule_event_with_guests", "calendar", Naming::Calendar),
    ("summarize_recent_mail", "mailbox", Naming::Mailbox),
    ("summarize_recent_mail", "sender", Naming::Contact),
    ("update_contact", "name", Naming::Contact),
];

/// Names read from iCloud.
#[derive(Debug, Clone)]
struct Names {
    all: Vec<String>,
    /// Nothing was left out, so a longer search can be answered from these.
    whole: bool,
}

/// A read iCloud did not answer.
#[derive(Debug, Clone, Copy)]
struct Failed;

#[derive(Debug)]
struct Read {
    at: Instant,
    naming: Naming,
    /// What contacts were searched for, in lowercase. Empty for a full list.
    search: String,
    names: Result<Names, Failed>,
}

/// The reads of the last [`TTL`], for one server and so for one account.
// ponytail: keystrokes that arrive while a read is running start their own. Share the
// running read if clients turn out not to wait between keys.
#[derive(Debug, Default)]
pub(crate) struct RecentNames(Mutex<Vec<Read>>);

impl RecentNames {
    /// The kept read that answers `search`. A failed one answers every search of its kind.
    fn find(&self, naming: Naming, search: &str) -> Option<Result<Names, Failed>> {
        let mut reads = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        reads.retain(|read| read.at.elapsed() < TTL);
        reads
            .iter()
            .filter(|read| read.naming == naming)
            .find(|read| match &read.names {
                Err(Failed) => true,
                Ok(names) => {
                    read.search == search || (names.whole && search.starts_with(&read.search))
                }
            })
            .map(|read| read.names.clone())
    }

    fn keep(&self, naming: Naming, search: String, names: Result<Names, Failed>) {
        let mut reads = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if reads.len() >= MAX_READS {
            reads.remove(0);
        }
        reads.push(Read {
            at: Instant::now(),
            naming,
            search,
            names,
        });
    }
}

impl<M, C, K> IbridgeServer<M, C, K>
where
    M: MailApi + Send + Sync + 'static,
    C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    K: ContactsProvider + Send + Sync + 'static,
{
    /// The suggestions for one argument of an offered prompt.
    pub(crate) async fn suggestions(
        &self,
        request: &CompleteRequestParams,
    ) -> Result<CompletionInfo, ErrorData> {
        let nothing = CompletionInfo::default();
        let Reference::Prompt(asked) = &request.r#ref else {
            return Ok(nothing);
        };
        let Some(&(prompt, argument, naming)) = COMPLETABLE.iter().find(|(prompt, argument, _)| {
            *prompt == asked.name && *argument == request.argument.name
        }) else {
            return Ok(nothing);
        };
        if !self.offers_prompt(prompt) || !self.offers_tool(naming.tool()) {
            return Ok(nothing);
        }
        let typed = request.argument.value.to_lowercase();
        let search = match naming {
            // iCloud has no list of every contact here: a search needs something to find.
            Naming::Contact if typed.trim().is_empty() => return Ok(nothing),
            Naming::Contact => typed.as_str(),
            Naming::Calendar | Naming::Mailbox => "",
        };
        let names = if let Some(kept) = self.recent.find(naming, search) {
            kept
        } else {
            let _permit = self.permit().await?;
            let read = self.read_names(naming, search).await.map_err(|error| {
                self.log_completion_failure(prompt, argument, &error);
                Failed
            });
            self.recent.keep(naming, search.to_owned(), read.clone());
            read
        };
        Ok(names.map_or(nothing, |names| starting_with(names, &typed)))
    }

    async fn read_names(&self, naming: Naming, search: &str) -> Result<Names, CoreError> {
        Ok(match naming {
            Naming::Contact => {
                let query = ContactQuery {
                    text: search.to_owned(),
                    limit: SEARCH_LIMIT,
                    include_groups: false,
                };
                let found = self.contacts.search(&query).await?.contacts;
                Names {
                    whole: u32::try_from(found.len()).is_ok_and(|count| count < SEARCH_LIMIT),
                    all: found
                        .iter()
                        .map(|contact| strip_hidden(&contact.full_name))
                        .collect(),
                }
            }
            Naming::Calendar => Names {
                all: self
                    .calendar
                    .list_calendars()
                    .await?
                    .iter()
                    .filter(|calendar| calendar.holds_events)
                    .map(|calendar| strip_hidden(&calendar.name))
                    .collect(),
                whole: true,
            },
            Naming::Mailbox => Names {
                all: self
                    .mail
                    .list_mailboxes()
                    .await?
                    .iter()
                    .map(|mailbox| mailbox.path.as_str().to_owned())
                    .collect(),
                whole: true,
            },
        })
    }
}

/// The names that start with `typed` (already lowercase), each once, at most
/// [`CompletionInfo::MAX_VALUES`] of them.
fn starting_with(names: Names, typed: &str) -> CompletionInfo {
    let mut seen = HashSet::new();
    let mut values: Vec<String> = names
        .all
        .into_iter()
        .filter(|name| !name.is_empty() && name.to_lowercase().starts_with(typed))
        .filter(|name| seen.insert(name.clone()))
        .collect();
    let more = !names.whole || values.len() > CompletionInfo::MAX_VALUES;
    values.truncate(CompletionInfo::MAX_VALUES);
    let mut info = CompletionInfo::default();
    info.values = values;
    info.has_more = more.then_some(true);
    info
}
