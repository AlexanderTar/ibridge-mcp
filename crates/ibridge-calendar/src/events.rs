// SPDX-License-Identifier: Apache-2.0

//! Event reads and writes.

use std::fmt::Write as _;

use calcard::icalendar::{ICalendar, ICalendarProperty};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use http::{Method, Request};
use ibridge_core::{
    Calendar, CalendarProvider, CoreError, Created, ETag, Event, EventDraft, EventList, EventQuery,
    MAX_NAMED_SKIPS, ResourcePath, SkipReason, Skipped, UpdateScope,
};
use ibridge_dav::multistatus::Entry;

use crate::CalDavProvider;
use crate::collections::{
    Collection, Home, is_collection_row, protocol, skipped_name, status_error,
};
use crate::guests;
use crate::ical::{self, Granularity};
use crate::recurrence::{self, Occurrence, Window, format_instant, zone_name};

impl CalendarProvider for CalDavProvider {
    async fn list_calendars(&self) -> Result<Vec<Calendar>, CoreError> {
        let home = self.home().await?;
        Ok(self
            .collections(&home)
            .await?
            .into_iter()
            .map(|collection| Calendar {
                path: collection.path,
                name: collection.name,
                holds_events: collection.holds_events,
                holds_tasks: collection.holds_tasks,
            })
            .collect())
    }

    async fn list_events(&self, query: &EventQuery) -> Result<EventList, CoreError> {
        let window = Window {
            start: parse_instant(&query.start)?,
            end: parse_instant(&query.end)?,
        };
        if window.end <= window.start {
            return Err(CoreError::InvalidInput(
                "the end of the range must be after its start".to_owned(),
            ));
        }
        let home = self.home().await?;
        let collections = self.collections(&home).await?;
        let chosen = choose_collections(&collections, &query.calendars)?;
        let mut found = Found::default();
        for collection in chosen {
            self.read_collection(&home, collection, window, &mut found)
                .await?;
        }
        // The text of an instant does not sort by time across offsets and dates.
        found.events.sort_by_key(|(instant, _)| *instant);
        Ok(EventList {
            events: found.events.into_iter().map(|(_, event)| event).collect(),
            warnings: found.warnings,
            skipped: found.skipped,
        })
    }

    async fn get_event(&self, path: &ResourcePath) -> Result<Event, CoreError> {
        let fetched = self.fetch(path).await?;
        let ical = ical::parse(&fetched.text).ok_or_else(protocol)?;
        let occurrences = recurrence::expand(&ical, None).occurrences;
        let first = occurrences.first().ok_or_else(protocol)?;
        Ok(to_event(&ical, first, path.clone(), fetched.etag))
    }

    async fn create_event(
        &self,
        calendar: &ResourcePath,
        draft: &EventDraft,
    ) -> Result<Created, CoreError> {
        // Everything that can refuse a guest list runs before the first request.
        let guests = checked_guests(draft)?;
        let reservation = guests
            .as_ref()
            .map(|list| self.guests.admit(list.len()))
            .transpose()?;
        let organizer = match &guests {
            Some(list) => Some(self.account_for(list).await?.0),
            None => None,
        };
        let home = self.home().await?;
        let collections = self.collections(&home).await?;
        let key = calendar.as_str().trim_end_matches('/');
        let collection = collections
            .iter()
            .find(|c| c.path.as_str().trim_end_matches('/') == key)
            .ok_or(CoreError::NotFound)?;
        if !collection.holds_events {
            return Err(CoreError::InvalidInput(
                "this calendar holds reminders only; pick a calendar that holds events".to_owned(),
            ));
        }
        let uid = new_uid()?;
        let invite = guests
            .as_deref()
            .zip(organizer.as_deref())
            .map(|(guests, organizer)| ical::Invite { organizer, guests });
        let text = ical::new_event_text(&uid, Utc::now(), draft, invite.as_ref())?;
        let path =
            ResourcePath::try_from(format!("{key}/{uid}.ics").as_str()).map_err(|_| protocol())?;
        let etag = self
            .client
            .put_new(&home.url_of(path.as_str()), &text, ICS_TYPE)
            .await?;
        if let Some(reservation) = reservation {
            reservation.commit();
        }
        Ok(Created { path, etag })
    }

    async fn update_event(
        &self,
        path: &ResourcePath,
        etag: &ETag,
        draft: &EventDraft,
        scope: &UpdateScope,
    ) -> Result<ETag, CoreError> {
        // Everything that can refuse a guest list runs before the first request.
        let guests = draft
            .attendees
            .as_deref()
            .map(guests::validate)
            .transpose()?;
        if guests.is_some() && matches!(scope, UpdateScope::Occurrence { .. }) {
            return Err(CoreError::InvalidInput(
                "guests belong to the whole series; leave the occurrence out to change them"
                    .to_owned(),
            ));
        }
        let reservation = match &guests {
            Some(list) if !list.is_empty() => Some(self.guests.admit(list.len())?),
            _ => None,
        };
        let current = self.fetch(path).await?;
        if &current.etag != etag {
            return Err(CoreError::Conflict);
        }
        let account = match &guests {
            Some(list) => Some(self.account_for(list).await?),
            None => None,
        };
        let change = guests
            .as_deref()
            .zip(account.as_ref())
            .map(|(guests, (organizer, own))| ical::GuestChange {
                organizer,
                own,
                guests,
            });
        let text =
            ical::update_event_text(&current.text, draft, scope, Utc::now(), change.as_ref())?;
        let home = self.home().await?;
        let fresh = self
            .client
            .put_if_match(&home.url_of(path.as_str()), &text, ICS_TYPE, etag)
            .await?;
        if let Some(reservation) = reservation {
            reservation.commit();
        }
        Ok(fresh)
    }

