// SPDX-License-Identifier: Apache-2.0

//! `completion/complete` for the prompt arguments that name a contact, a calendar or a
//! mailbox. A real client talks to the server through an in-memory transport.

mod capture;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use ibridge_core::{
    AppleId, Calendar, CalendarProvider, CompletedFilter, Contact, ContactDraft, ContactList,
    ContactQuery, ContactUpdate, ContactsProvider, CoreError, Created, Draft, ETag, Event,
    EventDraft, EventList, EventQuery, FlagChange, GroupChange, MailSearch, Mailbox, MailboxPath,
    MailboxRole, MessageId, Reminder, ReminderDraft, ReminderList, ReminderPage, RemindersProvider,
    ResourcePath, UpdateScope,
};
use ibridge_server::{
    AccountSnapshot, IbridgeServer, MailApi, MailBody, MailDest, MailHitPage, MailPart, SentMail,
    ServiceStatus,
};
use rmcp::model::{ArgumentInfo, CompleteRequestParams, CompletionInfo, Reference};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use tracing_subscriber::layer::SubscriberExt as _;

use crate::capture::Capture;

/// One account's mailboxes, calendars and contacts, and how often each was read.
#[derive(Default)]
struct World {
    mailboxes: Vec<String>,
    /// `(name, holds events)`.
    calendars: Vec<(String, bool)>,
    /// `(name, is a group)`.
    contacts: Vec<(String, bool)>,
    /// Every read fails with this.
    failure: Option<CoreError>,
    mailbox_reads: AtomicUsize,
    calendar_reads: AtomicUsize,
    searches: Mutex<Vec<String>>,
}

impl World {
    fn seeded() -> Self {
        let owned = |names: &[(&str, bool)]| {
            names
                .iter()
                .map(|(name, flag)| ((*name).to_owned(), *flag))
                .collect()
        };
        Self {
            mailboxes: ["INBOX", "Sent Messages", "Projects/Taxes"]
                .map(str::to_owned)
                .to_vec(),
            calendars: owned(&[
                ("Work", true),
                ("Home", true),
                ("Chores", false),
                ("Workouts", true),
            ]),
            contacts: owned(&[
                ("Ada Lovelace", false),
                ("Adam Smith", false),
                ("Admins", true),
                ("Grace Hopper", false),
                ("Grace Hopper", false),
            ]),
            ..Self::default()
        }
    }

    fn failing() -> Self {
        Self {
            failure: Some(CoreError::Protocol("server-text-from-icloud".to_owned())),
            ..Self::seeded()
        }
    }

