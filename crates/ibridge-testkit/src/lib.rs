// SPDX-License-Identifier: Apache-2.0

//! Scripted protocol fakes, fixtures and test containers.

pub mod containers;
pub mod dav_mock;
pub mod fixtures;
pub mod http;
pub mod imap_fake;
mod imap_parts;
pub use imap_parts::pattern_bytes;
pub mod smtp_fake;
pub mod tls_fake;

#[cfg(test)]
mod tests {
    #[test]
    fn container_stubs_are_callable() {
        let _image = crate::containers::greenmail();
        crate::containers::radicale();
    }
}