    async fn delete_event(&self, path: &ResourcePath, etag: &ETag) -> Result<(), CoreError> {
        let home = self.home().await?;
        Ok(self
            .client
            .delete_if_match(&home.url_of(path.as_str()), etag)
            .await?)
    }
}

/// The guests a draft names, checked, or `None` when it names none.
fn checked_guests(draft: &EventDraft) -> Result<Option<Vec<String>>, CoreError> {
    match &draft.attendees {
        Some(list) if !list.is_empty() => guests::validate(list).map(Some),
        _ => Ok(None),
    }
}

/// Events read so far, each with the instant it starts at, and the items skipped.
#[derive(Default)]
struct Found {
    events: Vec<(i64, Event)>,
    warnings: u32,
    skipped: Vec<Skipped>,
}

impl Found {
    /// Counts an item left out and names it, for the first few.
    fn skip(&mut self, entry: &Entry, reason: SkipReason) {
        self.warnings += 1;
        if self.skipped.len() < MAX_NAMED_SKIPS {
            self.skipped.push(Skipped {
                name: skipped_name(entry),
                reason,
            });
        }
    }
}

/// A resource as the server holds it.
pub(crate) struct Fetched {
    pub(crate) etag: ETag,
    pub(crate) text: String,
}

pub(crate) const ICS_TYPE: &str = "text/calendar; charset=utf-8";

/// A random identifier that is safe in a file name.
pub(crate) fn new_uid() -> Result<String, CoreError> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| protocol())?;
    let mut uid = String::with_capacity(32);
    for byte in bytes {
        let _ = write!(uid, "{byte:02x}");
    }
    Ok(uid)
}

impl CalDavProvider {
    /// The address invitations come from, and every address of the account.
    /// Refuses a guest list that holds one of the account's own addresses.
    async fn account_for(&self, guests: &[String]) -> Result<(String, Vec<String>), CoreError> {
        let addresses = self.client.calendar_addresses().await?;
        guests::reject_own(guests, &addresses.all)?;
        let organizer = addresses.preferred.ok_or(CoreError::Unsupported(
            "invitations: iCloud lists no calendar address for this account",
        ))?;
        Ok((organizer, addresses.all))
    }

    /// Reads one resource with its `ETag`.
    pub(crate) async fn fetch(&self, path: &ResourcePath) -> Result<Fetched, CoreError> {
        let home = self.home().await?;
        let request = Request::builder()
            .method(Method::GET)
            .uri(home.url_of(path.as_str()))
            .body(String::new())
            .map_err(|_| protocol())?;
        let exchange = self.client.request(request).await?;
        if !exchange.status.is_success() {
            return Err(status_error(exchange.status));
        }
        let etag = exchange
            .headers
            .get(http::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| ETag::try_from(value).ok())
            .ok_or_else(protocol)?;
        let text = String::from_utf8(exchange.body.to_vec()).map_err(|_| protocol())?;
        Ok(Fetched { etag, text })
    }

    /// Runs one `calendar-query` and adds the expanded events to `found`.
    async fn read_collection(
        &self,
        home: &Home,
        collection: &Collection,
        window: Window,
        found: &mut Found,
    ) -> Result<(), CoreError> {
        let entries = self
            .query(home, collection, time_range_query(window))
            .await?;
        for entry in entries {
            if is_collection_row(&entry) {
                continue;
            }
            let Some(text) = entry.calendar_data.as_deref() else {
                found.skip(&entry, SkipReason::NoData);
                continue;
            };
            let Some(path) = home
                .relative(&entry.href)
                .and_then(|relative| ResourcePath::try_from(relative.as_str()).ok())
            else {
                found.skip(&entry, SkipReason::UnreadableName);
                continue;
            };
            let (Some(etag), Some(ical)) = (
                entry
                    .etag
                    .as_deref()
                    .and_then(|etag| ETag::try_from(etag).ok()),
                ical::parse(text),
            ) else {
                found.skip(&entry, SkipReason::Unreadable);
                continue;
            };
            let expansion = recurrence::expand(&ical, Some(window));
            if expansion.had_errors {
                found.skip(&entry, SkipReason::IncompleteRecurrence);
            }
            found
                .events
                .extend(expansion.occurrences.iter().map(|occurrence| {
                    (
                        occurrence.start.timestamp(),
                        to_event(&ical, occurrence, path.clone(), etag.clone()),
                    )
                }));
        }
        Ok(())
    }
}

