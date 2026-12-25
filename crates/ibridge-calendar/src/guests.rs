// SPDX-License-Identifier: Apache-2.0

//! Guest lists: the addresses a write may email, checked before any request.

use ibridge_core::CoreError;

/// Checks a guest list: each entry one plain address, lowercased, no repeats.
///
/// # Errors
///
/// Returns [`CoreError::InvalidInput`] when an entry is not a single plain address.
pub(crate) fn validate(guests: &[String]) -> Result<Vec<String>, CoreError> {
    let mut clean: Vec<String> = Vec::with_capacity(guests.len());
    for guest in guests {
        let address = guest.trim().to_ascii_lowercase();
        if !is_plain_address(&address) {
            return Err(CoreError::InvalidInput(
                "each guest must be one plain email address such as name@example.com".to_owned(),
            ));
        }
        if !clean.contains(&address) {
            clean.push(address);
        }
    }
    Ok(clean)
}

/// Refuses the account's own addresses: the organizer is not a guest.
///
/// # Errors
///
/// Returns [`CoreError::InvalidInput`] when a guest is one of `own`.
pub(crate) fn reject_own(guests: &[String], own: &[String]) -> Result<(), CoreError> {
    if guests.iter().any(|guest| own.contains(guest)) {
        return Err(CoreError::InvalidInput(
            "you are the organizer; leave your own address out of the guests".to_owned(),
        ));
    }
    Ok(())
}

/// One `local@domain`: no quotes, comments, display name, `:`, `;`, `,`, `?` or
/// control characters, so the text is safe as a `mailto:` value in an iCalendar line.
fn is_plain_address(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    let local_ok = !local.is_empty()
        && local.len() <= 64
        && !local.starts_with('.')
        && !local.ends_with('.')
        && !local.contains("..")
        && local
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-'".contains(&byte));
    let domain_ok = domain.len() <= 253
        && domain.contains('.')
        && domain.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        });
    local_ok && domain_ok
}

#[cfg(test)]
mod tests {
    use calcard::icalendar::{
        ICalendar, ICalendarComponent, ICalendarComponentType, ICalendarEntry,
        ICalendarParameterName, ICalendarProperty, ICalendarValue,
    };
    use ibridge_core::{CalendarProvider, CoreError, ETag, EventDraft, ResourcePath, UpdateScope};
    use ibridge_testkit::dav_mock::FakeCalDav;

    use crate::test_support::{setup, vcalendar};

    fn work() -> ResourcePath {
        ResourcePath::try_from("work/").expect("collection path")
    }

    fn with_guests(guests: &[&str]) -> EventDraft {
        EventDraft {
            summary: "Planning".to_owned(),
            description: None,
            start: "2026-12-10T15:00:00Z".to_owned(),
            end: "2026-12-10T15:30:00Z".to_owned(),
            time_zone: None,
            attendees: Some(guests.iter().map(|guest| (*guest).to_owned()).collect()),
        }
    }

    fn stored(fake: &FakeCalDav, path: &ResourcePath) -> ICalendar {
        let file = path.as_str().strip_prefix("work/").expect("work file");
        let text = fake.body("work", file).expect("the event was stored");
        ICalendar::parse(text).expect("the stored event parses")
    }

    fn event(ical: &ICalendar) -> &ICalendarComponent {
        ical.components
            .iter()
            .find(|component| component.component_type == ICalendarComponentType::VEvent)
            .expect("a VEVENT")
    }

    fn param(entry: &ICalendarEntry, name: &ICalendarParameterName) -> Option<String> {
        entry
            .parameter(name)
            .and_then(|value| value.as_text())
            .map(str::to_owned)
    }

    fn puts(fake: &FakeCalDav) -> usize {
        fake.requests()
            .iter()
            .filter(|request| request.method == "PUT")
            .count()
    }