    fn searched(&self) -> Vec<String> {
        self.searches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn check(&self) -> Result<(), CoreError> {
        self.failure.clone().map_or(Ok(()), Err)
    }
}

fn unused<T>() -> Result<T, CoreError> {
    Err(CoreError::Unsupported("unused"))
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the fake answers without waiting"
)]
impl MailApi for World {
    async fn list_mailboxes(&self) -> Result<Vec<Mailbox>, CoreError> {
        self.mailbox_reads.fetch_add(1, Ordering::SeqCst);
        self.check()?;
        Ok(self
            .mailboxes
            .iter()
            .map(|path| Mailbox {
                path: MailboxPath::try_from(path.as_str()).expect("mailbox path"),
                role: MailboxRole::Other,
                total: 0,
                unread: 0,
            })
            .collect())
    }
    async fn search(&self, _query: &MailSearch) -> Result<MailHitPage, CoreError> {
        unused()
    }
    async fn get_message(&self, _id: &MessageId, _offset: usize) -> Result<MailBody, CoreError> {
        unused()
    }
    async fn get_attachment(
        &self,
        _id: &MessageId,
        _part: &str,
        _offset: usize,
        _read: ibridge_core::AttachmentRead,
    ) -> Result<MailPart, CoreError> {
        unused()
    }
    async fn create_draft(&self, _draft: &Draft) -> Result<MessageId, CoreError> {
        unused()
    }
    async fn send(&self, _draft: &Draft) -> Result<SentMail, CoreError> {
        unused()
    }
    async fn move_message(
        &self,
        _id: &MessageId,
        _destination: &MailDest,
    ) -> Result<(), CoreError> {
        unused()
    }
    async fn set_flags(&self, _id: &MessageId, _flags: &FlagChange) -> Result<(), CoreError> {
        unused()
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the fake answers without waiting"
)]
impl CalendarProvider for World {
    async fn list_calendars(&self) -> Result<Vec<Calendar>, CoreError> {
        self.calendar_reads.fetch_add(1, Ordering::SeqCst);
        self.check()?;
        Ok(self
            .calendars
            .iter()
            .enumerate()
            .map(|(index, (name, holds_events))| Calendar {
                path: ResourcePath::try_from(format!("cal{index}").as_str()).expect("path"),
                name: name.clone(),
                holds_events: *holds_events,
                holds_tasks: !holds_events,
            })
            .collect())
    }
    async fn list_events(&self, _query: &EventQuery) -> Result<EventList, CoreError> {
        unused()
    }
    async fn get_event(&self, _path: &ResourcePath) -> Result<Event, CoreError> {
        unused()
    }
    async fn create_event(
        &self,
        _calendar: &ResourcePath,
        _draft: &EventDraft,
    ) -> Result<Created, CoreError> {
        unused()
    }
    async fn update_event(
        &self,
        _path: &ResourcePath,
        _etag: &ETag,
        _draft: &EventDraft,
        _scope: &UpdateScope,
    ) -> Result<ETag, CoreError> {
        unused()
    }
    async fn delete_event(&self, _path: &ResourcePath, _etag: &ETag) -> Result<(), CoreError> {
        unused()
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the fake answers without waiting"
)]
impl RemindersProvider for World {
    async fn list_lists(&self) -> Result<Vec<ReminderList>, CoreError> {
        unused()
    }
    async fn list(
        &self,
        _list: Option<&ResourcePath>,
        _completed: CompletedFilter,
    ) -> Result<ReminderPage, CoreError> {
        unused()
    }
    async fn get(&self, _path: &ResourcePath) -> Result<Reminder, CoreError> {
        unused()
    }
    async fn create(
        &self,
        _list: &ResourcePath,
        _draft: &ReminderDraft,
    ) -> Result<Created, CoreError> {
        unused()
    }
    async fn update(
        &self,
        _path: &ResourcePath,
        _etag: &ETag,
        _draft: &ReminderDraft,
    ) -> Result<ETag, CoreError> {
        unused()
    }
    async fn delete(&self, _path: &ResourcePath, _etag: &ETag) -> Result<(), CoreError> {
        unused()
    }
}

#[expect(
    clippy::unused_async_trait_impl,
    reason = "the fake answers without waiting"
)]
impl ContactsProvider for World {
    // Like the real search: a case-insensitive substring of the name, in name order, cut at
    // the limit.
    async fn search(&self, query: &ContactQuery) -> Result<ContactList, CoreError> {
        self.searches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(query.text.clone());
        self.check()?;
        let wanted = query.text.to_lowercase();
        let mut names: Vec<&(String, bool)> = self
            .contacts
            .iter()
            .filter(|(name, group)| {
                (query.include_groups || !group) && name.to_lowercase().contains(&wanted)
            })
            .collect();
        names.sort_by_key(|(name, _)| name.to_lowercase());
        Ok(ContactList {
            contacts: names
                .into_iter()
                .take(usize::try_from(query.limit).expect("limit"))
                .map(|(name, is_group)| Contact {
                    path: ResourcePath::try_from("card/one.vcf").expect("path"),
                    etag: ETag::try_from("\"1\"").expect("etag"),
                    full_name: name.clone(),
                    emails: Vec::new(),
                    phones: Vec::new(),
                    organization: None,
                    note: None,
                    is_group: *is_group,
                    groups: Vec::new(),
                })
                .collect(),
            warnings: 0,
        })
    }
    async fn get(&self, _path: &ResourcePath) -> Result<Contact, CoreError> {
        unused()
    }
    async fn create(&self, _draft: &ContactDraft) -> Result<Created, CoreError> {
        unused()
    }
    async fn update(
        &self,
        _path: &ResourcePath,
        _etag: &ETag,
        _update: &ContactUpdate,
    ) -> Result<ETag, CoreError> {
        unused()
    }
    async fn delete(&self, _path: &ResourcePath, _etag: &ETag) -> Result<(), CoreError> {
        unused()
    }
    async fn set_group_membership(
        &self,
        _group: &ResourcePath,
        _contact: &ResourcePath,
        _change: GroupChange,
    ) -> Result<(), CoreError> {
        unused()
    }
}

