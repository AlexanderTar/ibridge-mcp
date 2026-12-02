// SPDX-License-Identifier: Apache-2.0

//! One page of a binary attachment, read with partial fetches of its part.
//!
//! The server never stores mail, so a page cannot lean on an earlier call: it asks IMAP for
//! the structure of the message and then for just the encoded bytes the page needs
//! (`BODY.PEEK[<part>]<origin.length>`). A base64 part is mapped from decoded offsets to
//! lines of encoded text. Anything this cannot read with certainty (a text part, an encoding
//! other than base64 or an identity one, lines of different lengths) comes back as `None`,
//! and the caller reads the whole message as before.

use async_imap::imap_proto::{
    AttributeValue, BodyStructure, ContentEncoding, MessageSection, Response, SectionPath,
};
use base64::Engine as _;
use ibridge_core::{
    Attachment, AttachmentInfo, AttachmentRead, CoreError, MessageId, NATIVE_IMAGE_MAX_BYTES,
    is_native_image,
};

use super::fetch::{FetchedAttachment, select};
use super::pool::{Connect, Lease};
use crate::mime;

/// Bytes of the part read to find how its lines are wrapped. RFC 5322 caps a line at 998.
const PROBE: usize = 1_000;

/// What the structure says about the part.
enum Shape {
    /// Not a leaf, or not there, or not described.
    Missing,
    /// Text parts keep their scalar windows.
    Text,
    Binary {
        encoding: Encoding,
        octets: usize,
    },
}

/// How much of the part a read takes.
#[derive(Clone, Copy)]
enum Window {
    /// One page.
    Page,
    /// The whole part if it is at most [`NATIVE_IMAGE_MAX_BYTES`], otherwise one page.
    Image,
}

impl Window {
    /// Decoded bytes to take from a part of `size`.
    fn bytes(self, size: usize) -> usize {
        match self {
            Self::Image if size <= NATIVE_IMAGE_MAX_BYTES => size,
            Self::Image | Self::Page => mime::BINARY_WINDOW,
        }
    }
}

/// How a binary part is stored.
#[derive(Clone, Copy)]
enum Encoding {
    Base64,
    /// 7bit, 8bit or binary: the stored bytes are the file.
    Identity,
}

/// Reads one page of `part` from `offset`: 16 KiB, or the whole file when `read` allows it and
/// the part is a native image that fits.
///
/// `Ok(None)` means this route cannot read the part and the whole message must be read.
pub(super) async fn read_page<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
    part: &str,
    offset: usize,
    read: AttachmentRead,
) -> Result<Option<FetchedAttachment>, CoreError> {
    let Some(path) = section_path(part) else {
        return Ok(None);
    };
    select(lease, id).await?;
    let Some(head) = fetch_head(lease, id, part, &path).await? else {
        return Ok(None);
    };
    let (encoding, octets) = match head.shape {
        Shape::Binary { encoding, octets } => (encoding, octets),
        // A text part, or a part this cannot place: the whole message says which, and
        // answers `NotFound` for a part that is not an attachment.
        Shape::Text | Shape::Missing => return Ok(None),
    };
    let (Some(header), Some(probe)) = (head.header, head.probe) else {
        return Ok(None);
    };
    let Some(info) = mime::part_info(&header, part, 0) else {
        return Ok(None);
    };
    let window =
        if read == AttachmentRead::WholeImage && offset == 0 && is_native_image(&info.content_type)
        {
            Window::Image
        } else {
            Window::Page
        };
    let page = if probe.len() >= octets {
        whole_in_probe(&probe[..octets], encoding, offset, window)
    } else {
        match encoding {
            Encoding::Base64 => {
                base64_page(lease, id, part, &probe, octets, offset, window).await?
            }
            Encoding::Identity => identity_page(lease, id, part, octets, offset, window).await?,
        }
    };
    let Some(page) = page else {
        return Ok(None);
    };
    Ok(Some(FetchedAttachment {
        attachment: Attachment {
            info: AttachmentInfo {
                size: page.size,
                ..info
            },
            text: None,
            bytes: Some(page.bytes),
        },
        next_offset: page.next_offset,
    }))
}