    #[tokio::test]
    async fn create_with_guests_stores_the_organizer_and_one_attendee_per_guest() {
        let (fake, provider) = setup().await;
        let path = provider
            .create_event(
                &work(),
                &with_guests(&["Guest@Example.com", "two@example.org"]),
            )
            .await
            .expect("create with guests")
            .path;
        let stored = stored(&fake, &path);
        let event = event(&stored);
        let organizer = event
            .property(&ICalendarProperty::Organizer)
            .expect("an ORGANIZER");
        assert_eq!(
            organizer.calendar_address(),
            Some("organizer@example.com"),
            "the organizer is the preferred calendar address, not the Apple ID"
        );
        let guests: Vec<&ICalendarEntry> = event.properties(&ICalendarProperty::Attendee).collect();
        let addresses: Vec<&str> = guests
            .iter()
            .filter_map(|entry| entry.calendar_address())
            .collect();
        assert_eq!(addresses, ["guest@example.com", "two@example.org"]);
        for guest in guests {
            assert_eq!(
                param(guest, &ICalendarParameterName::Rsvp).as_deref(),
                Some("TRUE")
            );
            assert_eq!(
                param(guest, &ICalendarParameterName::Partstat).as_deref(),
                Some("NEEDS-ACTION")
            );
            assert_eq!(
                param(guest, &ICalendarParameterName::Role).as_deref(),
                Some("REQ-PARTICIPANT")
            );
        }
    }

    #[tokio::test]
    async fn create_without_guests_writes_no_organizer() {
        let (fake, provider) = setup().await;
        let mut draft = with_guests(&[]);
        let empty = provider
            .create_event(&work(), &draft)
            .await
            .expect("an empty guest list is no guests")
            .path;
        draft.attendees = None;
        let none = provider
            .create_event(&work(), &draft)
            .await
            .expect("no guest list")
            .path;
        for path in [empty, none] {
            let stored = stored(&fake, &path);
            let event = event(&stored);
            assert!(!event.has_property(&ICalendarProperty::Organizer));
            assert!(!event.has_property(&ICalendarProperty::Attendee));
        }
    }

