// SPDX-License-Identifier: Apache-2.0

//! Prompt templates mirroring the README example prompts.
//!
//! A prompt reads nothing itself: it tells the assistant which tools to call.
//! Every argument is a string, because that is what MCP clients send.

use ibridge_core::{CalendarProvider, ContactsProvider, RemindersProvider};
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{ContentBlock, PromptMessage, Role};
use rmcp::{prompt, prompt_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::handler::IbridgeServer;
use crate::mail_api::MailApi;

/// Each prompt with every tool its message names. A server offers a prompt only when it
/// offers all of them, so read-only mode and a service that is off hide prompts as they hide
/// tools.
pub(crate) const PROMPT_TOOLS: &[(&str, &[&str])] = &[
    (
        "summarize_recent_mail",
        &["mail_search", "mail_get_message"],
    ),
    (
        "reply_to_message",
        &["mail_search", "mail_get_message", "mail_send"],
    ),
    (
        "review_upcoming_week",
        &["calendar_list_calendars", "calendar_list_events"],
    ),
    (
        "schedule_event_with_guests",
        &[
            "calendar_list_calendars",
            "calendar_list_events",
            "calendar_create_event",
        ],
    ),
    ("look_up_contact", &["contacts_search", "contacts_get"]),
    (
        "update_contact",
        &["contacts_search", "contacts_get", "contacts_update"],
    ),
];

/// Whose mail to summarize, and how far back to look.
#[derive(Debug, Deserialize, JsonSchema)]
struct SummarizeRecentMailArgs {
    /// The sender to summarize mail from.
    sender: String,
    /// How many days back to look. Omit for recent mail.
    days: Option<String>,
    /// The mailbox to look in. Omit to search the inbox.
    mailbox: Option<String>,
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
    /// The name of the calendar to look at. Omit for every calendar.
    calendar: Option<String>,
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
    /// The name of the calendar to book in. Omit to pick one.
    calendar: Option<String>,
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

impl SummarizeRecentMailArgs {
    fn text(&self) -> String {
        let window = self
            .days
            .as_ref()
            .map_or_else(String::new, |days| format!(" from the last {days} days"));
        let mailbox = self.mailbox.as_ref().map_or_else(String::new, |mailbox| {
            format!(" Search only the mailbox {mailbox}.")
        });
        format!(
            "Summarize the recent mail from {sender}{window}. Use mail_search to find the \
             messages and mail_get_message to read them, then give me a short summary.{mailbox}",
            sender = self.sender,
        )
    }
}

impl ReplyToMessageArgs {
    fn text(&self) -> String {
        format!(
            "Reply to this message: {message}. Use mail_search to find it and mail_get_message \
             to read it. Write a reply that says: {reply}. Show me the draft and wait for my \
             go-ahead, then send it with mail_send, setting reply_to_id to the id of the \
             message you are replying to.",
            message = self.message,
            reply = self.reply,
        )
    }
}

impl ReviewUpcomingWeekArgs {
    fn text(&self) -> String {
        let week = self.week.as_deref().unwrap_or("the coming week");
        let focus = self
            .focus_day
            .as_ref()
            .map_or_else(String::new, |day| format!(", especially on {day}"));
        let calendar = self.calendar.as_ref().map_or_else(String::new, |name| {
            format!(
                " Look only at the calendar named {name}: calendar_list_calendars gives its id."
            )
        });
        format!(
            "Show me what is on my calendar for {week}. Use calendar_list_events, then point \
             out the meetings and the free time{focus}.{calendar}"
        )
    }
}

impl ScheduleEventWithGuestsArgs {
    fn text(&self) -> String {
        let duration = self
            .duration_minutes
            .as_ref()
            .map_or_else(String::new, |minutes| {
                format!(", lasting {minutes} minutes")
            });
        let guests = self.guests.as_ref().map_or_else(String::new, |guests| {
            format!(
                ", with attendees set to these addresses: {guests}. iCloud emails each \
                     of them an invitation"
            )
        });
        let calendar = self.calendar.as_ref().map_or_else(String::new, |name| {
            format!(" Use the calendar named {name}.")
        });
        format!(
            "Create an event called {title}, at this time: {when}{duration}. Use \
             calendar_list_calendars to pick a calendar and calendar_list_events to check that \
             the slot is free, and suggest free slots if it is not. Then create it with \
             calendar_create_event{guests}.{calendar}",
            title = self.title,
            when = self.when,
        )
    }
}

impl LookUpContactArgs {
    fn text(&self) -> String {
        format!(
            "Look up {name} in my contacts. Use contacts_search to find the entry and \
             contacts_get to read it, then tell me the details.",
            name = self.name,
        )
    }
}

impl UpdateContactArgs {
    fn text(&self) -> String {
        format!(
            "In my contacts, change this for {name}: {field}. The new value is {value}. Use \
             contacts_search to find the contact and contacts_get to read the current entry, \
             then call contacts_update with its id and etag. contacts_update replaces the \
             whole list of emails or phones, so send the ones that stay as well.",
            name = self.name,
            field = self.field,
            value = self.value,
        )
    }
}

/// A prompt is one message from the user.
fn user_message(text: String) -> Vec<PromptMessage> {
    vec![PromptMessage::new(Role::User, ContentBlock::text(text))]
}

#[expect(
    missing_docs,
    reason = "the prompt macro generates an undocumented public function per prompt"
)]
#[expect(
    clippy::unused_self,
    reason = "the prompt router calls each prompt as a method"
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
        user_message(args.text())
    }

    #[prompt(description = "Replies to a message, showing the draft before sending.")]
    fn reply_to_message(
        &self,
        Parameters(args): Parameters<ReplyToMessageArgs>,
    ) -> Vec<PromptMessage> {
        user_message(args.text())
    }

    #[prompt(description = "Shows one week of the calendar and the free time in it.")]
    fn review_upcoming_week(
        &self,
        Parameters(args): Parameters<ReviewUpcomingWeekArgs>,
    ) -> Vec<PromptMessage> {
        user_message(args.text())
    }

    #[prompt(description = "Finds a free slot and creates an event with guests.")]
    fn schedule_event_with_guests(
        &self,
        Parameters(args): Parameters<ScheduleEventWithGuestsArgs>,
    ) -> Vec<PromptMessage> {
        user_message(args.text())
    }

    #[prompt(description = "Looks up one contact.")]
    fn look_up_contact(
        &self,
        Parameters(args): Parameters<LookUpContactArgs>,
    ) -> Vec<PromptMessage> {
        user_message(args.text())
    }

    #[prompt(description = "Changes an email address or phone number of a contact.")]
    fn update_contact(
        &self,
        Parameters(args): Parameters<UpdateContactArgs>,
    ) -> Vec<PromptMessage> {
        user_message(args.text())
    }
}