struct Page {
    bytes: Vec<u8>,
    next_offset: Option<usize>,
    /// The whole part, decoded.
    size: u64,
}

impl Page {
    /// The page of `decoded[offset..]`, or one with no bytes past the end.
    fn of(size: usize, offset: usize, window: usize, bytes: Vec<u8>) -> Self {
        let end = offset.saturating_add(window).min(size);
        Self {
            bytes,
            next_offset: (end < size).then_some(end),
            size: u64::try_from(size).unwrap_or(u64::MAX),
        }
    }
}

fn whole_in_probe(part: &[u8], encoding: Encoding, offset: usize, window: Window) -> Option<Page> {
    let decoded = match encoding {
        Encoding::Base64 => decode(part.iter().copied())?,
        Encoding::Identity => part.to_vec(),
    };
    let window = window.bytes(decoded.len());
    let start = offset.min(decoded.len());
    let end = start.saturating_add(window).min(decoded.len());
    Some(Page::of(
        decoded.len(),
        start,
        window,
        decoded[start..end].to_vec(),
    ))
}

async fn identity_page<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
    part: &str,
    octets: usize,
    offset: usize,
    window: Window,
) -> Result<Option<Page>, CoreError> {
    let window = window.bytes(octets);
    let start = offset.min(octets);
    let length = window.min(octets - start);
    if length == 0 {
        return Ok(Some(Page::of(octets, start, window, Vec::new())));
    }
    let Some(mut read) = fetch_ranges(lease, id, part, &[(start, length)]).await? else {
        return Ok(None);
    };
    let bytes = read.remove(0);
    Ok((bytes.len() == length).then(|| Page::of(octets, start, window, bytes)))
}

/// Maps decoded offsets to lines of base64 text, reads those lines and the last one (which
/// tells the padding, so the exact decoded size), and decodes the page.
///
/// A read that may take the whole image reads the last line first, to know the size before
/// it asks for the data.
async fn base64_page<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
    part: &str,
    probe: &[u8],
    octets: usize,
    offset: usize,
    want: Window,
) -> Result<Option<Page>, CoreError> {
    let Some(layout) = Layout::of(probe, octets) else {
        return Ok(None);
    };
    let stride = layout.line + layout.eol;
    let tail_start = octets.saturating_sub(stride + 2);
    let tail_range = (tail_start, octets - tail_start);
    let mut size = None;
    if matches!(want, Window::Image) {
        let Some(mut read) = fetch_ranges(lease, id, part, &[tail_range]).await? else {
            return Ok(None);
        };
        let Some(known) = layout.decoded_size(&read.remove(0), octets) else {
            return Ok(None);
        };
        size = Some(known);
    }
    let window = size.map_or(mime::BINARY_WINDOW, |size| want.bytes(size));
    let per_line = layout.line / 4 * 3;
    let first_line = offset / per_line;
    let start = first_line.saturating_mul(stride);
    let last_line = offset.saturating_add(window).saturating_sub(1) / per_line;
    let end = last_line
        .saturating_add(1)
        .saturating_mul(stride)
        .min(octets);
    let mut ranges = Vec::new();
    if size.is_none() {
        ranges.push(tail_range);
    }
    if start < end {
        ranges.push((start, end - start));
    }
    let Some(mut read) = fetch_ranges(lease, id, part, &ranges).await? else {
        return Ok(None);
    };
    let size = if let Some(size) = size {
        size
    } else {
        let Some(size) = layout.decoded_size(&read.remove(0), octets) else {
            return Ok(None);
        };
        size
    };
    if offset >= size {
        return Ok(Some(Page::of(size, size, window, Vec::new())));
    }
    let Some(encoded) = read.pop() else {
        return Ok(None);
    };
    if !layout.is_wrapped_like(&encoded) {
        return Ok(None);
    }
    let Some(decoded) = decode(encoded.iter().copied()) else {
        return Ok(None);
    };
    let skip = offset - first_line * per_line;
    let take = window.min(size - offset);
    let Some(bytes) = decoded.get(skip..skip + take) else {
        return Ok(None);
    };
    Ok(Some(Page::of(size, offset, window, bytes.to_vec())))
}

