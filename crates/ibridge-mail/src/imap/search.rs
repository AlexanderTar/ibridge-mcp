// SPDX-License-Identifier: Apache-2.0

//! Mailbox search.

use std::collections::HashMap;

use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response};
use ibridge_core::{
    CoreError, MailSearch, MailboxPath, MessageId, MessageSummary, Uid, UidValidity,
};

/// One page of search hits. `warnings` counts messages skipped because they did not parse.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchPage {
    /// Hits, newest first.
    pub messages: Vec<MessageSummary>,
    /// Present when another page exists.
    pub next_cursor: Option<String>,
    /// Messages skipped while building this page.
    pub warnings: u32,
}

use super::mailbox::select_resolving;
use super::pool::{Connect, ImapPool};

const DEFAULT_LIMIT: u32 = 25;
const MAX_LIMIT: u32 = 100;

impl<C: Connect> ImapPool<C> {
    /// Searches one mailbox, newest first.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`] when the search cannot be run.
    pub async fn search(&self, query: &MailSearch) -> Result<SearchPage, CoreError> {
        let path = mailbox_path(self, query).await?;
        let mut lease = self.checkout().await?;
        let searched = search_with(&mut lease, query, &path).await;
        lease.settle(searched)
    }
}

async fn mailbox_path<C: Connect>(
    pool: &ImapPool<C>,
    query: &MailSearch,
) -> Result<MailboxPath, CoreError> {
    if let Some(path) = &query.mailbox {
        return Ok(path.clone());
    }
    if let Some(role) = query.role {
        let mailboxes = pool.list_mailboxes().await?;
        return mailboxes
            .into_iter()
            .find(|mailbox| mailbox.role == role)
            .map(|mailbox| mailbox.path)
            .ok_or(CoreError::NotFound);
    }
    MailboxPath::try_from("INBOX").map_err(|_| CoreError::NotFound)
}

async fn search_with<C: Connect>(
    lease: &mut super::pool::Lease<'_, C>,
    query: &MailSearch,
    path: &MailboxPath,
) -> Result<SearchPage, CoreError> {
    let criteria = criteria(query)?;
    let (selected, path) = select_resolving(lease, path).await?;
    let path = &path;
    let validity = selected
        .uid_validity
        .ok_or_else(|| CoreError::Protocol("imap command failed".to_owned()))?;
    let validity = UidValidity::try_from(validity)
        .map_err(|_| CoreError::Protocol("imap command failed".to_owned()))?;
    let mut uids = Vec::new();
    let searched = lease
        .run(&format!("UID SEARCH {criteria}"), |response| {
            if let Response::MailboxData(MailboxDatum::Search(ids)) = response {
                uids.extend(ids.iter().copied());
            }
        })
        .await?;
    let mut warnings = u32::from(searched.unparsed);
    if searched.unparsed || uids.is_empty() {
        return Ok(SearchPage {
            messages: Vec::new(),
            next_cursor: None,
            warnings,
        });
    }
    // No ENVELOPE here: iCloud writes a Message-ID that contains double quotes into it
    // unescaped, the parser stops at that line and every later hit is lost. The sender and
    // subject come from the bodies of the page instead, which arrive as literals.
    // ponytail: one UID FETCH for every search hit; chunk the set if a mailbox's search line exceeds the server command limit.
    let mut hits = Vec::new();
    let meta = lease
        .run(
            &format!("UID FETCH {} (UID INTERNALDATE FLAGS)", uid_list(&uids)),
            |response| {
                let Response::Fetch(_, attributes) = response else {
                    return;
                };
                match hit_from(attributes) {
                    Some(hit) => hits.push(hit),
                    None => warnings = warnings.saturating_add(skip_warnings(attributes)),
                }
            },
        )
        .await?;
    if meta.unparsed {
        warnings = warnings.saturating_add(1);
    }
    hits.sort_by(|left, right| right.unix.cmp(&left.unix).then(right.uid.cmp(&left.uid)));
    // A line the parser rejected closes the stream, so the bodies cannot be read: list the
    // hits read before it, without a sender or subject.
    if meta.unparsed {
        return page(path, validity, &hits, query, warnings, None);
    }
    let (start, end) = window(&hits, query)?;
    if start == end {
        return page(path, validity, &hits, query, warnings, None);
    }
    let page_uids: Vec<u32> = hits[start..end].iter().map(|hit| hit.uid).collect();
    let mut bodies = HashMap::new();
    let bodies_reply = lease
        .run(
            &format!("UID FETCH {} (BODY.PEEK[])", uid_list(&page_uids)),
            |response| {
                if let Some((uid, body)) = body_of(response) {
                    bodies.insert(uid, body);
                }
            },
        )
        .await?;
    if bodies_reply.unparsed {
        warnings = warnings.saturating_add(1);
    }
    page(path, validity, &hits, query, warnings, Some(&bodies))
}