type Server = IbridgeServer<World, World, World>;
type Client = RunningService<RoleClient, ()>;

fn account() -> AccountSnapshot {
    AccountSnapshot {
        apple_id: AppleId::try_from("ada@icloud.com").expect("apple id"),
        mail: ServiceStatus::On,
        calendar: ServiceStatus::On,
        contacts: ServiceStatus::On,
    }
}

fn server(world: &Arc<World>) -> Server {
    IbridgeServer::read_write(account(), Arc::clone(world))
        .with_calendar(Arc::clone(world))
        .with_contacts(Arc::clone(world))
}

async fn connect(server: Server) -> Client {
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let running = server.serve(server_io).await.expect("server starts");
        let _quit = running.waiting().await;
    });
    ().serve(client_io).await.expect("client starts")
}

async fn complete(client: &Client, prompt: &str, argument: &str, typed: &str) -> CompletionInfo {
    client
        .complete(CompleteRequestParams::new(
            Reference::for_prompt(prompt),
            ArgumentInfo::new(argument, typed),
        ))
        .await
        .unwrap_or_else(|error| panic!("complete {prompt} {argument}: {error}"))
        .completion
}

#[tokio::test]
async fn initialize_offers_completions() {
    let client = connect(server(&Arc::new(World::seeded()))).await;
    let capabilities = &client.peer_info().expect("initialized").capabilities;
    assert!(capabilities.completions.is_some(), "{capabilities:?}");
}

#[tokio::test]
async fn each_naming_argument_suggests_the_names_that_start_with_what_was_typed() {
    let client = connect(server(&Arc::new(World::seeded()))).await;
    let cases: [(&str, &str, &str, &[&str]); 11] = [
        (
            "summarize_recent_mail",
            "sender",
            "ad",
            &["Ada Lovelace", "Adam Smith"],
        ),
        ("look_up_contact", "name", "GRACE", &["Grace Hopper"]),
        ("update_contact", "name", "ada ", &["Ada Lovelace"]),
        // The search finds it inside the name; only a start counts.
        ("look_up_contact", "name", "love", &[]),
        // A search needs something to search for.
        ("look_up_contact", "name", "", &[]),
        ("summarize_recent_mail", "mailbox", "se", &["Sent Messages"]),
        (
            "summarize_recent_mail",
            "mailbox",
            "projects/",
            &["Projects/Taxes"],
        ),
        (
            "summarize_recent_mail",
            "mailbox",
            "",
            &["INBOX", "Sent Messages", "Projects/Taxes"],
        ),
        (
            "review_upcoming_week",
            "calendar",
            "wo",
            &["Work", "Workouts"],
        ),
        // A list that holds only tasks takes no events.
        ("review_upcoming_week", "calendar", "ch", &[]),
        ("schedule_event_with_guests", "calendar", "H", &["Home"]),
    ];
    for (prompt, argument, typed, expected) in cases {
        let got = complete(&client, prompt, argument, typed).await;
        assert_eq!(got.values, expected, "{prompt} {argument} {typed:?}");
        assert_ne!(got.has_more, Some(true), "{prompt} {argument} {typed:?}");
    }
}

