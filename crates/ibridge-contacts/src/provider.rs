// SPDX-License-Identifier: Apache-2.0

//! The [`ContactsProvider`] implementation.

use ibridge_core::{
    Contact, ContactDraft, ContactList, ContactQuery, ContactUpdate, ContactsProvider, CoreError,
    Created, ETag, GroupChange, ResourcePath,
};

use crate::CardDavProvider;

impl ContactsProvider for CardDavProvider {
    async fn search(&self, query: &ContactQuery) -> Result<ContactList, CoreError> {
        self.search_contacts(query).await
    }

    async fn get(&self, path: &ResourcePath) -> Result<Contact, CoreError> {
        self.get_contact(path).await
    }

    async fn create(&self, draft: &ContactDraft) -> Result<Created, CoreError> {
        self.create_contact(draft).await
    }

    async fn update(
        &self,
        path: &ResourcePath,
        etag: &ETag,
        update: &ContactUpdate,
    ) -> Result<ETag, CoreError> {
        self.update_contact(path, etag, update).await
    }

    async fn delete(&self, path: &ResourcePath, etag: &ETag) -> Result<(), CoreError> {
        self.delete_contact(path, etag).await
    }

    async fn set_group_membership(
        &self,
        group: &ResourcePath,
        contact: &ResourcePath,
        change: GroupChange,
    ) -> Result<(), CoreError> {
        self.change_membership(group, contact, change).await
    }
}