fn choose_collections<'a>(
    all: &'a [Collection],
    wanted: &[ResourcePath],
) -> Result<Vec<&'a Collection>, CoreError> {
    if wanted.is_empty() {
        return Ok(all.iter().filter(|c| c.holds_events).collect());
    }
    wanted
        .iter()
        .map(|path| {
            let key = path.as_str().trim_end_matches('/');
            let found = all
                .iter()
                .find(|c| c.path.as_str().trim_end_matches('/') == key)
                .ok_or(CoreError::NotFound)?;
            if found.holds_events {
                Ok(found)
            } else {
                Err(CoreError::NotACalendar)
            }
        })
        .collect()
}

fn time_range_query(window: Window) -> String {
    let format = "%Y%m%dT%H%M%SZ";
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <C:calendar-query xmlns:D=\"DAV:\" xmlns:C=\"urn:ietf:params:xml:ns:caldav\">\
         <D:prop><D:getetag/><C:calendar-data/></D:prop>\
         <C:filter><C:comp-filter name=\"VCALENDAR\"><C:comp-filter name=\"VEVENT\">\
         <C:time-range start=\"{}\" end=\"{}\"/>\
         </C:comp-filter></C:comp-filter></C:filter></C:calendar-query>",
        window.start.format(format),
        window.end.format(format)
    )
}

/// Parses an ISO-8601 timestamp, or a bare date or local time read as UTC.
fn parse_instant(text: &str) -> Result<DateTime<Utc>, CoreError> {
    let text = text.trim();
    if let Ok(moment) = DateTime::parse_from_rfc3339(text) {
        return Ok(moment.with_timezone(&Utc));
    }
    if let Ok(moment) = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S") {
        return Ok(moment.and_utc());
    }
    if let Ok(date) = NaiveDate::parse_from_str(text, "%Y-%m-%d")
        && let Some(midnight) = date.and_hms_opt(0, 0, 0)
    {
        return Ok(midnight.and_utc());
    }
    Err(CoreError::InvalidInput(format!(
        "'{text}' is not an ISO-8601 date or timestamp"
    )))
}

/// Builds the public event for one occurrence.
fn to_event(ical: &ICalendar, occurrence: &Occurrence, path: ResourcePath, etag: ETag) -> Event {
    let component = &ical.components[occurrence.component];
    let granularity = ical::granularity(component);
    let recurring = ical::is_recurring(component);
    Event {
        path,
        etag,
        uid: ical::text(component, &ICalendarProperty::Uid).unwrap_or_default(),
        summary: ical::text(component, &ICalendarProperty::Summary).unwrap_or_default(),
        description: ical::text(component, &ICalendarProperty::Description).unwrap_or_default(),
        start: format_instant(&occurrence.start, granularity),
        end: format_instant(&occurrence.end, granularity),
        time_zone: zone_name(&occurrence.start),
        all_day: granularity == Granularity::Date,
        recurring,
        recurrence_id: recurring.then(|| {
            let instance = occurrence
                .recurrence_id
                .as_ref()
                .unwrap_or(&occurrence.start);
            format_instant(instance, granularity)
        }),
        attendees: ical::attendees(component),
        alarms: ical::alarms(ical, component),
    }
}

#[cfg(test)]
mod tests {
    use ibridge_core::{
        CalendarProvider, CoreError, ETag, EventDraft, EventQuery, ResourcePath, SkipReason,
        Skipped, UpdateScope,
    };

    use crate::test_support::{setup, vcalendar};

    fn query(start: &str, end: &str) -> EventQuery {
        EventQuery {
            calendars: Vec::new(),
            start: start.to_owned(),
            end: end.to_owned(),
        }
    }