/// How the base64 text of one part is wrapped: every line is `line` characters, then `eol`
/// bytes of line break, except the last.
struct Layout {
    line: usize,
    eol: usize,
}

impl Layout {
    fn of(probe: &[u8], octets: usize) -> Option<Self> {
        let at = probe
            .iter()
            .position(|byte| matches!(byte, b'\n' | b'\r'))?;
        let eol = if probe[at..].starts_with(b"\r\n") {
            2
        } else if probe[at] == b'\n' {
            1
        } else {
            return None;
        };
        (at > 0 && at.is_multiple_of(4) && octets > at).then_some(Self { line: at, eol })
    }

    /// The decoded size of the part, from its last `line + eol + 2` bytes. `None` when the
    /// part does not fit the layout, so offsets cannot be mapped.
    fn decoded_size(&self, tail: &[u8], octets: usize) -> Option<usize> {
        let stride = self.line + self.eol;
        let (body, trailing) = strip_eol(tail);
        let total = octets - trailing;
        let last = body
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(body, |at| &body[at + 1..]);
        let rest = total.checked_sub(last.len())?;
        // Whole lines come before the last one, and the last is not longer than a line.
        let fits =
            (1..=self.line).contains(&last.len()) && rest >= stride && rest.is_multiple_of(stride);
        let chars = (rest / stride) * self.line + last.len();
        let padding = last.iter().rev().take_while(|byte| **byte == b'=').count();
        (fits && chars.is_multiple_of(4) && padding <= 2).then(|| chars / 4 * 3 - padding)
    }

    /// Whether `encoded` is a run of whole lines, as the layout says.
    fn is_wrapped_like(&self, encoded: &[u8]) -> bool {
        let (encoded, _) = strip_eol(encoded);
        let lines: Vec<&[u8]> = encoded.split(|byte| *byte == b'\n').collect();
        let last = lines.len() - 1;
        lines.iter().enumerate().all(|(index, line)| {
            let line = if self.eol == 2 && index < last {
                match line.strip_suffix(b"\r") {
                    Some(line) => line,
                    None => return false,
                }
            } else {
                line
            };
            if index < last {
                line.len() == self.line
            } else {
                line.len() <= self.line
            }
        })
    }
}

/// `bytes` without one line break at the end, and how many bytes that was.
fn strip_eol(bytes: &[u8]) -> (&[u8], usize) {
    if let Some(body) = bytes.strip_suffix(b"\r\n") {
        (body, 2)
    } else if let Some(body) = bytes.strip_suffix(b"\n") {
        (body, 1)
    } else {
        (bytes, 0)
    }
}

fn decode(encoded: impl Iterator<Item = u8>) -> Option<Vec<u8>> {
    let clean: Vec<u8> = encoded.filter(|byte| !byte.is_ascii_whitespace()).collect();
    base64::engine::general_purpose::STANDARD.decode(clean).ok()
}

/// `2` or `1.2` as numbers. `None` for anything that is not a section number.
fn section_path(part: &str) -> Option<Vec<u32>> {
    part.split('.')
        .map(|number| number.parse::<u32>().ok().filter(|number| *number > 0))
        .collect()
}

/// What `UID FETCH` said about the part: its shape, its own headers and its first bytes.
struct Head {
    shape: Shape,
    header: Option<Vec<u8>>,
    probe: Option<Vec<u8>>,
}