    #[tokio::test]
    async fn create_dedupes_guests_ignoring_case() {
        let (fake, provider) = setup().await;
        let path = provider
            .create_event(&work(), &with_guests(&["a@example.com", "A@Example.COM"]))
            .await
            .expect("create")
            .path;
        let stored = stored(&fake, &path);
        assert_eq!(
            event(&stored)
                .properties(&ICalendarProperty::Attendee)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn create_refuses_bad_guest_addresses_and_writes_nothing() {
        let too_many: Vec<String> = (0..51).map(|n| format!("guest{n}@example.com")).collect();
        let too_many: Vec<&str> = too_many.iter().map(String::as_str).collect();
        let cases: Vec<(&str, Vec<&str>)> = vec![
            (
                "line break",
                vec!["a@example.com\r\nATTENDEE:mailto:evil@example.com"],
            ),
            ("line feed", vec!["a@example.com\nX-INJECTED:1"]),
            ("semicolon", vec!["a@example.com;ROLE=CHAIR"]),
            ("colon", vec!["mailto:a@example.com"]),
            ("quote", vec!["\"a\"@example.com"]),
            ("comma", vec!["a@example.com,b@example.com"]),
            ("two addresses", vec!["a@example.com b@example.com"]),
            ("display name", vec!["Ada <a@example.com>"]),
            ("no at sign", vec!["example.com"]),
            ("no domain dot", vec!["a@localhost"]),
            ("empty", vec!["  "]),
            ("own preferred address", vec!["Organizer@Example.com"]),
            ("own apple id", vec!["ada@icloud.com"]),
            ("fifty-one guests", too_many),
        ];
        for (name, guests) in cases {
            let (fake, provider) = setup().await;
            let error = provider
                .create_event(&work(), &with_guests(&guests))
                .await
                .expect_err(name);
            assert!(
                matches!(error, CoreError::InvalidInput(_)),
                "{name}: expected InvalidInput, got {error:?}"
            );
            assert_eq!(puts(&fake), 0, "{name}: nothing may be written");
            assert!(fake.files("work").is_empty(), "{name}: no event stored");
        }
    }

    #[tokio::test]
    async fn the_twenty_first_guest_adding_write_in_an_hour_fails_before_any_request() {
        let (fake, provider) = setup().await;
        for n in 0..20 {
            provider
                .create_event(&work(), &with_guests(&[&format!("guest{n}@example.com")]))
                .await
                .expect("within the hourly cap");
        }
        let before = fake.requests().len();
        let error = provider
            .create_event(&work(), &with_guests(&["late@example.com"]))
            .await
            .expect_err("over the hourly cap");
        assert!(
            matches!(error, CoreError::RateLimited { .. }),
            "expected RateLimited, got {error:?}"
        );
        assert_eq!(
            fake.requests().len(),
            before,
            "an over-cap write sends no request"
        );
        provider
            .create_event(&work(), &with_guests(&[]))
            .await
            .expect("a write with no guests is not counted");
    }

    #[tokio::test]
    async fn a_write_that_fails_gives_its_slot_back() {
        let (fake, provider) = setup().await;
        for n in 0..25 {
            fake.fail_next_put_with(500);
            provider
                .create_event(&work(), &with_guests(&[&format!("guest{n}@example.com")]))
                .await
                .expect_err("the server refuses the write");
        }
        provider
            .create_event(&work(), &with_guests(&["ok@example.com"]))
            .await
            .expect("failed writes did not use the cap");
    }

    #[tokio::test]
    async fn the_attendee_reader_returns_plain_addresses_for_icloud_principal_form() {
        let (fake, provider) = setup().await;
        let text = ibridge_testkit::fixtures::read("caldav", "event-with-guest.ics")
            .replace("\r\n", "\n")
            .replace('\n', "\r\n");
        fake.put("work", "guest.ics", &text);
        let event = provider
            .get_event(&ResourcePath::try_from("work/guest.ics").expect("path"))
            .await
            .expect("get the event");
        assert_eq!(
            event.attendees,
            ["organizer@example.com", "guest@example.com"]
        );
    }

    const OWN_ORGANIZER: &str = "ORGANIZER;CN=Me:mailto:organizer@example.com\n";

    /// Stores an event with `lines` between its fixed head and its end, and
    /// returns the path and etag.
    fn put_event(fake: &FakeCalDav, lines: &str) -> (ResourcePath, ETag) {
        let body = format!(
            "BEGIN:VEVENT\nUID:inv-1\nDTSTAMP:20261101T000000Z\n\
             DTSTART:20261210T150000Z\nDTEND:20261210T153000Z\nSUMMARY:Planning\n{lines}END:VEVENT"
        );
        let etag = fake.put("work", "inv.ics", &vcalendar(&body));
        (
            ResourcePath::try_from("work/inv.ics").expect("path"),
            ETag::try_from(etag.as_str()).expect("etag"),
        )
    }

    fn guests_only(guests: &[&str]) -> EventDraft {
        EventDraft {
            summary: String::new(),
            description: None,
            start: String::new(),
            end: String::new(),
            time_zone: None,
            attendees: Some(guests.iter().map(|guest| (*guest).to_owned()).collect()),
        }
    }

    fn sequence(component: &ICalendarComponent) -> i64 {
        component
            .property(&ICalendarProperty::Sequence)
            .and_then(|entry| entry.values.first())
            .and_then(ICalendarValue::as_integer)
            .unwrap_or(0)
    }

    fn partstat_of(component: &ICalendarComponent, address: &str) -> Option<String> {
        component
            .properties(&ICalendarProperty::Attendee)
            .find(|entry| entry.calendar_address() == Some(address))
            .and_then(|entry| param(entry, &ICalendarParameterName::Partstat))
    }

    fn guest_addresses(component: &ICalendarComponent) -> Vec<String> {
        component
            .properties(&ICalendarProperty::Attendee)
            .filter_map(|entry| entry.calendar_address().map(str::to_owned))
            .collect()
    }

    const TWO_GUESTS: &str = "ORGANIZER;CN=Me:mailto:organizer@example.com\n\
        ATTENDEE;RSVP=TRUE;PARTSTAT=ACCEPTED;ROLE=REQ-PARTICIPANT:mailto:a@example.com\n\
        ATTENDEE;RSVP=TRUE;PARTSTAT=DECLINED;ROLE=REQ-PARTICIPANT:mailto:b@example.com\n";

    #[tokio::test]
    async fn update_replaces_the_guest_list_and_retained_guests_keep_their_reply() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, TWO_GUESTS);
        provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["A@example.com", "c@example.com"]),
                &UpdateScope::Series,
            )
            .await
            .expect("replace the guests");
        let stored = stored(&fake, &path);
        let event = event(&stored);
        assert_eq!(guest_addresses(event), ["a@example.com", "c@example.com"]);
        assert_eq!(
            partstat_of(event, "a@example.com").as_deref(),
            Some("ACCEPTED")
        );
        assert_eq!(
            partstat_of(event, "c@example.com").as_deref(),
            Some("NEEDS-ACTION")
        );
        assert_eq!(sequence(event), 1, "a guest change raises SEQUENCE");
    }

    #[tokio::test]
    async fn update_with_the_same_guests_changes_nothing_about_them_and_keeps_sequence() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, TWO_GUESTS);
        provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["b@example.com", "a@example.com"]),
                &UpdateScope::Series,
            )
            .await
            .expect("same guests");
        let stored = stored(&fake, &path);
        let event = event(&stored);
        assert_eq!(sequence(event), 0);
        assert_eq!(
            partstat_of(event, "b@example.com").as_deref(),
            Some("DECLINED")
        );
    }

    #[tokio::test]
    async fn an_empty_guest_list_removes_every_guest() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, TWO_GUESTS);
        provider
            .update_event(&path, &etag, &guests_only(&[]), &UpdateScope::Series)
            .await
            .expect("remove the guests");
        let stored = stored(&fake, &path);
        let event = event(&stored);
        assert_eq!(guest_addresses(event), Vec::<String>::new());
        assert_eq!(sequence(event), 1);
    }

    /// A weekly event whose second occurrence moved and carries its own guest lines.
    const WITH_OVERRIDE: &str = "RRULE:FREQ=WEEKLY;COUNT=3\n\
        ORGANIZER;CN=Me:mailto:organizer@example.com\n\
        ATTENDEE;RSVP=TRUE;PARTSTAT=ACCEPTED;ROLE=REQ-PARTICIPANT:mailto:a@example.com\n\
        ATTENDEE;RSVP=TRUE;PARTSTAT=DECLINED;ROLE=REQ-PARTICIPANT:mailto:b@example.com\n\
        END:VEVENT\nBEGIN:VEVENT\nUID:inv-1\nDTSTAMP:20261101T000000Z\n\
        RECURRENCE-ID:20261217T150000Z\nDTSTART:20261217T160000Z\nDTEND:20261217T163000Z\n\
        SUMMARY:Planning\nSEQUENCE:2\n\
        ORGANIZER;CN=Me:mailto:organizer@example.com\n\
        ATTENDEE;RSVP=TRUE;PARTSTAT=TENTATIVE;ROLE=REQ-PARTICIPANT:mailto:a@example.com\n\
        ATTENDEE;RSVP=TRUE;PARTSTAT=DECLINED;ROLE=REQ-PARTICIPANT:mailto:b@example.com\n";

    #[tokio::test]
    async fn a_series_guest_change_reaches_the_moved_occurrences_too() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, WITH_OVERRIDE);
        provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["a@example.com", "c@example.com"]),
                &UpdateScope::Series,
            )
            .await
            .expect("replace the guests of the series");
        let stored = stored(&fake, &path);
        let overrides: Vec<_> = stored
            .components
            .iter()
            .filter(|c| c.has_property(&ICalendarProperty::RecurrenceId))
            .collect();
        assert_eq!(overrides.len(), 1);
        let moved = overrides[0];
        assert_eq!(guest_addresses(moved), ["a@example.com", "c@example.com"]);
        assert_eq!(
            partstat_of(moved, "a@example.com").as_deref(),
            Some("TENTATIVE"),
            "a retained guest keeps the reply given for that occurrence"
        );
        assert_eq!(
            sequence(moved),
            3,
            "the occurrence's own SEQUENCE is raised"
        );
        assert_eq!(sequence(event(&stored)), 1);
    }

    #[tokio::test]
    async fn a_guestless_event_gains_an_organizer_with_its_first_guests() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, "");
        provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["a@example.com"]),
                &UpdateScope::Series,
            )
            .await
            .expect("add a guest");
        let stored = stored(&fake, &path);
        let event = event(&stored);
        assert_eq!(
            event
                .property(&ICalendarProperty::Organizer)
                .and_then(ICalendarEntry::calendar_address),
            Some("organizer@example.com")
        );
        assert_eq!(guest_addresses(event), ["a@example.com"]);
        assert_eq!(sequence(event), 1);
    }

    #[tokio::test]
    async fn guest_changes_are_refused_on_an_event_someone_else_organizes() {
        let others = [
            (
                "a mailto organizer",
                "ORGANIZER:mailto:boss@other.example\n",
            ),
            (
                "an iCloud organizer",
                "ORGANIZER;CN=Boss;EMAIL=boss@other.example:/aTOKEN/principal/\n",
            ),
        ];
        for (name, organizer) in others {
            let (fake, provider) = setup().await;
            let (path, etag) = put_event(&fake, organizer);
            let before = fake.body("work", "inv.ics");
            let error = provider
                .update_event(
                    &path,
                    &etag,
                    &guests_only(&["a@example.com"]),
                    &UpdateScope::Series,
                )
                .await
                .expect_err(name);
            assert!(
                matches!(error, CoreError::InvalidInput(_)),
                "{name}: expected InvalidInput, got {error:?}"
            );
            assert_eq!(puts(&fake), 0, "{name}: no write reached the server");
            assert_eq!(fake.body("work", "inv.ics"), before, "{name}: unchanged");
        }
    }

    #[tokio::test]
    async fn an_icloud_principal_organizer_that_is_the_account_may_change_guests() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(
            &fake,
            "ORGANIZER;CN=Me;EMAIL=organizer@example.com:/aTOKEN/principal/\n",
        );
        provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["a@example.com"]),
                &UpdateScope::Series,
            )
            .await
            .expect("the organizer is the account");
        let stored = stored(&fake, &path);
        assert_eq!(guest_addresses(event(&stored)), ["a@example.com"]);
    }

    #[tokio::test]
    async fn guests_with_an_occurrence_scope_are_invalid_before_any_request() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, "RRULE:FREQ=DAILY;COUNT=3\n");
        let before = fake.requests().len();
        let error = provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["a@example.com"]),
                &UpdateScope::Occurrence {
                    recurrence_id: "2026-12-11T15:00:00Z".to_owned(),
                },
            )
            .await
            .expect_err("guests belong to the whole series");
        assert!(matches!(error, CoreError::InvalidInput(_)), "got {error:?}");
        assert_eq!(fake.requests().len(), before);
    }

    #[tokio::test]
    async fn an_update_without_attendees_leaves_the_guests_untouched() {
        let (fake, provider) = setup().await;
        let (path, etag) = put_event(&fake, TWO_GUESTS);
        let before = stored(&fake, &path);
        let rename = EventDraft {
            summary: "Renamed".to_owned(),
            attendees: None,
            ..guests_only(&[])
        };
        provider
            .update_event(&path, &etag, &rename, &UpdateScope::Series)
            .await
            .expect("rename");
        let after = stored(&fake, &path);
        let keep = |ical: &ICalendar| -> Vec<ICalendarEntry> {
            event(ical)
                .entries
                .iter()
                .filter(|entry| {
                    matches!(
                        entry.name,
                        ICalendarProperty::Attendee | ICalendarProperty::Organizer
                    )
                })
                .cloned()
                .collect()
        };
        assert_eq!(keep(&after), keep(&before));
        assert_eq!(sequence(event(&after)), 0);
    }

    #[tokio::test]
    async fn the_twenty_first_guest_adding_update_fails_before_any_request() {
        let (fake, provider) = setup().await;
        let (path, mut etag) = put_event(&fake, OWN_ORGANIZER);
        for n in 0..20 {
            let fresh = provider
                .update_event(
                    &path,
                    &etag,
                    &guests_only(&[&format!("guest{n}@example.com")]),
                    &UpdateScope::Series,
                )
                .await
                .expect("within the cap");
            etag = fresh;
        }
        let before = fake.requests().len();
        let error = provider
            .update_event(
                &path,
                &etag,
                &guests_only(&["late@example.com"]),
                &UpdateScope::Series,
            )
            .await
            .expect_err("over the cap");
        assert!(
            matches!(error, CoreError::RateLimited { .. }),
            "got {error:?}"
        );
        assert_eq!(fake.requests().len(), before);
        provider
            .update_event(&path, &etag, &guests_only(&[]), &UpdateScope::Series)
            .await
            .expect("removing every guest is not guest-adding");
    }
}
