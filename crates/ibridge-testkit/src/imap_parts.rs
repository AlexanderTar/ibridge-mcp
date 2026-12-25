// SPDX-License-Identifier: Apache-2.0

//! Messages with attachments for the IMAP fake, with the `BODYSTRUCTURE` and part bodies a
//! server answers a partial fetch from.

use base64::Engine as _;
use imap_codec::imap_types::fetch::{MacroOrMessageDataItemNames, MessageDataItemName, Section};

/// One leaf part of a `multipart/mixed` message.
pub(crate) struct Leaf {
    content_type: &'static str,
    subtype: &'static str,
    name: &'static str,
    /// `7BIT` or `BASE64`.
    encoding: &'static str,
    /// The body as stored, so already base64 text for a `BASE64` part.
    body: Vec<u8>,
}

impl Leaf {
    pub(crate) fn text_attachment(name: &'static str, text: &str) -> Self {
        Self {
            content_type: "text",
            subtype: "plain",
            name,
            encoding: "7BIT",
            body: text.as_bytes().to_vec(),
        }
    }

    pub(crate) fn raw(subtype: &'static str, name: &'static str, body: Vec<u8>) -> Self {
        Self {
            content_type: "application",
            subtype,
            name,
            encoding: "7BIT",
            body,
        }
    }

    pub(crate) fn base64(
        content_type: &'static str,
        subtype: &'static str,
        name: &'static str,
        decoded: &[u8],
        wrapped: Wrap,
    ) -> Self {
        Self {
            content_type,
            subtype,
            name,
            encoding: "BASE64",
            body: wrapped.encode(decoded),
        }
    }

    /// The part's own header block, ended by a blank line, as `BODY[<n>.MIME]` returns it.
    fn mime_header(&self) -> Vec<u8> {
        format!("{}\r\n", self.headers()).into_bytes()
    }

    fn headers(&self) -> String {
        let charset = if self.content_type == "text" {
            "; charset=utf-8"
        } else {
            ""
        };
        let encoding = if self.encoding == "BASE64" {
            "Content-Transfer-Encoding: base64\r\n"
        } else {
            ""
        };
        format!(
            "Content-Type: {}/{}{charset}\r\n{encoding}Content-Disposition: attachment; filename=\"{}\"\r\n",
            self.content_type, self.subtype, self.name
        )
    }

    fn structure(&self) -> String {
        let params = if self.content_type == "text" {
            r#"("charset" "utf-8")"#
        } else {
            "NIL"
        };
        let lines = if self.content_type == "text" {
            format!(" {}", self.body.split(|byte| *byte == b'\n').count())
        } else {
            String::new()
        };
        format!(
            r#"("{}" "{}" {params} NIL NIL "{}" {}{lines} NIL ("attachment" ("filename" "{}")) NIL)"#,
            self.content_type,
            self.subtype,
            self.encoding,
            self.body.len(),
            self.name
        )
    }
}

/// How a base64 body is wrapped.
#[derive(Clone, Copy)]
pub(crate) enum Wrap {
    /// Lines of this many characters, each ended by CRLF, the last one shorter.
    Lines(usize),
    /// Lines that differ in length, as a hand-written encoder might produce.
    Ragged,
}

impl Wrap {
    fn encode(self, decoded: &[u8]) -> Vec<u8> {
        let text = base64::engine::general_purpose::STANDARD.encode(decoded);
        let mut out = Vec::with_capacity(text.len() + text.len() / 40);
        let mut rest = text.as_bytes();
        let mut step = 0_usize;
        while !rest.is_empty() {
            let width = match self {
                Self::Lines(width) => width,
                Self::Ragged => [76, 64, 72, 60][step % 4],
            };
            let (line, tail) = rest.split_at(width.min(rest.len()));
            out.extend_from_slice(line);
            rest = tail;
            if !rest.is_empty() {
                out.extend(b"\r\n");
            }
            step += 1;
        }
        out
    }
}

/// A message, its `BODYSTRUCTURE` and the stored body of each of its parts.
pub(crate) struct Built {
    pub(crate) raw: Vec<u8>,
    structure: String,
    parts: Vec<Vec<u8>>,
    mime_headers: Vec<Vec<u8>>,
}