    #[tokio::test]
    async fn list_events_expands_rrule_with_exdate() {
        let (fake, provider) = setup().await;
        fake.put(
            "work",
            "daily.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\n\
                 RRULE:FREQ=DAILY;COUNT=5\nEXDATE:20261118T090000Z\nSUMMARY:Standup\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-21T00:00:00Z"))
            .await
            .expect("list events");
        let starts: Vec<&str> = list.events.iter().map(|e| e.start.as_str()).collect();
        assert_eq!(
            starts,
            [
                "2026-11-16T09:00:00Z",
                "2026-11-17T09:00:00Z",
                "2026-11-19T09:00:00Z",
                "2026-11-20T09:00:00Z"
            ],
            "the 18th is excluded by EXDATE"
        );
        assert_eq!(list.events[0].end, "2026-11-16T10:00:00Z");
        assert_eq!(list.events[0].summary, "Standup");
        assert!(list.events[0].recurring);
        assert_eq!(
            list.events[1].recurrence_id.as_deref(),
            Some("2026-11-17T09:00:00Z")
        );
        assert_eq!(list.warnings, 0);
    }

    #[tokio::test]
    async fn list_events_tz_to_iana() {
        let (fake, provider) = setup().await;
        fake.put(
            "work",
            "berlin.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:berlin-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART;TZID=Europe/Berlin:20261116T090000\n\
                 DTEND;TZID=Europe/Berlin:20261116T100000\nSUMMARY:Berlin\nEND:VEVENT",
            ),
        );
        fake.put(
            "work",
            "tokyo.ics",
            &vcalendar(
                "BEGIN:VTIMEZONE\nTZID:Custom-Tokyo\nX-LIC-LOCATION:Asia/Tokyo\n\
                 BEGIN:STANDARD\nDTSTART:19700101T000000\nTZOFFSETFROM:+0900\nTZOFFSETTO:+0900\nEND:STANDARD\n\
                 END:VTIMEZONE\n\
                 BEGIN:VEVENT\nUID:tokyo-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART;TZID=Custom-Tokyo:20261117T090000\n\
                 DTEND;TZID=Custom-Tokyo:20261117T100000\nSUMMARY:Tokyo\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-19T00:00:00Z"))
            .await
            .expect("list events");
        let berlin = list
            .events
            .iter()
            .find(|e| e.uid == "berlin-1")
            .expect("berlin");
        assert_eq!(berlin.start, "2026-11-16T09:00:00+01:00");
        assert_eq!(berlin.time_zone.as_deref(), Some("Europe/Berlin"));
        let tokyo = list
            .events
            .iter()
            .find(|e| e.uid == "tokyo-1")
            .expect("tokyo");
        assert_eq!(tokyo.start, "2026-11-17T09:00:00+09:00");
        assert_eq!(
            tokyo.time_zone.as_deref(),
            Some("Asia/Tokyo"),
            "a custom TZID resolves to the IANA zone named in the VTIMEZONE"
        );
    }

    #[tokio::test]
    async fn listing_events_of_a_reminders_list_says_to_use_reminders_list() {
        let (fake, provider) = setup().await;
        fake.add_collection("tasks", "Groceries", &["VTODO"]);
        let mut query = query("2026-11-16T00:00:00Z", "2026-11-17T00:00:00Z");
        query.calendars = vec![ResourcePath::try_from("tasks/").expect("path")];
        let error = provider
            .list_events(&query)
            .await
            .expect_err("a reminders list holds no events");
        assert_eq!(
            error,
            CoreError::NotACalendar,
            "a reminders list is not a calendar, and not a missing one"
        );
        query.calendars = vec![ResourcePath::try_from("nowhere/").expect("path")];
        let missing = provider
            .list_events(&query)
            .await
            .expect_err("no such calendar");
        assert!(matches!(missing, CoreError::NotFound), "got {missing:?}");
    }

    #[tokio::test]
    async fn list_events_skips_bad_item_with_warning() {
        let (fake, provider) = setup().await;
        fake.put("work", "broken.ics", "this is not an icalendar object");
        fake.put(
            "work",
            "good.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:good-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\nSUMMARY:Fine\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-17T00:00:00Z"))
            .await
            .expect("one bad item does not fail the list");
        assert_eq!(list.events.len(), 1, "only the good event is listed");
        assert_eq!(list.events[0].summary, "Fine");
        assert_eq!(list.warnings, 1, "the bad item is counted");
        assert_eq!(
            list.skipped,
            [Skipped {
                name: "broken.ics".to_owned(),
                reason: SkipReason::Unreadable,
            }],
            "the warning names the file and says why"
        );
    }

    #[tokio::test]
    async fn list_events_keeps_an_event_whose_file_name_holds_a_colon_and_percent_escape() {
        let (fake, provider) = setup().await;
        // iCloud names the file after the imported UID, here a URL with its slash escaped.
        let file = "51197-1665691200@https:%252Fwww.example.co.uk.ics";
        fake.put(
            "work",
            file,
            &vcalendar(
                "BEGIN:VEVENT\nUID:51197-1665691200@https://www.example.co.uk\n\
                 DTSTAMP:20261101T000000Z\nDTSTART:20261116T090000Z\n\
                 DTEND:20261116T100000Z\nSUMMARY:Imported\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-17T00:00:00Z"))
            .await
            .expect("list events");
        assert_eq!(
            list.warnings, 0,
            "the event is readable, so nothing is skipped"
        );
        let [event] = list.events.as_slice() else {
            panic!(
                "expected the imported event, got {} events",
                list.events.len()
            );
        };
        let read = provider
            .get_event(&event.path)
            .await
            .expect("the listed path reads the same event back");
        assert_eq!(read.summary, "Imported");
    }

    #[tokio::test]
    async fn no_uid_calendar_query() {
        let (fake, provider) = setup().await;
        fake.put(
            "work",
            "one.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:one-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\nSUMMARY:One\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-17T00:00:00Z"))
            .await
            .expect("list events");
        provider
            .get_event(&list.events[0].path)
            .await
            .expect("get by path");
        let reports: Vec<_> = fake
            .requests()
            .into_iter()
            .filter(|request| request.method == "REPORT")
            .collect();
        assert!(!reports.is_empty(), "listing sends a calendar-query");
        for report in &reports {
            assert!(report.body.contains("calendar-query"), "{}", report.body);
            assert!(
                report.body.contains("start=\"20261116T000000Z\""),
                "time-range is sent, got {}",
                report.body
            );
            assert!(
                !report.body.to_ascii_uppercase().contains("NAME=\"UID\""),
                "iCloud mishandles a UID filter, got {}",
                report.body
            );
        }
        let _ = ResourcePath::try_from("work/one.ics").expect("path shape");
    }

    #[tokio::test]
    async fn list_events_sorts_by_instant_not_text() {
        let (fake, provider) = setup().await;
        fake.put(
            "work",
            "berlin.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:berlin-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART;TZID=Europe/Berlin:20261116T090000\n\
                 DTEND;TZID=Europe/Berlin:20261116T100000\nSUMMARY:Berlin\nEND:VEVENT",
            ),
        );
        fake.put(
            "work",
            "utc.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:utc-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T083000Z\nDTEND:20261116T093000Z\nSUMMARY:Utc\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-17T00:00:00Z"))
            .await
            .expect("list events");
        let uids: Vec<&str> = list.events.iter().map(|e| e.uid.as_str()).collect();
        assert_eq!(
            uids,
            ["berlin-1", "utc-1"],
            "09:00+01:00 is 08:00Z, before 08:30Z"
        );
    }

    #[tokio::test]
    async fn moved_occurrence_lists_its_original_recurrence_id() {
        let (fake, provider) = setup().await;
        let etag = fake.put(
            "work",
            "daily.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\n\
                 RRULE:FREQ=DAILY;COUNT=3\nSUMMARY:Standup\nEND:VEVENT\n\
                 BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\n\
                 RECURRENCE-ID:20261117T090000Z\n\
                 DTSTART:20261117T100000Z\nDTEND:20261117T110000Z\nSUMMARY:Moved\nEND:VEVENT",
            ),
        );
        let range = query("2026-11-16T00:00:00Z", "2026-11-20T00:00:00Z");
        let list = provider.list_events(&range).await.expect("list");
        let moved = list
            .events
            .iter()
            .find(|e| e.summary == "Moved")
            .expect("moved occurrence");
        assert_eq!(moved.start, "2026-11-17T10:00:00Z");
        assert_eq!(
            moved.recurrence_id.as_deref(),
            Some("2026-11-17T09:00:00Z"),
            "the id names the instance it replaces, not its new start"
        );

        let path = ResourcePath::try_from("work/daily.ics").expect("path");
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("Renamed", "2026-11-17T10:00:00Z", "2026-11-17T11:00:00Z"),
                &UpdateScope::Occurrence {
                    recurrence_id: moved.recurrence_id.clone().expect("recurrence id"),
                },
            )
            .await
            .expect("update the moved occurrence by its listed id");
        let body = fake.body("work", "daily.ics").expect("stored");
        assert_eq!(
            body.matches("RECURRENCE-ID").count(),
            1,
            "the existing override is edited, none is added: {body}"
        );
        let list = provider.list_events(&range).await.expect("list again");
        let summaries: Vec<&str> = list.events.iter().map(|e| e.summary.as_str()).collect();
        assert_eq!(summaries, ["Standup", "Renamed", "Standup"]);
    }

    #[tokio::test]
    async fn list_events_reaches_a_window_far_after_the_series_start() {
        let (fake, provider) = setup().await;
        fake.put(
            "work",
            "old.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:old-1\nDTSTAMP:20150101T000000Z\n\
                 DTSTART:20150101T090000Z\nDTEND:20150101T100000Z\n\
                 RRULE:FREQ=DAILY\nSUMMARY:Old\nEND:VEVENT",
            ),
        );
        fake.put(
            "work",
            "floating.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:floating-1\nDTSTAMP:20150101T000000Z\n\
                 DTSTART:20150101T180000\nDTEND:20150101T190000\n\
                 RRULE:FREQ=DAILY\nSUMMARY:Floating\nEND:VEVENT",
            ),
        );
        fake.put(
            "work",
            "allday.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:allday-1\nDTSTAMP:20150101T000000Z\n\
                 DTSTART;VALUE=DATE:20150101\nDTEND;VALUE=DATE:20150102\n\
                 RRULE:FREQ=DAILY\nSUMMARY:All day\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-18T00:00:00Z"))
            .await
            .expect("list events");
        let starts: Vec<(&str, &str)> = list
            .events
            .iter()
            .map(|e| (e.uid.as_str(), e.start.as_str()))
            .collect();
        assert_eq!(
            starts,
            [
                ("allday-1", "2026-11-16"),
                ("old-1", "2026-11-16T09:00:00Z"),
                ("floating-1", "2026-11-16T18:00:00"),
                ("allday-1", "2026-11-17"),
                ("old-1", "2026-11-17T09:00:00Z"),
                ("floating-1", "2026-11-17T18:00:00"),
            ]
        );
        assert_eq!(list.warnings, 0);
    }

    #[tokio::test]
    async fn list_events_warns_when_a_series_is_too_long_to_expand() {
        let (fake, provider) = setup().await;
        fake.put(
            "work",
            "busy.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:busy-1\nDTSTAMP:20150101T000000Z\n\
                 DTSTART:20150101T090000Z\nDTEND:20150101T090001Z\n\
                 RRULE:FREQ=SECONDLY\nSUMMARY:Busy\nEND:VEVENT",
            ),
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-17T00:00:00Z"))
            .await
            .expect("list events");
        assert_eq!(list.warnings, 1, "hitting the expansion limit is reported");
    }

    const ALARM_EVENT: &str = "BEGIN:VEVENT\nUID:alarm-1\nDTSTAMP:20261101T000000Z\n\
        DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\nSUMMARY:Review\n\
        ORGANIZER;CN=Ada:mailto:ada@icloud.com\n\
        ATTENDEE;CN=Grace;PARTSTAT=ACCEPTED:mailto:grace@icloud.com\n\
        X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC\n\
        BEGIN:VALARM\nACTION:DISPLAY\nDESCRIPTION:Reminder\nTRIGGER:-PT15M\nEND:VALARM\n\
        END:VEVENT";

    fn draft(summary: &str, start: &str, end: &str) -> EventDraft {
        EventDraft {
            summary: summary.to_owned(),
            description: None,
            start: start.to_owned(),
            end: end.to_owned(),
            time_zone: None,
            attendees: None,
        }
    }

    fn work() -> ResourcePath {
        ResourcePath::try_from("work/").expect("collection path")
    }

    #[tokio::test]
    async fn a_created_event_can_be_changed_with_the_etag_create_returned() {
        let (fake, provider) = setup().await;
        fake.put_answers_without_etag();
        let created = provider
            .create_event(&work(), &draft("Lunch", "2026-11-16T12:00:00Z", ""))
            .await
            .expect("create when the PUT reply has no ETag");
        let moved = draft("Lunch", "2026-11-16T13:00:00Z", "2026-11-16T14:00:00Z");
        provider
            .update_event(
                &created.path,
                created.etag.as_ref().expect("the etag was read back"),
                &moved,
                &UpdateScope::Series,
            )
            .await
            .expect("the etag create returned is the stored one, so the update matches");
        let file = created
            .path
            .as_str()
            .strip_prefix("work/")
            .expect("under the collection");
        let body = fake.body("work", file).expect("stored");
        assert!(body.contains("20261116T130000Z"), "{body}");
    }

    #[tokio::test]
    async fn create_always_writes_dtend() {
        let (fake, provider) = setup().await;
        let utc = provider
            .create_event(&work(), &draft("Lunch", "2026-11-16T12:00:00Z", ""))
            .await
            .expect("create without an end")
            .path;
        let file = utc
            .as_str()
            .strip_prefix("work/")
            .expect("under the collection");
        let body = fake.body("work", file).expect("stored");
        assert!(
            body.contains("DTEND:20261116T130000Z"),
            "default end is an hour later: {body}"
        );
        assert!(body.contains("DTSTART:20261116T120000Z"), "{body}");
        assert!(body.contains("SUMMARY:Lunch"), "{body}");
        let put = fake
            .requests()
            .into_iter()
            .find(|request| request.method == "PUT")
            .expect("one PUT");
        assert_eq!(
            put.if_none_match.as_deref(),
            Some("*"),
            "create never overwrites"
        );

        let zoned = EventDraft {
            time_zone: Some("Europe/Berlin".to_owned()),
            ..draft("Berlin", "2026-11-16T09:00:00", "2026-11-16T10:30:00")
        };
        let path = provider
            .create_event(&work(), &zoned)
            .await
            .expect("create zoned")
            .path;
        let body = fake
            .body("work", path.as_str().strip_prefix("work/").expect("prefix"))
            .expect("stored");
        assert!(
            body.contains("DTSTART;TZID=Europe/Berlin:20261116T090000"),
            "{body}"
        );
        assert!(
            body.contains("DTEND;TZID=Europe/Berlin:20261116T103000"),
            "{body}"
        );

        let day = provider
            .create_event(&work(), &draft("Offsite", "2026-11-20", ""))
            .await
            .expect("create all-day")
            .path;
        let body = fake
            .body("work", day.as_str().strip_prefix("work/").expect("prefix"))
            .expect("stored");
        assert!(body.contains("DTSTART;VALUE=DATE:20261120"), "{body}");
        assert!(body.contains("DTEND;VALUE=DATE:20261121"), "{body}");
    }

    #[tokio::test]
    async fn update_requires_etag() {
        let (fake, provider) = setup().await;
        let etag = fake.put("work", "a.ics", &vcalendar(ALARM_EVENT));
        let path = ResourcePath::try_from("work/a.ics").expect("path");
        let stale = ETag::try_from("\"stale\"").expect("etag");
        let error = provider
            .update_event(
                &path,
                &stale,
                &draft("Changed", "2026-11-16T11:00:00Z", "2026-11-16T12:00:00Z"),
                &UpdateScope::Series,
            )
            .await
            .expect_err("a stale ETag is a conflict");
        assert_eq!(error, CoreError::Conflict);
        assert!(
            fake.body("work", "a.ics")
                .expect("stored")
                .contains("SUMMARY:Review"),
            "the stored event is untouched"
        );
        let fresh = ETag::try_from(etag.as_str()).expect("etag");
        provider
            .update_event(
                &path,
                &fresh,
                &draft("Changed", "2026-11-16T11:00:00Z", "2026-11-16T12:00:00Z"),
                &UpdateScope::Series,
            )
            .await
            .expect("matching ETag updates");
        let put = fake
            .requests()
            .into_iter()
            .rev()
            .find(|request| request.method == "PUT")
            .expect("a PUT was sent");
        assert_eq!(put.if_match.as_deref(), Some(etag.as_str()));
        assert!(
            fake.body("work", "a.ics")
                .expect("stored")
                .contains("SUMMARY:Changed")
        );
    }

    #[tokio::test]
    async fn update_single_occurrence_adds_recurrence_id() {
        let (fake, provider) = setup().await;
        let etag = fake.put(
            "work",
            "daily.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\n\
                 RRULE:FREQ=DAILY;COUNT=3\nSUMMARY:Standup\nEND:VEVENT",
            ),
        );
        let path = ResourcePath::try_from("work/daily.ics").expect("path");
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("Moved", "2026-11-17T10:00:00Z", "2026-11-17T11:00:00Z"),
                &UpdateScope::Occurrence {
                    recurrence_id: "2026-11-17T09:00:00Z".to_owned(),
                },
            )
            .await
            .expect("update one occurrence");
        let body = fake.body("work", "daily.ics").expect("stored");
        assert!(body.contains("RECURRENCE-ID:20261117T090000Z"), "{body}");
        assert!(
            body.contains("RRULE:FREQ=DAILY;COUNT=3"),
            "the series is kept: {body}"
        );
        assert!(
            body.contains("SUMMARY:Standup"),
            "the series name is kept: {body}"
        );
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-20T00:00:00Z"))
            .await
            .expect("list");
        let summaries: Vec<(&str, &str)> = list
            .events
            .iter()
            .map(|e| (e.start.as_str(), e.summary.as_str()))
            .collect();
        assert_eq!(
            summaries,
            [
                ("2026-11-16T09:00:00Z", "Standup"),
                ("2026-11-17T10:00:00Z", "Moved"),
                ("2026-11-18T09:00:00Z", "Standup"),
            ]
        );
    }

    #[tokio::test]
    async fn delete_with_etag() {
        let (fake, provider) = setup().await;
        let etag = fake.put("work", "a.ics", &vcalendar(ALARM_EVENT));
        let path = ResourcePath::try_from("work/a.ics").expect("path");
        let error = provider
            .delete_event(&path, &ETag::try_from("\"stale\"").expect("etag"))
            .await
            .expect_err("stale ETag");
        assert_eq!(error, CoreError::Conflict);
        assert_eq!(fake.files("work"), ["a.ics"], "nothing was deleted");
        provider
            .delete_event(&path, &ETag::try_from(etag.as_str()).expect("etag"))
            .await
            .expect("matching ETag deletes");
        assert_eq!(fake.files("work"), Vec::<String>::new());
        let delete = fake
            .requests()
            .into_iter()
            .rev()
            .find(|request| request.method == "DELETE")
            .expect("a DELETE was sent");
        assert_eq!(delete.if_match.as_deref(), Some(etag.as_str()));
    }

    const SEQUENCED_EVENT: &str = "BEGIN:VEVENT\nUID:seq-1\nDTSTAMP:20261101T000000Z\n\
        SEQUENCE:2\nDTSTART:20261116T090000Z\nDTEND:20261116T100000Z\nSUMMARY:Review\nEND:VEVENT";

    #[tokio::test]
    async fn update_event_bumps_sequence_on_time_change_and_refreshes_dtstamp() {
        let (fake, provider) = setup().await;
        let etag = fake.put("work", "a.ics", &vcalendar(SEQUENCED_EVENT));
        let path = ResourcePath::try_from("work/a.ics").expect("path");
        let etag = provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("Review", "2026-11-16T11:00:00Z", "2026-11-16T12:00:00Z"),
                &UpdateScope::Series,
            )
            .await
            .expect("move the event");
        let body = fake.body("work", "a.ics").expect("stored");
        assert!(
            body.contains("SEQUENCE:3"),
            "a time change bumps it: {body}"
        );
        assert!(
            !body.contains("DTSTAMP:20261101T000000Z"),
            "the stamp is refreshed: {body}"
        );

        provider
            .update_event(
                &path,
                &etag,
                &draft("Renamed", "2026-11-16T11:00:00Z", "2026-11-16T12:00:00Z"),
                &UpdateScope::Series,
            )
            .await
            .expect("rename the event");
        let body = fake.body("work", "a.ics").expect("stored");
        assert!(
            body.contains("SEQUENCE:3") && !body.contains("SEQUENCE:4"),
            "a rename keeps the sequence: {body}"
        );
        assert!(body.contains("SUMMARY:Renamed"), "{body}");
    }

    #[tokio::test]
    async fn update_event_without_sequence_starts_at_one() {
        let (fake, provider) = setup().await;
        let etag = fake.put("work", "a.ics", &vcalendar(ALARM_EVENT));
        let path = ResourcePath::try_from("work/a.ics").expect("path");
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("Review", "2026-11-16T11:00:00Z", "2026-11-16T12:00:00Z"),
                &UpdateScope::Series,
            )
            .await
            .expect("move the event");
        let body = fake.body("work", "a.ics").expect("stored");
        assert!(body.contains("SEQUENCE:1"), "{body}");
    }

    #[tokio::test]
    async fn moved_occurrence_of_a_sequenced_series_is_still_listed_once() {
        let (fake, provider) = setup().await;
        let etag = fake.put(
            "work",
            "daily.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\nSEQUENCE:1\n\
                 DTSTART:20261116T090000Z\nDTEND:20261116T100000Z\n\
                 RRULE:FREQ=DAILY;COUNT=3\nSUMMARY:Standup\nEND:VEVENT",
            ),
        );
        let path = ResourcePath::try_from("work/daily.ics").expect("path");
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("Moved", "2026-11-17T10:00:00Z", "2026-11-17T11:00:00Z"),
                &UpdateScope::Occurrence {
                    recurrence_id: "2026-11-17T09:00:00Z".to_owned(),
                },
            )
            .await
            .expect("move one occurrence");
        let list = provider
            .list_events(&query("2026-11-16T00:00:00Z", "2026-11-20T00:00:00Z"))
            .await
            .expect("list");
        let starts: Vec<(&str, &str)> = list
            .events
            .iter()
            .map(|e| (e.start.as_str(), e.summary.as_str()))
            .collect();
        assert_eq!(
            starts,
            [
                ("2026-11-16T09:00:00Z", "Standup"),
                ("2026-11-17T10:00:00Z", "Moved"),
                ("2026-11-18T09:00:00Z", "Standup"),
            ],
            "the original 09:00 instance is replaced, not duplicated"
        );
    }

    #[tokio::test]
    async fn series_update_without_times_keeps_the_masters_start_and_summary() {
        let (fake, provider) = setup().await;
        let etag = fake.put(
            "work",
            "daily.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART:20261116T090000\nDTEND:20261116T100000\n\
                 RRULE:FREQ=DAILY;COUNT=4\nEXDATE:20261116T090000\nSUMMARY:Standup\nEND:VEVENT\n\
                 BEGIN:VEVENT\nUID:daily-1\nDTSTAMP:20261101T000000Z\n\
                 RECURRENCE-ID:20261117T090000\n\
                 DTSTART:20261117T090000\nDTEND:20261117T100000\nSUMMARY:Special\nEND:VEVENT",
            ),
        );
        let path = ResourcePath::try_from("work/daily.ics").expect("path");
        let keep = EventDraft {
            description: Some("Agenda".to_owned()),
            ..draft("", "", "")
        };
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &keep,
                &UpdateScope::Series,
            )
            .await
            .expect("a series update that names no times keeps them");
        let body = fake.body("work", "daily.ics").expect("stored");
        for kept in [
            "DTSTART:20261116T090000\r\n",
            "DTEND:20261116T100000\r\n",
            "EXDATE:20261116T090000",
            "SUMMARY:Standup",
            "SUMMARY:Special",
            "DESCRIPTION:Agenda",
        ] {
            assert!(body.contains(kept), "lost {kept} in {body}");
        }
        assert!(!body.contains("T090000Z"), "no zone is invented: {body}");
    }

    #[tokio::test]
    async fn occurrence_update_inherits_the_series_zone() {
        let (fake, provider) = setup().await;
        let etag = fake.put(
            "work",
            "berlin.ics",
            &vcalendar(
                "BEGIN:VEVENT\nUID:berlin-1\nDTSTAMP:20261101T000000Z\n\
                 DTSTART;TZID=Europe/Berlin:20261116T090000\n\
                 DTEND;TZID=Europe/Berlin:20261116T100000\n\
                 RRULE:FREQ=DAILY;COUNT=3\nSUMMARY:Berlin\nEND:VEVENT",
            ),
        );
        let path = ResourcePath::try_from("work/berlin.ics").expect("path");
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("", "2026-11-17T10:00:00", "2026-11-17T11:00:00"),
                &UpdateScope::Occurrence {
                    recurrence_id: "2026-11-17T09:00:00+01:00".to_owned(),
                },
            )
            .await
            .expect("move one occurrence");
        let body = fake.body("work", "berlin.ics").expect("stored");
        assert!(
            body.contains("DTSTART;TZID=Europe/Berlin:20261117T100000"),
            "a bare local time is read in the series' zone: {body}"
        );
    }

    #[tokio::test]
    async fn update_event_preserves_alarms_and_x_props() {
        let (fake, provider) = setup().await;
        let etag = fake.put("work", "a.ics", &vcalendar(ALARM_EVENT));
        let path = ResourcePath::try_from("work/a.ics").expect("path");
        provider
            .update_event(
                &path,
                &ETag::try_from(etag.as_str()).expect("etag"),
                &draft("Changed", "2026-11-16T11:00:00Z", "2026-11-16T12:00:00Z"),
                &UpdateScope::Series,
            )
            .await
            .expect("update");
        let body = fake.body("work", "a.ics").expect("stored");
        for kept in [
            "BEGIN:VALARM",
            "TRIGGER:-PT15M",
            "X-APPLE-TRAVEL-ADVISORY-BEHAVIOR:AUTOMATIC",
            "PARTSTAT=ACCEPTED",
            "mailto:grace@icloud.com",
            "ORGANIZER",
        ] {
            assert!(body.contains(kept), "lost {kept} in {body}");
        }
        assert!(body.contains("DTSTART:20261116T110000Z"), "{body}");
    }
}