struct Hit {
    uid: u32,
    unix: i64,
    day: String,
    unread: bool,
    flagged: bool,
}

fn uid_list(uids: &[u32]) -> String {
    uids.iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn skip_warnings(attributes: &[AttributeValue<'_>]) -> u32 {
    let has_uid = attributes
        .iter()
        .any(|attribute| matches!(attribute, AttributeValue::Uid(uid) if *uid != 0));
    let has_date = attributes.iter().any(|attribute| {
        matches!(
            attribute,
            AttributeValue::InternalDate(value)
                if unix_from_internal(value).is_some() && calendar_day(value).is_some()
        )
    });
    u32::from(!has_uid) + u32::from(!has_date)
}

fn hit_from(attributes: &[AttributeValue<'_>]) -> Option<Hit> {
    let uid = attributes.iter().find_map(|attribute| match attribute {
        AttributeValue::Uid(uid) if *uid != 0 => Some(*uid),
        _ => None,
    })?;
    let internal = attributes.iter().find_map(|attribute| match attribute {
        AttributeValue::InternalDate(value) => Some(value.as_ref()),
        _ => None,
    })?;
    let unix = unix_from_internal(internal)?;
    let day = calendar_day(internal)?;
    let flags = flag_names(attributes);
    Some(Hit {
        uid,
        unix,
        day,
        unread: !flags.iter().any(|flag| flag.eq_ignore_ascii_case("\\Seen")),
        flagged: flags
            .iter()
            .any(|flag| flag.eq_ignore_ascii_case("\\Flagged")),
    })
}

fn body_of(response: &Response<'_>) -> Option<(u32, Vec<u8>)> {
    let Response::Fetch(_, attributes) = response else {
        return None;
    };
    let uid = attributes.iter().find_map(|attribute| match attribute {
        AttributeValue::Uid(uid) => Some(*uid),
        _ => None,
    })?;
    let body = attributes.iter().find_map(|attribute| match attribute {
        AttributeValue::BodySection {
            section: None,
            data: Some(data),
            ..
        }
        | AttributeValue::Rfc822(Some(data)) => Some(data.to_vec()),
        _ => None,
    })?;
    Some((uid, body))
}

fn window(hits: &[Hit], query: &MailSearch) -> Result<(usize, usize), CoreError> {
    let limit = page_limit(query.limit);
    let start = match &query.cursor {
        None => 0,
        Some(cursor) => {
            let (unix, uid) = parse_cursor(cursor)?;
            hits.iter()
                .position(|hit| hit.unix < unix || (hit.unix == unix && hit.uid < uid))
                .unwrap_or(hits.len())
        }
    };
    Ok((start, start.saturating_add(limit).min(hits.len())))
}

fn page(
    path: &MailboxPath,
    validity: UidValidity,
    hits: &[Hit],
    query: &MailSearch,
    mut warnings: u32,
    bodies: Option<&HashMap<u32, Vec<u8>>>,
) -> Result<SearchPage, CoreError> {
    let (start, end) = window(hits, query)?;
    let mut messages = Vec::new();
    for hit in &hits[start..end] {
        let (from, subject) = match bodies {
            None => (String::new(), String::new()),
            Some(bodies) => {
                let Some(headers) = bodies
                    .get(&hit.uid)
                    .and_then(|bytes| crate::mime::search_headers(bytes))
                else {
                    warnings = warnings.saturating_add(1);
                    continue;
                };
                headers
            }
        };
        let uid = Uid::try_from(hit.uid)
            .map_err(|_| CoreError::Protocol("imap command failed".to_owned()))?;
        messages.push(MessageSummary {
            id: MessageId {
                mailbox: path.clone(),
                validity,
                uid,
            },
            from,
            subject,
            date: hit.day.clone(),
            unread: hit.unread,
            flagged: hit.flagged,
        });
    }
    let next_cursor = if end > start && end < hits.len() {
        Some(format!("{}:{}", hits[end - 1].unix, hits[end - 1].uid))
    } else {
        None
    };
    Ok(SearchPage {
        messages,
        next_cursor,
        warnings,
    })
}

fn page_limit(limit: u32) -> usize {
    let capped = if limit == 0 {
        DEFAULT_LIMIT
    } else {
        limit.min(MAX_LIMIT)
    };
    usize::try_from(capped).unwrap_or(usize::try_from(MAX_LIMIT).unwrap_or(25))
}

fn parse_cursor(cursor: &str) -> Result<(i64, u32), CoreError> {
    let Some((stamp, uid)) = cursor.rsplit_once(':') else {
        return Err(CoreError::InvalidInput(
            "search cursor is not valid".to_owned(),
        ));
    };
    let unix = stamp
        .parse()
        .map_err(|_| CoreError::InvalidInput("search cursor is not valid".to_owned()))?;
    let uid = uid
        .parse()
        .map_err(|_| CoreError::InvalidInput("search cursor is not valid".to_owned()))?;
    if uid == 0 {
        return Err(CoreError::InvalidInput(
            "search cursor is not valid".to_owned(),
        ));
    }
    Ok((unix, uid))
}

fn criteria(query: &MailSearch) -> Result<String, CoreError> {
    let mut parts = Vec::new();
    let mut charset = false;
    if let Some(from) = &query.from {
        let (quoted, non_ascii) = quote_atom(from)?;
        charset |= non_ascii;
        parts.push(format!("FROM {quoted}"));
    }
    if let Some(to) = &query.to {
        let (quoted, non_ascii) = quote_atom(to)?;
        charset |= non_ascii;
        parts.push(format!("TO {quoted}"));
    }
    if let Some(subject) = &query.subject {
        let (quoted, non_ascii) = quote_atom(subject)?;
        charset |= non_ascii;
        parts.push(format!("SUBJECT {quoted}"));
    }
    if let Some(text) = &query.text {
        let (quoted, non_ascii) = quote_atom(text)?;
        charset |= non_ascii;
        parts.push(format!("TEXT {quoted}"));
    }
    if let Some(since) = &query.since {
        parts.push(format!("SINCE {}", imap_date(since)?));
    }
    if let Some(before) = &query.before {
        parts.push(format!("BEFORE {}", imap_date(before)?));
    }
    if query.unread_only {
        parts.push("UNSEEN".to_owned());
    }
    if query.flagged_only {
        parts.push("FLAGGED".to_owned());
    }
    if parts.is_empty() {
        parts.push("ALL".to_owned());
    }
    if charset {
        parts.insert(0, "CHARSET UTF-8".to_owned());
    }
    Ok(parts.join(" "))
}

fn quote_atom(value: &str) -> Result<(String, bool), CoreError> {
    if value.chars().any(|ch| matches!(ch, '\r' | '\n' | '\0')) {
        return Err(CoreError::InvalidInput(
            "search text cannot contain a line break".to_owned(),
        ));
    }
    if !value.is_ascii() {
        // ponytail: literals are sent in the same write; switch to a continuation handshake if a server refuses to read the literal until it has sent `+`.
        return Ok((format!("{{{}}}\r\n{value}", value.len()), true));
    }
    let plain = !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'));
    if plain {
        return Ok((value.to_owned(), false));
    }
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    Ok((format!("\"{escaped}\""), false))
}

const BAD_DATE: &str = "search date must be YYYY-MM-DD or an RFC 3339 timestamp";

/// An IMAP `date` from `YYYY-MM-DD` or an RFC 3339 timestamp. The date is the one written,
/// so a clock time or an offset never moves it to another day.
fn imap_date(value: &str) -> Result<String, CoreError> {
    let bad = || CoreError::InvalidInput(BAD_DATE.to_owned());
    let (date, time) = match value.split_once(['T', 't', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (value, None),
    };
    if time.is_some_and(|time| !rfc3339_time(time)) {
        return Err(bad());
    }
    let mut parts = date.split('-');
    let (Some(year), Some(month), Some(day), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let digits = |text: &str, len: usize| {
        text.len() == len && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    if !digits(year, 4) || !digits(month, 2) || !digits(day, 2) {
        return Err(bad());
    }
    let day_num: u32 = day.parse().map_err(|_| bad())?;
    let month_name = match month {
        "01" => "Jan",
        "02" => "Feb",
        "03" => "Mar",
        "04" => "Apr",
        "05" => "May",
        "06" => "Jun",
        "07" => "Jul",
        "08" => "Aug",
        "09" => "Sep",
        "10" => "Oct",
        "11" => "Nov",
        "12" => "Dec",
        _ => return Err(bad()),
    };
    if !(1..=31).contains(&day_num) {
        return Err(bad());
    }
    Ok(format!("{day_num}-{month_name}-{year}"))
}

/// Two ASCII digits at `at`, as a number.
fn two_digits(bytes: &[u8], at: usize) -> Option<u32> {
    let pair = bytes.get(at..at + 2)?;
    pair.iter()
        .all(u8::is_ascii_digit)
        .then(|| u32::from(pair[0] - b'0') * 10 + u32::from(pair[1] - b'0'))
}

/// The part of an RFC 3339 timestamp after the date: `HH:MM:SS`, an optional fraction of a
/// second, and `Z` or a `+HH:MM` / `-HH:MM` offset.
fn rfc3339_time(time: &str) -> bool {
    let bytes = time.as_bytes();
    let clock = two_digits(bytes, 0).is_some_and(|hour| hour < 24)
        && bytes.get(2) == Some(&b':')
        && two_digits(bytes, 3).is_some_and(|minute| minute < 60)
        && bytes.get(5) == Some(&b':')
        && two_digits(bytes, 6).is_some_and(|second| second <= 60);
    if !clock {
        return false;
    }
    let mut rest = &bytes[8..];
    if let [b'.', fraction @ ..] = rest {
        let digits = fraction
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if digits == 0 {
            return false;
        }
        rest = &fraction[digits..];
    }
    match rest {
        [b'Z' | b'z'] => true,
        [b'+' | b'-', offset @ ..] => {
            offset.len() == 5
                && offset[2] == b':'
                && two_digits(offset, 0).is_some_and(|hours| hours < 24)
                && two_digits(offset, 3).is_some_and(|minutes| minutes < 60)
        }
        _ => false,
    }
}

fn flag_names<'a>(attributes: &'a [AttributeValue<'a>]) -> Vec<&'a str> {
    attributes
        .iter()
        .find_map(|attribute| match attribute {
            AttributeValue::Flags(flags) => {
                Some(flags.iter().map(AsRef::as_ref).collect::<Vec<_>>())
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn calendar_day(value: &str) -> Option<String> {
    let (day, month, year) = split_date(value)?;
    Some(format!("{year:04}-{month:02}-{day:02}"))
}

fn unix_from_internal(value: &str) -> Option<i64> {
    let (day, month, year) = split_date(value)?;
    let mut parts = value.split_whitespace();
    let _date = parts.next()?;
    let time = parts.next()?;
    let zone = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let mut clock = time.split(':');
    let hour: u32 = clock.next()?.parse().ok()?;
    let minute: u32 = clock.next()?.parse().ok()?;
    let second: u32 = clock.next()?.parse().ok()?;
    if clock.next().is_some() || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let offset = zone_offset(zone)?;
    let days = days_from_civil(year, month, day)?;
    let local = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600)?
        .checked_add(i64::from(minute) * 60)?
        .checked_add(i64::from(second))?;
    local.checked_sub(offset)
}

fn split_date(value: &str) -> Option<(u32, u32, i32)> {
    let date = value.split_whitespace().next()?;
    let mut parts = date.split('-');
    let day: u32 = parts.next()?.trim().parse().ok()?;
    let month = month_index(parts.next()?)?;
    let year: i32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || day == 0 || day > 31 {
        return None;
    }
    Some((day, month, year))
}

fn month_index(name: &str) -> Option<u32> {
    Some(match name {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

fn zone_offset(zone: &str) -> Option<i64> {
    let (sign, rest) = zone.split_at_checked(1)?;
    if rest.len() != 4 {
        return None;
    }
    let hours: i64 = rest[..2].parse().ok()?;
    let minutes: i64 = rest[2..].parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    let seconds = hours * 3_600 + minutes * 60;
    match sign {
        "+" => Some(seconds),
        "-" => Some(-seconds),
        _ => None,
    }
}

/// Days since the Unix epoch for a civil date. Howard Hinnant's `days_from_civil`.
fn days_from_civil(year: i32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) || day == 0 || day > 31 {
        return None;
    }
    let year = if month <= 2 {
        year.checked_sub(1)?
    } else {
        year
    };
    let era = year.div_euclid(400);
    let year_of_era = u64::try_from(year.checked_sub(era.checked_mul(400)?)?).ok()?;
    let month_prime = if month > 2 { month - 3 } else { month + 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era =
        year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + u64::from(day_of_year);
    let days = i64::from(era)
        .checked_mul(146_097)?
        .checked_add(i64::try_from(day_of_era).ok()?)?
        .checked_sub(719_468)?;
    Some(days)
}

#[cfg(test)]
mod tests {
    use ibridge_core::{CoreError, MailSearch, MailboxPath};
    use ibridge_testkit::imap_fake::FakeScript;

    use super::super::support::pool;

    fn query() -> MailSearch {
        MailSearch {
            mailbox: None,
            role: None,
            from: None,
            to: None,
            subject: None,
            text: None,
            since: None,
            before: None,
            unread_only: false,
            flagged_only: false,
            limit: 25,
            cursor: None,
        }
    }

    #[tokio::test]
    async fn search_builds_criteria() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (fake, pooled) = pool(FakeScript::default());
        let _page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                from: Some("ada@icloud.com".to_owned()),
                subject: Some("race".to_owned()),
                text: Some("calendar".to_owned()),
                since: Some("2026-11-01".to_owned()),
                before: Some("2026-11-15".to_owned()),
                unread_only: true,
                flagged_only: true,
                ..query()
            })
            .await
            .expect("search");
        let lines = fake.lines();
        let search = lines
            .iter()
            .find(|line| line.contains("SEARCH"))
            .map(String::as_str);
        let search = search.unwrap_or("");
        for needle in [
            "UID SEARCH",
            "FROM",
            "ada@icloud.com",
            "SUBJECT",
            "race",
            "TEXT",
            "calendar",
            "SINCE",
            "1-Nov-2026",
            "BEFORE",
            "15-Nov-2026",
            "UNSEEN",
            "FLAGGED",
        ] {
            assert!(
                search.contains(needle),
                "search criteria must include {needle}, line {search:?}, commands {lines:?}"
            );
        }
        assert!(
            lines.iter().any(|line| line.contains("INBOX")),
            "search selects the requested mailbox, commands {lines:?}"
        );
    }

    /// `since` and `before` take `YYYY-MM-DD` or an RFC 3339 timestamp, and use the date as
    /// the caller wrote it, whatever the clock time or offset.
    #[tokio::test]
    async fn search_dates_accept_a_day_or_an_rfc_3339_timestamp() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let accepted = [
            ("2026-11-01", "1-Nov-2026"),
            ("2026-11-01T00:00:00Z", "1-Nov-2026"),
            ("2026-11-01T23:59:59-05:00", "1-Nov-2026"),
            ("2026-12-31T23:30:00.250+14:00", "31-Dec-2026"),
            ("2026-11-09t07:05:00z", "9-Nov-2026"),
            ("2026-11-09 07:05:00Z", "9-Nov-2026"),
        ];
        let rejected = [
            "",
            "yesterday",
            "2026-11-01T",
            "2026-11-01T00:00:00",
            "2026-11-01T00:00Z",
            "2026-11-01T24:00:00Z",
            "2026-11-01T00:60:00Z",
            "2026-11-01T00:00:00+25:00",
            "2026-11-01T00:00:00Zjunk",
            "2026-13-01T00:00:00Z",
            "2026-11-32T00:00:00Z",
            "2026-11-1T00:00:00Z",
            "20261101T000000Z",
        ];
        let mut failures = Vec::new();
        for (given, expected) in accepted {
            for (keyword, since, before) in
                [("SINCE", Some(given), None), ("BEFORE", None, Some(given))]
            {
                let (fake, pooled) = pool(FakeScript::default());
                let searched = pooled
                    .search(&MailSearch {
                        mailbox: Some(inbox.clone()),
                        since: since.map(str::to_owned),
                        before: before.map(str::to_owned),
                        ..query()
                    })
                    .await;
                let wanted = format!("{keyword} {expected}");
                let sent = fake.lines().iter().any(|line| line.contains(&wanted));
                if searched.is_err() || !sent {
                    failures.push(format!(
                        "{given} as {keyword}: {searched:?}; sent {wanted:?}: {sent}"
                    ));
                }
            }
        }
        for given in rejected {
            let (_fake, pooled) = pool(FakeScript::default());
            let searched = pooled
                .search(&MailSearch {
                    mailbox: Some(inbox.clone()),
                    since: Some(given.to_owned()),
                    ..query()
                })
                .await;
            if !matches!(searched, Err(CoreError::InvalidInput(_))) {
                failures.push(format!("{given:?} must be invalid input, got {searched:?}"));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[tokio::test]
    async fn search_paginates_newest_first() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (_fake, pooled) = pool(FakeScript::default());
        let page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox.clone()),
                limit: 2,
                ..query()
            })
            .await
            .expect("first page");
        let uids: Vec<u32> = page
            .messages
            .iter()
            .map(|message| message.id.uid.get())
            .collect();
        assert_eq!(
            uids,
            vec![4, 2],
            "newest day first, and the higher uid first when the day matches"
        );
        let cursor = page
            .next_cursor
            .expect("the older message is on the next page");
        let rest = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                limit: 2,
                cursor: Some(cursor),
                ..query()
            })
            .await
            .expect("second page");
        let rest_uids: Vec<u32> = rest
            .messages
            .iter()
            .map(|message| message.id.uid.get())
            .collect();
        assert_eq!(rest_uids, vec![50], "the oldest message follows the cursor");
        assert!(rest.next_cursor.is_none(), "the last page has no cursor");
    }

    #[tokio::test]
    async fn search_refuses_a_value_that_breaks_out_of_the_command() {
        let (fake, pooled) = pool(FakeScript::default());
        let injected = "x\r\nA9 UID STORE 1:* +FLAGS (\\Deleted)\r\nA10 EXPUNGE";
        let error = pooled
            .search(&MailSearch {
                mailbox: Some(MailboxPath::try_from("INBOX").expect("inbox")),
                text: Some(injected.to_owned()),
                ..query()
            })
            .await
            .expect_err("a value with a line break is rejected");
        assert!(
            matches!(error, CoreError::InvalidInput(_)),
            "the value is invalid input, got {error:?}"
        );
        assert!(
            !fake.saw("UID STORE") && !fake.saw("EXPUNGE"),
            "the injected command must not be written"
        );
        let nul = pooled
            .search(&MailSearch {
                mailbox: Some(MailboxPath::try_from("INBOX").expect("inbox")),
                subject: Some("a\0b".to_owned()),
                ..query()
            })
            .await
            .expect_err("NUL is rejected");
        assert!(matches!(nul, CoreError::InvalidInput(_)), "got {nul:?}");
    }

    #[tokio::test]
    async fn search_sends_non_ascii_as_utf8_literals() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (fake, pooled) = pool(FakeScript::default());
        let _page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                subject: Some("für".to_owned()),
                ..query()
            })
            .await
            .expect("a non-ASCII subject is searchable");
        let search = fake
            .lines()
            .into_iter()
            .find(|line| line.contains("SEARCH"))
            .expect("a SEARCH command was sent");
        assert!(
            search.contains("CHARSET UTF-8"),
            "non-ASCII search uses CHARSET UTF-8, line {search:?}"
        );
        assert!(
            search.contains("für"),
            "the value is sent as UTF-8, line {search:?}"
        );
    }

    #[tokio::test]
    async fn search_fetches_bodies_for_the_page_only() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (fake, pooled) = pool(FakeScript::default());
        let _page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                limit: 2,
                ..query()
            })
            .await
            .expect("page");
        let lines = fake.lines();
        let metadata = lines
            .iter()
            .find(|line| line.contains("INTERNALDATE") && !line.contains("BODY"));
        assert!(
            metadata.is_some(),
            "ordering fetches metadata, not every body, commands {lines:?}"
        );
        let body = lines
            .iter()
            .find(|line| line.contains("BODY.PEEK"))
            .map_or("", String::as_str);
        assert!(
            !body.contains("50") && !body.contains('7'),
            "bodies are fetched for the page only, line {body:?}"
        );
    }

    #[tokio::test]
    async fn search_orders_by_full_internal_date() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (_fake, pooled) = pool(FakeScript {
            later_clock: true,
            ..FakeScript::default()
        });
        let page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                limit: 2,
                ..query()
            })
            .await
            .expect("page");
        let uids: Vec<u32> = page
            .messages
            .iter()
            .map(|message| message.id.uid.get())
            .collect();
        assert_eq!(
            uids,
            vec![2, 4],
            "the later clock time on the same day comes first"
        );
    }

    #[tokio::test]
    async fn search_counts_a_hit_without_a_date() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (_fake, pooled) = pool(FakeScript {
            missing_date: true,
            ..FakeScript::default()
        });
        let page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                ..query()
            })
            .await
            .expect("a hit without a date does not fail the search");
        let uids: Vec<u32> = page
            .messages
            .iter()
            .map(|message| message.id.uid.get())
            .collect();
        assert!(
            !uids.contains(&9),
            "the undated hit is skipped, got {uids:?}"
        );
        assert!(
            page.warnings >= 2,
            "the undated hit and the unreadable message are both warnings, got {}",
            page.warnings
        );
    }

    #[tokio::test]
    async fn search_keeps_every_hit_when_one_message_id_has_quotes_inside() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let found = |script: FakeScript| {
            let inbox = inbox.clone();
            async move {
                let (_fake, pooled) = pool(script);
                pooled
                    .search(&MailSearch {
                        mailbox: Some(inbox),
                        ..query()
                    })
                    .await
                    .expect("search")
            }
        };
        let plain = found(FakeScript::default()).await;
        let quoted = found(FakeScript {
            quoted_message_id: true,
            ..FakeScript::default()
        })
        .await;
        let summary = |page: &super::SearchPage| {
            page.messages
                .iter()
                .map(|message| (message.id.uid.get(), message.subject.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            summary(&quoted),
            summary(&plain),
            "one message whose Message-ID has quotes must not drop the hits after it"
        );
        assert_eq!(
            quoted.warnings, plain.warnings,
            "the message is readable, so it is not a warning"
        );
    }

    #[tokio::test]
    async fn search_lists_the_hits_read_before_an_unparsed_line() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (_fake, pooled) = pool(FakeScript {
            corrupt_fetch_after_first: true,
            ..FakeScript::default()
        });
        let page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                ..query()
            })
            .await
            .expect("one unparsed FETCH does not fail the search");
        assert_eq!(
            page.messages
                .iter()
                .map(|message| message.id.uid.get())
                .collect::<Vec<_>>(),
            vec![4],
            "the hit read before the bad line is still listed"
        );
        assert!(page.warnings >= 1, "the unparsed line is a warning");
    }

    #[tokio::test]
    async fn search_counts_an_unparsed_fetch() {
        let inbox = MailboxPath::try_from("INBOX").expect("inbox");
        let (_fake, pooled) = pool(FakeScript {
            corrupt_fetch: true,
            ..FakeScript::default()
        });
        let page = pooled
            .search(&MailSearch {
                mailbox: Some(inbox),
                ..query()
            })
            .await
            .expect("one unparsed FETCH does not fail the search");
        assert!(
            page.warnings >= 1,
            "the unparsed response is a warning, got {}",
            page.warnings
        );
    }
}