#[tokio::test]
async fn at_most_100_values_come_back() {
    let world = Arc::new(World {
        mailboxes: (0..150).map(|n| format!("box{n:03}")).collect(),
        contacts: (0..150).map(|n| (format!("pal{n:03}"), false)).collect(),
        ..World::default()
    });
    let client = connect(server(&world)).await;
    for (argument, typed) in [("mailbox", "box"), ("sender", "pal")] {
        let got = complete(&client, "summarize_recent_mail", argument, typed).await;
        assert_eq!(got.values.len(), 100, "{argument}");
        assert_eq!(got.has_more, Some(true), "{argument}");
    }
}

#[tokio::test]
async fn an_unknown_prompt_or_argument_completes_to_nothing_and_reads_nothing() {
    let world = Arc::new(World::seeded());
    let client = connect(server(&world)).await;
    for (prompt, argument) in [
        ("no_such_prompt", "name"),
        ("look_up_contact", "no_such_argument"),
        ("summarize_recent_mail", "days"),
        ("update_contact", "value"),
    ] {
        let got = complete(&client, prompt, argument, "a").await;
        assert!(got.values.is_empty(), "{prompt} {argument}: {got:?}");
    }
    let resource = client
        .complete(CompleteRequestParams::new(
            Reference::for_resource("ibridge://look_up_contact"),
            ArgumentInfo::new("name", "a"),
        ))
        .await
        .expect("no resources, so nothing to suggest");
    assert_eq!(resource.completion.values, Vec::<String>::new());
    assert_eq!(world.searched(), Vec::<String>::new());
}

#[tokio::test]
async fn a_prompt_or_service_that_is_not_offered_completes_to_nothing() {
    let world = Arc::new(World::seeded());
    let read_only = IbridgeServer::read_only(account(), Arc::clone(&world))
        .with_calendar(Arc::clone(&world))
        .with_contacts(Arc::clone(&world));
    for (mode, server, prompt, argument) in [
        // Not listed read-only: it creates an event.
        (
            "read only",
            read_only,
            "schedule_event_with_guests",
            "calendar",
        ),
        (
            "without calendar",
            server(&world).without_calendar(),
            "review_upcoming_week",
            "calendar",
        ),
        (
            "without mail",
            server(&world).without_mail(),
            "summarize_recent_mail",
            "mailbox",
        ),
        // The prompt is listed, since it only needs mail, but there are no contacts to read.
        (
            "without contacts",
            server(&world).without_contacts(),
            "summarize_recent_mail",
            "sender",
        ),
    ] {
        let client = connect(server).await;
        let got = complete(&client, prompt, argument, "a").await;
        assert!(got.values.is_empty(), "{mode}: {got:?}");
    }
    assert_eq!(world.searched(), Vec::<String>::new());
    assert_eq!(world.mailbox_reads.load(Ordering::SeqCst), 0);
    assert_eq!(world.calendar_reads.load(Ordering::SeqCst), 0);
}

const NAMING: [(&str, &str); 3] = [
    ("summarize_recent_mail", "sender"),
    ("summarize_recent_mail", "mailbox"),
    ("review_upcoming_week", "calendar"),
];