/// `Ok(None)` when the reply could not be parsed, so the whole message must be read.
async fn fetch_head<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
    part: &str,
    path: &[u32],
) -> Result<Option<Head>, CoreError> {
    let command = format!(
        "UID FETCH {} (BODYSTRUCTURE BODY.PEEK[{part}.MIME] BODY.PEEK[{part}]<0.{PROBE}>)",
        id.uid.get()
    );
    let mut head = Head {
        shape: Shape::Missing,
        header: None,
        probe: None,
    };
    let reply = lease
        .run(&command, |response| {
            let Response::Fetch(_, attributes) = response else {
                return;
            };
            let for_this_message = attributes.iter().any(
                |attribute| matches!(attribute, AttributeValue::Uid(uid) if *uid == id.uid.get()),
            );
            if !for_this_message {
                return;
            }
            for attribute in attributes {
                match attribute {
                    AttributeValue::BodyStructure(structure) => {
                        head.shape = shape_at(structure, path);
                    }
                    AttributeValue::BodySection {
                        section: Some(SectionPath::Part(numbers, text)),
                        data: Some(data),
                        ..
                    } if numbers == path => match text {
                        Some(MessageSection::Mime) => head.header = Some(data.to_vec()),
                        None => head.probe = Some(data.to_vec()),
                        Some(_) => {}
                    },
                    _ => {}
                }
            }
        })
        .await?;
    Ok((!reply.unparsed).then_some(head))
}

fn shape_at(structure: &BodyStructure<'_>, path: &[u32]) -> Shape {
    match (structure, path) {
        // A message that is not multipart has one section, `1`.
        (BodyStructure::Basic { .. } | BodyStructure::Text { .. }, [1]) => leaf(structure),
        (BodyStructure::Multipart { bodies, .. }, [first, rest @ ..]) => {
            let Some(child) = usize::try_from(*first)
                .ok()
                .and_then(|number| number.checked_sub(1))
                .and_then(|index| bodies.get(index))
            else {
                return Shape::Missing;
            };
            if rest.is_empty() {
                leaf(child)
            } else {
                shape_at(child, rest)
            }
        }
        _ => Shape::Missing,
    }
}

fn leaf(structure: &BodyStructure<'_>) -> Shape {
    match structure {
        BodyStructure::Text { .. } => Shape::Text,
        BodyStructure::Basic { other, .. } | BodyStructure::Message { other, .. } => {
            let octets = usize::try_from(other.octets).unwrap_or(usize::MAX);
            match other.transfer_encoding {
                ContentEncoding::Base64 => Shape::Binary {
                    encoding: Encoding::Base64,
                    octets,
                },
                ContentEncoding::SevenBit | ContentEncoding::EightBit | ContentEncoding::Binary => {
                    Shape::Binary {
                        encoding: Encoding::Identity,
                        octets,
                    }
                }
                // Quoted-printable and anything unknown are decoded from the whole message.
                _ => Shape::Text,
            }
        }
        BodyStructure::Multipart { .. } => Shape::Missing,
    }
}

/// Reads each `(origin, length)` of the part's encoded bytes, in one command. `Ok(None)`
/// when the reply could not be parsed or a range did not come back.
async fn fetch_ranges<C: Connect>(
    lease: &mut Lease<'_, C>,
    id: &MessageId,
    part: &str,
    ranges: &[(usize, usize)],
) -> Result<Option<Vec<Vec<u8>>>, CoreError> {
    let items: Vec<String> = ranges
        .iter()
        .map(|(origin, length)| format!("BODY.PEEK[{part}]<{origin}.{length}>"))
        .collect();
    let command = format!("UID FETCH {} ({})", id.uid.get(), items.join(" "));
    let path = section_path(part).unwrap_or_default();
    let mut found: Vec<(u32, Vec<u8>)> = Vec::new();
    let reply = lease
        .run(&command, |response| {
            let Response::Fetch(_, attributes) = response else {
                return;
            };
            let for_this_message = attributes.iter().any(
                |attribute| matches!(attribute, AttributeValue::Uid(uid) if *uid == id.uid.get()),
            );
            if !for_this_message {
                return;
            }
            for attribute in attributes {
                if let AttributeValue::BodySection {
                    section: Some(SectionPath::Part(numbers, None)),
                    index: Some(origin),
                    data: Some(data),
                } = attribute
                    && *numbers == path
                {
                    found.push((*origin, data.to_vec()));
                }
            }
        })
        .await?;
    if reply.unparsed {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(ranges.len());
    for (origin, _) in ranges {
        let origin = u32::try_from(*origin).ok();
        let Some(at) = found.iter().position(|(index, _)| Some(*index) == origin) else {
            return Ok(None);
        };
        out.push(found.swap_remove(at).1);
    }
    Ok(Some(out))
}
