// SPDX-License-Identifier: Apache-2.0

//! Prompt templates mirroring the README example prompts.
//!
//! A prompt reads nothing itself: it tells the assistant which tools to call.
//! Every argument is a string, because that is what MCP clients send.

use ibridge_core::{CalendarProvider, ContactsProvider, RemindersProvider};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::PromptMessage;
use rmcp::{prompt, prompt_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::handler::IbridgeServer;
use crate::mail_api::MailApi;

/// Whose mail to summarize, and how far back to look.
#[derive(Debug, Deserialize, JsonSchema)]
struct SummarizeRecentMailArgs {
    /// The sender to summarize mail from.
    sender: String,
    /// How many days back to look. Omit for recent mail.
    days: Option<String>,
}

/// Which message to answer, and the gist of the reply.
#[derive(Debug, Deserialize, JsonSchema)]
struct ReplyToMessageArgs {
    /// Who the message is from, or what it is about.
    message: String,
    /// The gist of the reply.
    reply: String,
}

/// Which stretch of the calendar to look at.
#[derive(Debug, Deserialize, JsonSchema)]
struct ReviewUpcomingWeekArgs {
    /// Which week to show. Omit for the coming week.
    week: Option<String>,
    /// A day to find free time on, such as Thursday afternoon.
    focus_day: Option<String>,
}

/// What to book, when, for how long, and with whom.
#[derive(Debug, Deserialize, JsonSchema)]
struct ScheduleEventWithGuestsArgs {
    /// The title of the event.
    title: String,
    /// The date, time, or range to find a free slot in.
    when: String,
    /// How long the event lasts, in minutes. Omit for one hour.
    duration_minutes: Option<String>,
    /// The guests' email addresses, separated by commas. Omit for no guests.
    guests: Option<String>,
}

/// Whose contact entry to look up.
#[derive(Debug, Deserialize, JsonSchema)]
struct LookUpContactArgs {
    /// The name of the contact.
    name: String,
}

/// Whose entry to change, which field, and the new value.
#[derive(Debug, Deserialize, JsonSchema)]
struct UpdateContactArgs {
    /// The name of the contact.
    name: String,
    /// What to change, such as work email or mobile number.
    field: String,
    /// The new email address or phone number.
    value: String,
}

#[expect(
    missing_docs,
    reason = "the prompt macro generates an undocumented public function per prompt"
)]
#[prompt_router(vis = "pub(crate)")]
impl<M, C, K> IbridgeServer<M, C, K>
where
    M: MailApi + Send + Sync + 'static,
    C: CalendarProvider + RemindersProvider + Send + Sync + 'static,
    K: ContactsProvider + Send + Sync + 'static,
{
    #[prompt(description = "Summarizes recent mail from one sender.")]
    fn summarize_recent_mail(
        &self,
        Parameters(args): Parameters<SummarizeRecentMailArgs>,
    ) -> Vec<PromptMessage> {
        Vec::new()
    }

    #[prompt(description = "Replies to a message, showing the draft before sending.")]
    fn reply_to_message(
        &self,
        Parameters(args): Parameters<ReplyToMessageArgs>,
    ) -> Vec<PromptMessage> {
        Vec::new()
    }

    #[prompt(description = "Shows one week of the calendar and the free time in it.")]
    fn review_upcoming_week(
        &self,
        Parameters(args): Parameters<ReviewUpcomingWeekArgs>,
    ) -> Vec<PromptMessage> {
        Vec::new()
    }

    #[prompt(description = "Finds a free slot and creates an event with guests.")]
    fn schedule_event_with_guests(
        &self,
        Parameters(args): Parameters<ScheduleEventWithGuestsArgs>,
    ) -> Vec<PromptMessage> {
        Vec::new()
    }

    #[prompt(description = "Looks up one contact.")]
    fn look_up_contact(
        &self,
        Parameters(args): Parameters<LookUpContactArgs>,
    ) -> Vec<PromptMessage> {
        Vec::new()
    }

    #[prompt(description = "Changes an email address or phone number of a contact.")]
    fn update_contact(
        &self,
        Parameters(args): Parameters<UpdateContactArgs>,
    ) -> Vec<PromptMessage> {
        Vec::new()
    }
}