#[tokio::test(start_paused = true)]
async fn a_provider_error_completes_to_nothing_and_is_not_retried_at_once() {
    let world = Arc::new(World::failing());
    let client = connect(server(&world)).await;
    for _keystroke in 0..2 {
        for (prompt, argument) in NAMING {
            let got = complete(&client, prompt, argument, "a").await;
            assert!(got.values.is_empty(), "{argument}: {got:?}");
        }
    }
    assert_eq!(world.searched().len(), 1);
    assert_eq!(world.mailbox_reads.load(Ordering::SeqCst), 1);
    assert_eq!(world.calendar_reads.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn typing_on_reads_icloud_once_a_minute() {
    let world = Arc::new(World::seeded());
    let client = connect(server(&world)).await;
    let type_it = async || {
        for typed in ["a", "ad", "ada"] {
            let got = complete(&client, "look_up_contact", "name", typed).await;
            assert!(got.values.contains(&"Ada Lovelace".to_owned()), "{got:?}");
        }
        complete(&client, "summarize_recent_mail", "mailbox", "s").await;
        complete(&client, "summarize_recent_mail", "mailbox", "se").await;
        complete(&client, "review_upcoming_week", "calendar", "w").await;
        complete(&client, "review_upcoming_week", "calendar", "wo").await;
    };
    type_it().await;
    tokio::time::advance(Duration::from_secs(59)).await;
    type_it().await;
    assert_eq!(
        world.searched(),
        ["a"],
        "longer text narrows the first search"
    );
    assert_eq!(world.mailbox_reads.load(Ordering::SeqCst), 1);
    assert_eq!(world.calendar_reads.load(Ordering::SeqCst), 1);
    tokio::time::advance(Duration::from_secs(2)).await;
    type_it().await;
    assert_eq!(world.searched(), ["a", "a"]);
    assert_eq!(world.mailbox_reads.load(Ordering::SeqCst), 2);
    assert_eq!(world.calendar_reads.load(Ordering::SeqCst), 2);
}

fn pals(count: u32) -> Arc<World> {
    Arc::new(World {
        contacts: (0..count).map(|n| (format!("pal{n:04}"), false)).collect(),
        ..World::default()
    })
}

// A search reads every card, so one that matches more than a page is still read only once.
#[tokio::test]
async fn typing_on_past_100_matches_searches_once() {
    let world = pals(150);
    let client = connect(server(&world)).await;
    complete(&client, "look_up_contact", "name", "pal").await;
    let got = complete(&client, "look_up_contact", "name", "pal014").await;
    assert_eq!(got.values.len(), 10, "pal0140 to pal0149: {got:?}");
    assert_eq!(world.searched(), ["pal"]);
}

#[tokio::test]
async fn a_search_that_was_cut_short_is_not_narrowed() {
    let world = pals(5_050);
    let client = connect(server(&world)).await;
    complete(&client, "look_up_contact", "name", "pal").await;
    let got = complete(&client, "look_up_contact", "name", "pal504").await;
    assert_eq!(
        got.values.len(),
        10,
        "pal5040 to pal5049 were past the cut: {got:?}"
    );
}

#[tokio::test]
async fn nothing_typed_or_suggested_reaches_the_log() {
    let capture = Capture::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let working = connect(server(&Arc::new(World::seeded()))).await;
    let failing = connect(server(&Arc::new(World::failing()))).await;
    for (prompt, argument) in NAMING {
        complete(&working, prompt, argument, "").await;
        complete(&working, prompt, argument, "typed-secret").await;
        complete(&failing, prompt, argument, "typed-secret").await;
    }
    complete(&working, "look_up_contact", "name", "Ada").await;

    let events = capture.events();
    assert!(
        events.iter().any(|event| {
            event.level == tracing::Level::WARN
                && event.fields.get("prompt").map(String::as_str) == Some("review_upcoming_week")
                && event.fields.get("argument").map(String::as_str) == Some("calendar")
                && event.fields.get("kind").map(String::as_str) == Some("protocol")
        }),
        "a failed completion is logged by name, got {events:?}"
    );
    let everything = format!("{events:?}");
    for secret in [
        "typed-secret",
        "Lovelace",
        "Sent Messages",
        "Workouts",
        "server-text-from-icloud",
        "ada@icloud.com",
    ] {
        assert!(
            !everything.contains(secret),
            "{secret} reached the log: {everything}"
        );
    }
}