/// A `multipart/mixed` message of `leaves`, part numbers 1, 2, and so on.
pub(crate) fn mixed(headers: &str, leaves: &[Leaf]) -> Built {
    let mut raw = format!(
        "{headers}MIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n"
    )
    .into_bytes();
    for leaf in leaves {
        raw.extend(b"--b\r\n");
        raw.extend(leaf.headers().as_bytes());
        raw.extend(b"\r\n");
        raw.extend_from_slice(&leaf.body);
        raw.extend(b"\r\n");
    }
    raw.extend(b"--b--");
    let children: String = leaves.iter().map(Leaf::structure).collect();
    Built {
        raw,
        structure: format!(r#"({children} "mixed" ("boundary" "b") NIL NIL NIL)"#),
        parts: leaves.iter().map(|leaf| leaf.body.clone()).collect(),
        mime_headers: leaves.iter().map(Leaf::mime_header).collect(),
    }
}

/// Deterministic bytes that use every value, so a wrong offset shows.
#[must_use]
pub fn pattern_bytes(len: usize) -> Vec<u8> {
    (0..len)
        .map(|index| u8::try_from((index * 7 + index / 251) % 256).unwrap_or(0))
        .collect()
}

/// One `BODY[<path>]` or `BODY[<path>.MIME]` item: the path, whether it is `.MIME`, and the
/// origin octet and length of its partial.
type Wanted = (Vec<u32>, bool, Option<(u32, u32)>);

/// What a `UID FETCH` asks of a part: the structure and partial section bodies.
pub(crate) struct PartRequest {
    structure: bool,
    /// Part number path, whether it is the `.MIME` header, and the origin octet and length of
    /// each `BODY[<path>]<origin.length>`.
    sections: Vec<Wanted>,
}

impl PartRequest {
    /// `None` when the request wants neither the structure nor a numbered section.
    pub(crate) fn of(items: &MacroOrMessageDataItemNames<'_>) -> Option<Self> {
        let MacroOrMessageDataItemNames::MessageDataItemNames(names) = items else {
            return None;
        };
        let structure = names
            .iter()
            .any(|name| matches!(name, MessageDataItemName::BodyStructure));
        let sections: Vec<_> = names
            .iter()
            .filter_map(|name| {
                let MessageDataItemName::BodyExt {
                    section: Some(section),
                    partial,
                    ..
                } = name
                else {
                    return None;
                };
                let (part, mime) = match section {
                    Section::Part(part) => (part, false),
                    Section::Mime(part) => (part, true),
                    _ => return None,
                };
                Some((
                    part.0.as_ref().iter().map(|number| number.get()).collect(),
                    mime,
                    partial.map(|(origin, length)| (origin, length.get())),
                ))
            })
            .collect();
        (structure || !sections.is_empty()).then_some(Self {
            structure,
            sections,
        })
    }
}

/// The untagged `FETCH` line for `uid`. A section `built` does not have comes back `NIL`.
pub(crate) fn fetch_line(seq: u32, uid: u32, built: &Built, request: &PartRequest) -> Vec<u8> {
    let mut out = format!("* {seq} FETCH (UID {uid}").into_bytes();
    if request.structure {
        out.extend(format!(" BODYSTRUCTURE {}", built.structure).as_bytes());
    }
    for (path, mime, partial) in &request.sections {
        let list = if *mime {
            &built.mime_headers
        } else {
            &built.parts
        };
        let body = match path.as_slice() {
            [number] => number
                .checked_sub(1)
                .and_then(|index| list.get(usize::try_from(index).unwrap_or(usize::MAX))),
            _ => None,
        };
        let name: Vec<String> = path.iter().map(ToString::to_string).collect();
        let mut name = name.join(".");
        if *mime {
            name.push_str(".MIME");
        }
        let Some(body) = body else {
            out.extend(format!(" BODY[{name}] NIL").as_bytes());
            continue;
        };
        let (origin, slice) = match partial {
            Some((origin, length)) => {
                let start = usize::try_from(*origin)
                    .unwrap_or(usize::MAX)
                    .min(body.len());
                let end = start
                    .saturating_add(usize::try_from(*length).unwrap_or(usize::MAX))
                    .min(body.len());
                (format!("<{origin}>"), &body[start..end])
            }
            None => (String::new(), body.as_slice()),
        };
        out.extend(format!(" BODY[{name}]{origin} {{{}}}\r\n", slice.len()).as_bytes());
        out.extend_from_slice(slice);
    }
    out.extend(b")\r\n");
    out
}
