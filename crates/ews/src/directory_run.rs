// SPDX-FileCopyrightText: MailCraft contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A directory run for an Exchange server account: the calendar and contacts changes made here
//! go up, then the account's calendars and address books come down ([MS-OXWSCORE], [MS-OXWSCAL],
//! [MS-OXWSCONT]).
//!
//! It speaks through a [`Client`] over any [`HttpExchange`] and reads no clock and starts no
//! thread. A busy server is waited for as in a mail run ([`crate::run::sync_mail`]).
//!
//! **The calendar** is read as a `CalendarView` for the stretch asked for: a recurring series
//! comes as its occurrences, and the series itself is read beside them in a second pass so that
//! a rule the mailbox can keep is kept.
//!
//! **The address book** is read folder by folder: a `FindItem` of the contacts class lists which
//! contacts a folder has, and each is then read whole. Changes go up one at a time, each to the
//! version of the contact it was made to, as the calendar's do.
//!
//! **A shared mailbox open under the account** has its calendars read with the owner's sign-in by
//! putting its address in every folder request (`t:Mailbox`, [MS-OXWSFOLD]), never by an
//! administrator's right: the server answers only what the owner was given access to.

use std::collections::HashSet;
use std::sync::atomic::AtomicBool;

use mailcraft_model::contact_sync::{
    ContactChangeKind, ContactField, ContactOp, ContactOutcome, ContactResult, ContactsUploaded, FolderOwner, MAIN_FOLDER_NAME, RemoteContactFolder,
};
use mailcraft_model::remote::{
    CalendarsDownload, ContactsDownload, EventChangeKind, EventOp, EventOutcome, EventResult, EventsDownload, EventsUploaded, RemoteCalendar,
    RemoteContact, RemoteEvent, RemoteEventKind,
};

use crate::client::Client;
use crate::directory::{self, Answer};
use crate::error::ResponseCode;
use crate::folder::{DistinguishedFolder, FindFolder, FolderId, FolderInfo, GetFolder};
use crate::http::HttpExchange;
use crate::run::{Asked, Run, Stop};
use crate::soap::Element;

/// How many pages of one listing are followed.
const MAX_PAGES: usize = 200;
/// Most calendar folders a listing keeps, and most series one calendar's read keeps.
const MAX_FOLDERS_LISTED: usize = 1_000;
const MAX_SERIES: usize = 5_000;
/// Most `GetItem` requests one calendar's read makes ([`Run::read_whole`]): every event a read
/// keeps, and no more.
const MAX_GET_BATCHES: usize = mailcraft_model::remote::MAX_EVENTS.div_ceil(directory::GET_BATCH);
/// Most `GetItem` requests one contacts folder's read makes ([`Run::read_contacts_whole`]):
/// every contact a read keeps, and no more.
const MAX_CONTACT_BATCHES: usize = mailcraft_model::remote::MAX_CONTACTS.div_ceil(directory::GET_BATCH);

/// What one run may hold of the contacts it reads: their number across all its folders, and
/// the bytes of everything kept of them together. What a broken or hostile server can make a run read, it
/// would otherwise make it hold; a person's own address books stay far below this. Once a
/// budget is spent, what is left is not read and no folder's list is taken as whole.
const MAX_CONTACTS_RUN: usize = 10_000;
const MAX_CONTACT_BYTES_RUN: usize = 32 * 1024 * 1024;

/// What a run still has room for, spent as contacts come in.
#[derive(Clone, Copy)]
struct ContactsRoom {
    contacts: usize,
    bytes: usize,
}

impl ContactsRoom {
    fn new() -> ContactsRoom {
        ContactsRoom { contacts: MAX_CONTACTS_RUN, bytes: MAX_CONTACT_BYTES_RUN }
    }

    /// Take one contact's room: false when the run has read enough, and then the room is spent
    /// whole, so that nothing more is read in this run.
    fn spend(&mut self, contact: &RemoteContact) -> bool {
        let bytes = kept_bytes(contact);
        if self.contacts == 0 || bytes > self.bytes {
            self.contacts = 0;
            return false;
        }
        self.contacts = self.contacts.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes);
        true
    }

    /// Whether no contact at all fits any more: none may be taken, or no room is left for the
    /// smallest one.
    fn spent(&self) -> bool {
        self.contacts == 0 || self.bytes < kept_bytes(&RemoteContact::default())
    }
}
/// The bytes a contact holds: every string kept of it, each with what a string itself takes.
fn kept_bytes(c: &RemoteContact) -> usize {
    let names = [&c.id, &c.change_key, &c.display_name, &c.first, &c.middle, &c.last, &c.nickname, &c.company, &c.title, &c.department, &c.notes];
    let labeled = c.emails.iter().chain(&c.phones).flat_map(|e| [&e.label, &e.value]);
    let addresses = c.addresses.iter().flat_map(|a| [&a.label, &a.street, &a.city, &a.region, &a.postal_code, &a.country]);
    let lists = c.websites.iter().chain(c.categories.iter().flatten());
    names.into_iter().chain(labeled).chain(addresses).chain(lists).fold(0, |sum, s| sum.saturating_add(s.len()).saturating_add(size_of::<String>()))
}
/// What one run may hold of the events it reads: their number across all its calendars, and the
/// bytes of everything kept of them together. Each calendar is bounded on its own
/// ([`mailcraft_model::remote::MAX_EVENTS`], and each event's text and lists by the reader), but
/// a broken or hostile server listing many full calendars would make one run hold them all at
/// once. A person's own calendars stay far below this. Once the budget is spent, what is left is
/// not read, and neither the calendar list nor any download cut short is taken as whole.
const MAX_EVENTS_RUN: usize = 50_000;
const MAX_EVENT_BYTES_RUN: usize = 64 * 1024 * 1024;

/// What a run still has room for, spent as events come in.
#[derive(Clone, Copy)]
pub(crate) struct EventsRoom {
    events: usize,
    bytes: usize,
}

impl EventsRoom {
    pub(crate) fn new() -> EventsRoom {
        EventsRoom { events: MAX_EVENTS_RUN, bytes: MAX_EVENT_BYTES_RUN }
    }

    /// Take one event's room: false when the run has read enough, and then the room is spent
    /// whole, so that nothing more is read in this run.
    fn spend(&mut self, event: &RemoteEvent) -> bool {
        if self.events == 0 || !self.spend_bytes(event_bytes(event)) {
            self.events = 0;
            return false;
        }
        self.events = self.events.saturating_sub(1);
        true
    }

    /// Take `bytes` more of what is kept of events already taken: false when they don't fit,
    /// and then the room is spent whole.
    fn spend_bytes(&mut self, bytes: usize) -> bool {
        if bytes > self.bytes {
            self.events = 0;
            return false;
        }
        self.bytes = self.bytes.saturating_sub(bytes);
        true
    }

    /// Whether no event at all fits any more: none may be taken, or no room is left for the
    /// smallest one.
    pub(crate) fn spent(&self) -> bool {
        self.events == 0 || self.bytes < event_bytes(&RemoteEvent::default())
    }
}

/// The bytes an event holds: the event itself, and every string and list kept of it.
fn event_bytes(e: &RemoteEvent) -> usize {
    let text = |s: &String| s.len().saturating_add(size_of::<String>());
    let address = |a: &mailcraft_model::Address| text(&a.name).saturating_add(text(&a.email));
    let strings = [&e.id, &e.change_key, &e.uid, &e.title, &e.location, &e.description, &e.start_zone, &e.end_zone, &e.series, &e.token];
    let own = strings
        .into_iter()
        .chain(&e.categories)
        .chain(e.online.iter().map(|o| &o.join_url))
        .fold(size_of::<RemoteEvent>(), |sum, s| sum.saturating_add(text(s)));
    let people = e.attendees.iter().map(|a| address(&a.address).saturating_add(size_of::<mailcraft_model::Attendee>()));
    let proposals = e.proposals.iter().map(|p| address(&p.from).saturating_add(size_of::<mailcraft_model::remote::RemoteProposal>()));
    let rule = e.recurrence.iter().map(|r| r.by_day.len().saturating_mul(size_of::<mailcraft_time::Weekday>()));
    people.chain(proposals).chain(rule).chain(e.organizer.iter().map(address)).fold(own, usize::saturating_add)
}
/// Most changes one run carries of each kind.
const MAX_CHANGES: usize = 5_000;

/// Read the directory of `request`: the changes first, then the folders and what they hold.
pub async fn sync_directory<E: HttpExchange>(
    client: &Client,
    exchange: &E,
    request: &mailcraft_model::sync::EwsDirectoryRequest,
    cancel: &AtomicBool,
    wait: &mut dyn FnMut(u32) -> bool,
) -> mailcraft_model::sync::EwsDirectoryResult {
    let mut run = Run {
        client,
        exchange,
        cancel,
        wait,
        shape: crate::items::Shape::Full,
        flag_lacking: false,
        preview_lacking: false,
        read_unsaid: false,
        own: Default::default(),
        reread_folders: false,
        needs_change_key: false,
        recipients_unsaid: false,
        one_at_a_time: crate::run::ONE_AT_A_TIME,
        page: crate::run::PAGE,
        page_said: false,
        store: crate::folder::Store::Primary,
        on_screen: &crate::run::no_folder,
    };
    let mut out = mailcraft_model::sync::EwsDirectoryResult {
        account: request.account,
        email: request.email.clone(),
        url: request.url.clone(),
        username: request.username.clone(),
        ..Default::default()
    };
    if let Err(stop) = run.directory(request, &mut out).await {
        // (A run stopped part way lists only some of the calendars: none is taken for gone.)
        if let Some(list) = out.calendars.as_mut() {
            list.complete = false;
        }
        match stop {
            Asked::Stop(why) => stop_line(why, &mut out),
            Asked::Code(_) | Asked::Bad | Asked::TooLarge | Asked::Lost | Asked::Unreadable => {
                out.errors.push("The server's answer for the directory couldn't be used".to_owned());
            }
        }
    }
    out.errors.truncate(mailcraft_model::sync::MAX_EWS_ERRORS);
    out
}

/// What a stop says, in words that name nothing of the server.
fn stop_line(stop: Stop, out: &mut mailcraft_model::sync::EwsDirectoryResult) {
    match stop {
        Stop::Cancelled => {}
        Stop::Auth => out.auth_refused = true,
        Stop::Busy(seconds) => out.busy_for = Some(seconds.max(1)),
        Stop::Tls => out.errors.push("Couldn't set up a secure connection with the server".to_owned()),
        Stop::Unreachable => out.errors.push("Couldn't reach the server".to_owned()),
        Stop::Line(text) => out.errors.push(text.to_owned()),
    }
}

impl<E: HttpExchange> Run<'_, E> {
    async fn directory(
        &mut self,
        request: &mailcraft_model::sync::EwsDirectoryRequest,
        out: &mut mailcraft_model::sync::EwsDirectoryResult,
    ) -> Result<(), Asked> {
        let mailbox = request.mailbox.trim();
        let mailbox = (!mailbox.is_empty()).then_some(mailbox);
        // What was changed here goes first, as mail does.
        if let Some(upload) = &request.changes {
            let mut uploaded = EventsUploaded { account: request.account, email: request.email.clone(), ..Default::default() };
            let owner = mailcraft_model::Address::new(&request.name, &request.email);
            let mut pushing =
                Pushing { zone: &upload.zone, owner: &owner, mailbox: mailbox.unwrap_or(""), before: Default::default(), after: Default::default() };
            let mut stopped: Option<Stop> = None;
            for op in upload.ops.iter().take(MAX_CHANGES) {
                if let Some(stop) = &stopped {
                    // (The run stopped: the rest are not tried, and wait for the next.)
                    uploaded.outcomes.push(refusal(EventOutcome { op: op.clone(), ..Default::default() }, Asked::Stop(stop.clone())));
                    continue;
                }
                let (outcome, stop) = self.push_event(op, &mut pushing).await;
                uploaded.outcomes.push(outcome);
                stopped = stop;
            }
            out.uploaded = Some(uploaded);
            if let Some(stop) = stopped {
                return Err(Asked::Stop(stop));
            }
        }
        if let Some(upload) = &request.contact_changes {
            let mut uploaded = ContactsUploaded { account: request.account, email: request.email.clone(), ..Default::default() };
            let mut stopped: Option<Stop> = None;
            for op in upload.ops.iter().take(MAX_CHANGES) {
                if let Some(stop) = &stopped {
                    // (The run stopped: the rest are not tried, and wait for the next.) A create
                    // never sent must not take the unnamed Done meant for one whose connection
                    // died after the request went out: it waits in the queue like the rest.
                    let outcome = if matches!(op.kind, ContactChangeKind::Create) && matches!(stop, Stop::Unreachable | Stop::Tls) {
                        ContactOutcome {
                            op: op.clone(),
                            result: ContactResult::Failed,
                            error: "the server couldn't be reached".to_owned(),
                            ..Default::default()
                        }
                    } else {
                        refusal_contact(ContactOutcome { op: op.clone(), ..Default::default() }, Asked::Stop(stop.clone()))
                    };
                    uploaded.outcomes.push(outcome);
                    continue;
                }
                let (outcome, stop) = self.push_contact(op, mailbox.unwrap_or("")).await;
                uploaded.outcomes.push(outcome);
                stopped = stop;
            }
            out.contacts_uploaded = Some(uploaded);
            if let Some(stop) = stopped {
                return Err(Asked::Stop(stop));
            }
        }
        // The account's calendars: a refused or changed item is then read as the server has it.
        if request.calendars {
            match self.read_calendars(request, mailbox, out).await {
                Ok(()) => {}
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                Err(_) => out.errors.push("Couldn't read the calendars from the server".to_owned()),
            }
        }
        // The account's address books, the same way.
        if request.contacts {
            match self.read_contacts(request, mailbox, out).await {
                Ok(()) => {}
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                Err(_) => out.errors.push("Couldn't read the contacts from the server".to_owned()),
            }
        }
        Ok(())
    }

    /// The folders of one class: the default one (`well_known`) first, then every other folder of
    /// `class` below the top of the mailbox, and whether that list is whole. One in Deleted Items
    /// (a calendar the owner deleted elsewhere goes there, and stays until it is emptied) is not
    /// live, and is left out; when which those are can't be told, the list isn't whole, so nothing
    /// here goes for not being in it.
    async fn folders_of(
        &mut self,
        well_known: DistinguishedFolder,
        class: &str,
        mailbox: Option<&str>,
    ) -> Result<(Option<FolderInfo>, Vec<FolderInfo>, bool), Asked> {
        let mut get = GetFolder::new(&[well_known]).full();
        if let Some(address) = mailbox {
            get = get.in_mailbox(address);
        }
        let default = match self
            .ask(&get.element(), &|reply| {
                let mut answers = get.answer(reply)?;
                if answers.len() != 1 {
                    return Err(crate::Error::Unexpected);
                }
                answers.pop().ok_or(crate::Error::Unexpected)?
            })
            .await
        {
            Ok(folder) => Some(folder),
            Err(Asked::Code(ResponseCode::FolderNotFound | ResponseCode::NonExistentMailbox)) => None,
            Err(other) => return Err(other),
        };
        let (deleted, deleted_told) = self.deleted_of(class, mailbox).await?;
        let mut all: Vec<FolderInfo> = Vec::new();
        let mut complete = false;
        let mut whole_so_far = deleted_told;
        let mut offset = 0u32;
        for _ in 0..MAX_PAGES {
            let mut find = FindFolder::new(DistinguishedFolder::MessageRoot, true, offset, 512);
            if let Some(address) = mailbox {
                find = find.in_mailbox(address);
            }
            let page = match self.ask(&find.element(), &|reply| find.answer(reply)).await {
                Ok(page) => page,
                // (A server that lets the owner into the folder it is given but not list the
                // mailbox — Grommunio does — still has that folder.)
                Err(Asked::Code(ResponseCode::AccessDenied | ResponseCode::FolderNotFound | ResponseCode::NonExistentMailbox))
                    if mailbox.is_some() && default.is_some() =>
                {
                    let default = default.clone().into_iter().collect::<Vec<_>>();
                    return Ok((default.first().cloned(), default, false));
                }
                Err(other) => return Err(other),
            };
            let before = page.listed;
            // (One the server listed that couldn't be read: the list isn't whole.)
            let unread = page.folders.len() < page.listed;
            all.extend(page.folders.into_iter().filter(|folder| folder.class.eq_ignore_ascii_case(class) && !deleted.contains(&folder.id)));
            if all.len() > MAX_FOLDERS_LISTED {
                // (A mailbox with more calendars than are kept: what was listed is not the whole.)
                all.truncate(MAX_FOLDERS_LISTED);
                break;
            }
            if page.last || before == 0 {
                complete = page.last && !unread && whole_so_far;
                break;
            }
            whole_so_far &= !unread;
            offset = offset.saturating_add(u32::try_from(before).unwrap_or(u32::MAX));
        }
        // The default calendar first, wherever the listing put it: it is never the one left out
        // when there are more calendars than are kept (CodeRabbit on #962).
        if let Some(default) = &default {
            all.retain(|folder| folder.id != default.id);
            all.insert(0, default.clone());
        }
        Ok((default, all, complete))
    }

    /// The folders of `class` anywhere in Deleted Items, and whether that is all of them.
    async fn deleted_of(&mut self, class: &str, mailbox: Option<&str>) -> Result<(HashSet<FolderId>, bool), Asked> {
        let mut deleted = HashSet::new();
        let mut offset = 0u32;
        for _ in 0..MAX_PAGES {
            let mut find = FindFolder::new(DistinguishedFolder::DeletedItems, true, offset, 512);
            if let Some(address) = mailbox {
                find = find.in_mailbox(address);
            }
            let page = match self.ask(&find.element(), &|reply| find.answer(reply)).await {
                Ok(page) => page,
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                Err(_) => {
                    log::info!("ews: the folders in Deleted Items couldn't be listed; the folder list is not taken as whole");
                    return Ok((deleted, false));
                }
            };
            // (One listed that couldn't be read may be one of them.)
            let whole = page.folders.len() >= page.listed;
            for folder in page.folders.into_iter().filter(|folder| folder.class.eq_ignore_ascii_case(class)) {
                if deleted.len() >= MAX_FOLDERS_LISTED {
                    return Ok((deleted, false));
                }
                deleted.insert(folder.id);
            }
            if !whole {
                return Ok((deleted, false));
            }
            if page.last || page.listed == 0 {
                return Ok((deleted, page.last));
            }
            offset = offset.saturating_add(u32::try_from(page.listed).unwrap_or(u32::MAX));
        }
        Ok((deleted, false))
    }

    /// The account's calendars and their events in `request.from..request.to`, into `out`. A
    /// calendar whose events can't be read is said and left as it is here; the others are read.
    async fn read_calendars(
        &mut self,
        request: &mailcraft_model::sync::EwsDirectoryRequest,
        mailbox: Option<&str>,
        out: &mut mailcraft_model::sync::EwsDirectoryResult,
    ) -> Result<(), Asked> {
        let (default, folders, complete) = self.folders_of(DistinguishedFolder::Calendar, directory::CALENDAR_CLASS, mailbox).await?;
        let mut list = CalendarsDownload {
            account: request.account,
            email: request.email.clone(),
            complete: complete && folders.len() <= mailcraft_model::remote::MAX_REMOTE_CALENDARS,
            ..Default::default()
        };
        // (The stretch as asked for: a request's own check keeps it ordered and bounded.)
        let (from, to) = (request.from, request.to.max(request.from.saturating_add(1)));
        let mut room = EventsRoom::new();
        for folder in folders.iter().take(mailcraft_model::remote::MAX_REMOTE_CALENDARS) {
            let main = default.as_ref().is_some_and(|default| default.id == folder.id);
            // (The main calendar's events come with no calendar id, as a Microsoft account's do;
            // the list names it by its real id, and `apply_calendars` makes its origin empty.)
            let remote_id = if main { String::new() } else { folder.id.as_str().to_owned() };
            list.calendars.push(RemoteCalendar {
                id: folder.id.as_str().to_owned(),
                name: if main { String::new() } else { clean_name(&folder.display_name) },
                group: "My Calendars".to_owned(),
                rights: folder.rights,
                main,
                ..Default::default()
            });
            if room.spent() {
                // (The run holds as many events as one run may: this calendar is left unread, and
                // no list is taken as whole, so nothing here is removed for not being read.)
                list.complete = false;
                continue;
            }
            let known: &[String] = request.series.iter().find(|ask| ask.calendar == remote_id).map(|ask| ask.series.as_slice()).unwrap_or_default();
            match self.read_events(folder, &remote_id, from, to, mailbox.is_some(), known, &mut room).await {
                Ok(mut download) => {
                    download.account = request.account;
                    download.email = request.email.clone();
                    out.events.push(download);
                }
                Err(Asked::Stop(stop)) => {
                    out.calendars = Some(list);
                    return Err(Asked::Stop(stop));
                }
                // (One calendar that can't be read keeps what is here of it; the others are read.)
                Err(_) => {
                    list.complete = false;
                    out.errors.push("Couldn't read a calendar from the server".to_owned());
                }
            }
        }
        if room.spent() {
            list.complete = false;
        }
        out.calendars = Some(list);
        Ok(())
    }

    /// The account's contacts, folder by folder, into `out`. A folder whose contacts can't be
    /// read is said and left as it is here; the others are read. No list says the whole mailbox
    /// was read — when the folders or a folder's contacts aren't whole, its downloads say so.
    async fn read_contacts(
        &mut self,
        request: &mailcraft_model::sync::EwsDirectoryRequest,
        mailbox: Option<&str>,
        out: &mut mailcraft_model::sync::EwsDirectoryResult,
    ) -> Result<(), Asked> {
        let (default, folders, listed) = self.folders_of(DistinguishedFolder::Contacts, directory::CONTACTS_CLASS, mailbox).await?;
        // (More folders than one read keeps: which are missing is not known, so no folder's list
        // may remove contacts here.)
        let whole_books = listed && folders.len() <= mailcraft_model::contact_sync::MAX_CONTACT_FOLDERS;
        let mut listed_books: Vec<String> = Vec::new();
        let mut room = ContactsRoom::new();
        for folder in folders.iter().take(mailcraft_model::contact_sync::MAX_CONTACT_FOLDERS) {
            let main = default.as_ref().is_some_and(|default| default.id == folder.id);
            // (The main folder is named by nothing of its own, as a Microsoft account's contacts
            // are; the list still carries the name the server gives it.)
            let book = RemoteContactFolder {
                id: if main { String::new() } else { folder.id.as_str().to_owned() },
                name: clean_book_name(&folder.display_name),
                parent: String::new(),
                owner: FolderOwner::Own,
                writable: folder.rights.can_edit(),
            };
            // (Listed is listed: a book the server names counts as present even when its
            // contacts can't be read — a failed read must not remove a book.)
            listed_books.push(book.id.clone());
            if room.spent() {
                // (The run holds as many contacts as one run may: this folder is left unread,
                // and an unread list removes nothing here.)
                out.contacts.push(ContactsDownload {
                    account: request.account,
                    email: request.email.clone(),
                    complete: false,
                    contacts: Vec::new(),
                    folder: Some(book),
                    read_at: request.read_at,
                    ..Default::default()
                });
                continue;
            }
            match self.read_book(folder, mailbox, &mut room).await {
                Ok((contacts, complete)) => out.contacts.push(ContactsDownload {
                    account: request.account,
                    email: request.email.clone(),
                    complete: whole_books && complete,
                    contacts,
                    folder: Some(book),
                    read_at: request.read_at,
                    ..Default::default()
                }),
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                // (One folder that can't be read keeps what is here of it; the others are read.)
                Err(_) => out.errors.push("Couldn't read the contacts of a folder from the server".to_owned()),
            }
        }
        if whole_books {
            // (The whole set of books, kept apart from what was read of them: a book the server
            // no longer lists is gone, and the merge may say so; a partial listing says nothing.)
            out.contact_listed = vec![mailcraft_model::sync::JmapContactPlace { owner: FolderOwner::Own, state: String::new(), books: listed_books }];
        }
        Ok(())
    }

    /// One contacts folder: its contacts, and whether the folder's whole list of them is here.
    async fn read_book(&mut self, folder: &FolderInfo, mailbox: Option<&str>, room: &mut ContactsRoom) -> Result<(Vec<RemoteContact>, bool), Asked> {
        // A list says only which contacts the folder has; each is then read whole.
        let mut ids: Vec<(String, String)> = Vec::new();
        let mut offset = 0u32;
        let mut capped = false;
        let mut listed = false;
        for _ in 0..MAX_PAGES {
            let find = directory::FindContacts::new(folder.id.as_str(), offset, directory::MAX_PAGE);
            let find = match mailbox {
                Some(address) => find.in_mailbox(address),
                None => find,
            };
            let page = self.ask(&find.element(), &|reply| find.answer(reply)).await?;
            // (A contact the server listed that couldn't be read: the list isn't whole.)
            capped |= page.ids.len() < page.contacts;
            for contact in page.ids {
                if ids.len() < mailcraft_model::remote::MAX_CONTACTS {
                    ids.push(contact);
                } else {
                    // (More than are read: the list is not whole.)
                    capped = true;
                }
            }
            // (By what the server listed, read or not: a contact that can't be read is neither
            // asked for twice nor the end of the listing.)
            if page.last || page.listed == 0 {
                listed = page.last && !capped;
                break;
            }
            offset = offset.saturating_add(u32::try_from(page.listed).unwrap_or(u32::MAX));
        }
        if room.spent() {
            // (The run has read enough: the listed contacts are left, and the list is not whole.)
            return Ok((Vec::new(), false));
        }
        let (contacts, whole) = self.read_contacts_whole(&ids, room).await?;
        Ok((contacts, listed && whole))
    }

    /// The contacts `ids` names, read whole, [`directory::GET_BATCH`] to a request and at most
    /// [`MAX_CONTACT_BATCHES`] requests; and whether every one was. One the server says it no
    /// longer has is simply not in the list, which is whole without it. One whose answer can't be
    /// read leaves the list not whole — never the end of the run.
    async fn read_contacts_whole(&mut self, ids: &[(String, String)], room: &mut ContactsRoom) -> Result<(Vec<RemoteContact>, bool), Asked> {
        let mut out = Vec::new();
        let mut whole = true;
        // (The run holds as many contacts as one run may: what is left of the folder is not
        // read and the list is not whole.)
        let mut out_of_room = false;
        let mut batches = ids.chunks(directory::GET_BATCH);
        'batches: for batch in batches.by_ref().take(MAX_CONTACT_BATCHES) {
            if out_of_room || room.spent() {
                whole = false;
                break;
            }
            let get = directory::GetContactItems::new(batch);
            whole &= get.ids().len() == batch.len();
            if get.ids().is_empty() {
                continue;
            }
            match self.ask(&get.element(), &|reply| get.answer(reply)).await {
                Ok(items) => {
                    for item in items {
                        match item {
                            directory::GotContact::Item(contact) => {
                                if room.spend(&contact) {
                                    out.push(*contact);
                                } else {
                                    out_of_room = true;
                                    break;
                                }
                            }
                            // (Listed a moment ago and gone now: the server hasn't it, and a
                            // whole list says so.)
                            directory::GotContact::Gone => {}
                            // (The server has it and wouldn't say how: the list isn't whole.)
                            directory::GotContact::Failed => whole = false,
                        }
                    }
                }
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                // An answer that can't be used (too big, too many parts, one contact the reader
                // won't take): read again one at a time, as the calendar's read does.
                Err(_) if get.ids().len() > 1 && self.one_at_a_time > 0 => {
                    log::info!("ews contacts: a batch of contacts couldn't be read whole; read one at a time");
                    let mut any = false;
                    for id in get.ids() {
                        // (Past what is asked so in a run: the rest isn't read, nor whole.)
                        let Some(left) = self.one_at_a_time.checked_sub(1) else {
                            whole = false;
                            break;
                        };
                        self.one_at_a_time = left;
                        let one = directory::GetContactItems::new(&[(id.clone(), String::new())]);
                        match self.ask(&one.element(), &|reply| one.answer(reply)).await {
                            Ok(items) => {
                                any |= items.iter().any(|item| !matches!(item, directory::GotContact::Failed));
                                for item in items {
                                    match item {
                                        directory::GotContact::Item(contact) => {
                                            if room.spend(&contact) {
                                                out.push(*contact);
                                            } else {
                                                out_of_room = true;
                                                break;
                                            }
                                        }
                                        directory::GotContact::Gone => {}
                                        directory::GotContact::Failed => whole = false,
                                    }
                                }
                            }
                            Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                            Err(_) => whole = false,
                        }
                        if out_of_room {
                            break;
                        }
                    }
                    if !any {
                        self.one_at_a_time = 0;
                    }
                }
                Err(_) => {
                    log::info!("ews contacts: a contact couldn't be read whole");
                    whole = false;
                }
            }
            if out_of_room {
                whole = false;
                break 'batches;
            }
        }
        // (More than are read in one run: the rest wait for the next.)
        whole &= batches.next().is_none();
        Ok((out, whole))
    }

    /// One calendar's events in `from..to`: the series themselves (their rules, and the days
    /// changed or left out of them), then a `CalendarView` of the stretch. `known`: the series
    /// the mailbox expects in it, which are asked about by name when the read doesn't bring them.
    /// `room`: what the run may still hold; a read it cuts short is not whole.
    pub(crate) async fn read_events(
        &mut self,
        folder: &FolderInfo,
        remote_id: &str,
        from: i64,
        to: i64,
        plain: bool,
        known: &[String],
        room: &mut EventsRoom,
    ) -> Result<EventsDownload, Asked> {
        // The series themselves: `FindItem` without a view lists them (and the single items),
        // and their occurrences are the `CalendarView` below. A list says only which they are;
        // each is then read whole ([`Run::read_whole`]).
        let mut series_ids: Vec<String> = Vec::new();
        let mut offset = 0u32;
        let mut masters_complete = false;
        let mut capped = false;
        for _ in 0..MAX_PAGES {
            let find = directory::FindItems::new(folder.id.as_str(), offset, directory::MAX_PAGE);
            let find = if plain { find.plain() } else { find };
            let page = self.ask(&find.element(), &|reply| find.answer(reply)).await?;
            // (An item the server listed that couldn't be read: the read isn't whole.)
            capped |= page.items.len() < page.listed;
            for item in page.items {
                // (A list that said nothing of the kind: read whole to know.)
                let maybe = item.kind == RemoteEventKind::SeriesMaster || (plain && item.start == 0);
                if !maybe {
                    continue;
                }
                if series_ids.len() < MAX_SERIES {
                    series_ids.push(item.id);
                } else {
                    // (More than are read: the read is not whole.)
                    capped = true;
                }
            }
            // (By what the server listed, read or not: an item that can't be read is neither
            // asked for twice nor the end of the listing, CodeRabbit on #962.)
            if page.last || page.listed == 0 {
                masters_complete = page.last && !capped;
                break;
            }
            offset = offset.saturating_add(u32::try_from(page.listed).unwrap_or(u32::MAX));
        }
        // The series expected here that the listing didn't bring: asked about by name.
        let unlisted: Vec<String> = known.iter().filter(|id| !series_ids.contains(id)).take(MAX_SERIES).cloned().collect();
        let asked_by_name = unlisted.len();
        series_ids.extend(unlisted);
        let (read, all_read, gone) = self.read_whole(&series_ids, room).await?;
        // (What else was read whole to know what it is: not read again below, at that version.)
        let (masters, mut read_already): (Vec<RemoteEvent>, Vec<RemoteEvent>) =
            read.into_iter().partition(|event| event.kind == RemoteEventKind::SeriesMaster);
        let by_uid: std::collections::HashMap<String, String> =
            masters.iter().filter(|event| !event.uid.is_empty()).map(|event| (event.uid.clone(), event.id.clone())).collect();
        let mut download = EventsDownload {
            account: 0,
            email: String::new(),
            calendar: remote_id.to_owned(),
            from,
            to,
            complete: masters_complete && all_read,
            events: Vec::new(),
            has_categories: true,
            has_options: true,
            ..Default::default()
        };
        // (Only those asked about by name: an item that was listed and is gone a moment later is
        // left for the next read.)
        let by_name = series_ids.get(series_ids.len().saturating_sub(asked_by_name)..).unwrap_or_default();
        download.gone = gone.into_iter().filter(|id| by_name.contains(id)).collect();
        // (Every series, one whose rule can't be kept here too: the merge drops the rule it had
        // here, and its occurrences are events of their own. Left out, a series known here would
        // keep its old rule, and its old days, CodeRabbit on #2471.)
        download.events.extend(masters);
        if room.spent() {
            // (The run holds as many events as one run may: the stretch is not listed, and what
            // is here is not whole.)
            download.complete = false;
            return Ok(download);
        }
        // What the stretch may hold besides the series, so that all of it is within what a
        // download is taken with.
        let left = mailcraft_model::remote::MAX_EVENTS.saturating_sub(download.events.len());
        // CalendarView has no offset. A long appointment can overlap both halves of a
        // truncated view, so cover both time ranges and keep each returned item only once.
        let mut windows = vec![(from, to)];
        let mut seen = std::collections::HashSet::new();
        let mut listed: Vec<String> = Vec::new();
        let mut reused: Vec<RemoteEvent> = Vec::new();
        'pages: for _ in 0..MAX_PAGES {
            let Some((start, end)) = windows.pop() else { break };
            let find = directory::FindItems::new(folder.id.as_str(), 0, directory::MAX_PAGE).view(start, end);
            let find = if plain { find.plain() } else { find };
            let page = self.ask(&find.element(), &|reply| find.answer(reply)).await?;
            if page.items.len() < page.listed {
                download.complete = false;
            }
            if !page.last {
                let middle = start.midpoint(end);
                if middle > start && middle < end {
                    windows.push((middle, end));
                    windows.push((start, middle));
                } else {
                    download.complete = false;
                }
            }
            for item in page.items {
                if !seen.insert(item.id.clone()) {
                    continue;
                }
                if listed.len().saturating_add(reused.len()) >= left {
                    // (No more is taken: the rest of the stretch isn't read, and isn't whole.)
                    download.complete = false;
                    break 'pages;
                }
                match read_already.iter().position(|event| event.id == item.id && event.change_key == item.change_key && !item.change_key.is_empty())
                {
                    Some(at) => reused.push(read_already.swap_remove(at)),
                    None => listed.push(item.id),
                }
            }
        }
        download.complete &= windows.is_empty();
        let (mut events, all_read, _) = self.read_whole(&listed, room).await?;
        events.append(&mut reused);
        // (An item that couldn't be read whole is not here: the list isn't whole, so nothing
        // missing from it is taken for gone.)
        download.complete &= all_read;
        for mut event in events {
            if matches!(event.kind, RemoteEventKind::Occurrence | RemoteEventKind::Exception) {
                if let Some(master) = by_uid.get(&event.uid) {
                    // (The series id it is given is kept too: spent from the run's room. When it
                    // doesn't fit, neither this nor the rest is kept, and the read is not whole.)
                    if !room.spend_bytes(master.len().saturating_sub(event.series.len())) {
                        download.complete = false;
                        break;
                    }
                    event.series.clone_from(master);
                } else {
                    // (A series master that could not be read: what is here is an event of
                    // its own, so that it is never taken for a day of a series that isn't
                    // known here.)
                    event.kind = RemoteEventKind::Single;
                }
            }
            if event.kind != RemoteEventKind::SeriesMaster {
                download.events.push(event);
            }
        }
        cap_download(&mut download);
        Ok(download)
    }

    /// The items `ids` names, read whole, [`directory::GET_BATCH`] to a request and at most
    /// [`MAX_GET_BATCHES`] requests; whether every one was; and those the server says it has no
    /// such item for. An item the server answers with an error for, or a request it refuses,
    /// leaves those items out and the read not whole: never the end of the read (only what ends
    /// the run does). Each item kept spends `room`; once it is spent the rest is not read, and
    /// the read is not whole.
    async fn read_whole(&mut self, ids: &[String], room: &mut EventsRoom) -> Result<(Vec<RemoteEvent>, bool, Vec<String>), Asked> {
        let mut out = Vec::new();
        let mut gone = Vec::new();
        let mut whole = true;
        let mut batches = ids.chunks(directory::GET_BATCH);
        for batch in batches.by_ref().take(MAX_GET_BATCHES) {
            if room.spent() {
                whole = false;
                break;
            }
            let get = directory::GetCalendarItems::new(batch);
            whole &= get.ids().len() == batch.len();
            if get.ids().is_empty() {
                continue;
            }
            match self.ask(&get.element(), &|reply| get.answer(reply)).await {
                Ok(items) => whole &= took(get.ids(), items, &mut out, &mut gone, room),
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                // An answer that can't be used (too big, too many parts, one item the reader
                // won't take): read again an item at a time, so only what can't be read fails.
                // A server none of whose items of a batch could be read so takes no request: the
                // rest of the run reads in batches only, and at most [`ONE_AT_A_TIME`] such.
                Err(_) if get.ids().len() > 1 && self.one_at_a_time > 0 => {
                    log::info!("ews calendar: a batch of items couldn't be read whole; read one at a time");
                    let mut any = false;
                    for id in get.ids() {
                        if room.spent() {
                            whole = false;
                            break;
                        }
                        // (Past what is asked so in a run: the rest isn't read, nor whole.)
                        let Some(left) = self.one_at_a_time.checked_sub(1) else {
                            whole = false;
                            break;
                        };
                        self.one_at_a_time = left;
                        let one = directory::GetCalendarItems::new(std::slice::from_ref(id));
                        match self.ask(&one.element(), &|reply| one.answer(reply)).await {
                            Ok(items) => {
                                any |= items.iter().any(|item| !matches!(item, directory::Got::Failed));
                                whole &= took(one.ids(), items, &mut out, &mut gone, room);
                            }
                            Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                            Err(_) => whole = false,
                        }
                    }
                    if !any {
                        self.one_at_a_time = 0;
                    }
                }
                Err(_) => {
                    log::info!("ews calendar: an item couldn't be read whole");
                    whole = false;
                }
            }
        }
        // (More than are read in one run: the rest wait for the next.)
        whole &= batches.next().is_none();
        Ok((out, whole, gone))
    }

    /// Carry out `op`: what became of it, and what stopped the run, if something did.
    async fn push_event(&mut self, op: &EventOp, pushing: &mut Pushing<'_>) -> (EventOutcome, Option<Stop>) {
        let outcome = EventOutcome { op: op.clone(), ..Default::default() };
        match self.push_one(op, pushing).await {
            Ok((id, key, series_key)) => {
                let mut outcome = EventOutcome { result: EventResult::Done, series_key, ..outcome };
                if !id.is_empty() {
                    outcome.remote = id;
                } else if op.kind == EventChangeKind::Create {
                    // (A create always gives an id; without one nothing can find it again.)
                    outcome.result = EventResult::Failed;
                    outcome.error = "the server didn't say which event it made".to_owned();
                }
                outcome.change_key = key;
                (outcome, None)
            }
            Err(Asked::Stop(stop)) => (refusal(outcome, Asked::Stop(stop.clone())), Some(stop)),
            Err(asked) => {
                // An answer's refusal claims the same thing about the meeting it references that an
                // update claims about its item, so it takes the arbiter too: the read of that item,
                // with that key, is exactly what the claim asserted.
                let claims =
                    matches!(op.kind, EventChangeKind::Update | EventChangeKind::Delete | EventChangeKind::Respond) && claims_changed(&asked);
                let outcome = refusal(outcome, asked);
                if claims { self.item_moved_after_all(outcome).await } else { (outcome, None) }
            }
        }
    }

    /// [`Run::push_event`]'s work: the server's id and version of the item, when there is one, and
    /// the version of the series it changed, when it changed one.
    async fn push_one(&mut self, op: &EventOp, pushing: &mut Pushing<'_>) -> Result<(String, String, String), Asked> {
        let zone = op.fields.zones.as_ref().map(|zones| zones.start.as_str()).filter(|zone| !zone.trim().is_empty()).unwrap_or(pushing.zone);
        // A rule the server can't keep as it is is refused before anything is asked: sent, it
        // would become another series there, with the people invited told of its other days.
        if matches!(op.kind, EventChangeKind::Create | EventChangeKind::Update)
            && let Some(repeat) = &op.fields.repeat
            && let Some(rule) = &repeat.rule
            && !directory::repeat_kept(rule, Some(repeat.first))
        {
            return Err(Asked::Code(ResponseCode::Other(directory::UNKEPT_REPEAT.to_owned())));
        }
        // Which item it is about, and the version of it the change was made to: one occurrence
        // of a series is found by its time first, once the series is the version it was made to.
        let (target, key) = if op.kind == EventChangeKind::Create {
            (String::new(), String::new())
        } else if op.of_occurrence() {
            match self.find_occurrence(op, pushing).await? {
                Some(found) => found,
                None => return Err(Asked::Code(ResponseCode::ItemNotFound)),
            }
        } else {
            (op.remote.clone(), op.change_key.clone())
        };
        if op.kind != EventChangeKind::Create && target.is_empty() {
            return Err(Asked::Code(ResponseCode::Other(NOT_KNOWN.to_owned())));
        }
        // Nothing is changed, deleted or answered but the version the change was made to: one
        // without a version to name would overwrite whatever the server has now.
        if matches!(op.kind, EventChangeKind::Update | EventChangeKind::Delete | EventChangeKind::Respond) && key.is_empty() {
            return Err(Asked::Code(ResponseCode::ChangeKeyRequired));
        }
        // (What writes to the people invited goes once: an answer lost on the way is not sent
        // again by itself, or they would have it twice.)
        let writes = op.send || op.cancel;
        let done = match op.kind {
            EventChangeKind::Respond => self.answer(op, &target, &key).await.map(|()| (target.clone(), String::new()))?,
            EventChangeKind::Forward if op.send && !op.to.is_empty() => {
                let element = forward_item(&target, &op.to, &op.comment);
                self.ask_once(&element, &|reply| directory::answered(reply)).await.map(|_| (target.clone(), String::new()))?
            }
            // (Forwarding is mail, and mail goes only with the owner's yes.)
            EventChangeKind::Forward => return Err(Asked::Bad),
            EventChangeKind::Delete => {
                let element = directory::delete_item(&target, &key, op.cancel, false).ok_or(Asked::Code(ResponseCode::ChangeKeyRequired))?;
                let read = |reply: &crate::reply::Reply| directory::deleted(reply);
                if writes {
                    self.ask_once(&element, &read).await?
                } else {
                    self.ask(&element, &read).await?
                };
                (String::new(), String::new())
            }
            EventChangeKind::Update => {
                // Notes or people that are kept here only in part are never written back over
                // what the server has whole.
                let (notes, people) = (op.fields.description.is_some(), op.fields.attendees.is_some());
                if notes || people {
                    let get = directory::get_kept(&target);
                    if let Some(why) = self.ask(&get, &|reply| directory::read_kept(reply, notes, people)).await? {
                        return Err(Asked::Code(ResponseCode::Other(why.to_owned())));
                    }
                }
                let element =
                    directory::update_event(&op.fields, &target, &key, op.send, zone).ok_or(Asked::Code(ResponseCode::ChangeKeyRequired))?;
                let read = |reply: &crate::reply::Reply| directory::saved(reply, "UpdateItem");
                if writes { self.ask_once(&element, &read).await? } else { self.ask(&element, &read).await? }
            }
            EventChangeKind::Create => self.create(op, zone, pushing).await?,
        };
        // (The series is another version on the server now, by this run's own doing: a later
        // change made here to the version before is not refused for it, nor one waiting for a
        // later run. A change to one day gives that day's version, so the series' is read.)
        let series = if op.of_occurrence() { op.series.as_str() } else { op.remote.as_str() };
        let mut series_key = String::new();
        if !series.is_empty() && !op.change_key.is_empty() && changes_series(op) {
            pushing.before.entry(series.to_owned()).or_insert_with(|| op.change_key.clone());
            series_key = if op.of_occurrence() || done.1.is_empty() {
                // lean: read just after the change; a change somebody else makes in between is
                // taken for this one's (a window of one request).
                self.ask(&directory::get_uid(series), &|reply| directory::read_uid(reply)).await.map(|(_, key)| key).unwrap_or_default()
            } else {
                done.1.clone()
            };
            // (Not said: a later change to it in this run is tried again, never made blind.)
            pushing.after.insert(series.to_owned(), series_key.clone());
        }
        Ok((done.0, done.1, series_key))
    }

    /// Make a new event, unless it is on the server already: one that was tried before (its
    /// answer may have been lost) is looked for by its mark first, in the whole calendar. The
    /// organizer is the account's owner, which a server doesn't always fill in by itself (see
    /// `calendar_item`).
    async fn create(&mut self, op: &EventOp, zone: &str, pushing: &Pushing<'_>) -> Result<(String, String), Asked> {
        if !op.token.is_empty() {
            let find = directory::FindItems::new(&op.calendar, 0, 2).in_mailbox(pushing.mailbox).marked(&op.token);
            // (Plain in another mailbox's calendar, for the same reason as `find_occurrence`: an
            // empty page there would have the event made twice. The id is all that is needed.)
            let find = if pushing.mailbox.is_empty() { find } else { find.plain() };
            match self.ask(&find.element(), &|reply| find.answer(reply)).await {
                Ok(page) => {
                    if let Some(made) = page.items.into_iter().next() {
                        return Ok((made.id, made.change_key));
                    }
                }
                Err(Asked::Stop(stop)) => return Err(Asked::Stop(stop)),
                // (A server that can't be asked so: made, unless it may be there already. Then it
                // is tried again later, never made blind; the owner is told after a few tries.)
                Err(_) if op.tries >= LOOK_TRIES => return Err(Asked::Code(ResponseCode::Other(CANT_LOOK.to_owned()))),
                Err(Asked::Code(_)) if op.tries > 0 => return Err(Asked::Bad),
                Err(asked) if op.tries > 0 => return Err(asked),
                Err(_) => log::info!("ews calendar: the server couldn't be asked for a new event by its mark"),
            }
        }
        let event = event_from_fields(op);
        let sender = pushing.owner;
        let unkept = || Asked::Code(ResponseCode::Other(directory::UNKEPT_REPEAT.to_owned()));
        let element =
            directory::create_item(&op.calendar, pushing.mailbox, directory::calendar_item(&event, zone, Some(sender)).ok_or_else(unkept)?, op.send);
        let made = match self.ask_once(&element, &|reply| directory::saved(reply, "CreateItem")).await {
            // A server that doesn't take those properties still takes the appointment.
            Err(Asked::Code(ResponseCode::InvalidPropertyRequest | ResponseCode::InvalidPropertyForOperation | ResponseCode::SchemaValidation)) => {
                log::info!("ews calendar: the server refused an appointment's sender properties; it is made without them");
                let element =
                    directory::create_item(&op.calendar, pushing.mailbox, directory::calendar_item(&event, zone, None).ok_or_else(unkept)?, op.send);
                self.ask_once(&element, &|reply| directory::saved(reply, "CreateItem")).await
            }
            other => other,
        };
        match made {
            // Once more as a change: a server that ignored them in the create (some Grommunio
            // versions do) then keeps the organizer, and the appointment is not left without one.
            Ok((id, key)) if !id.is_empty() => {
                let Some(change) = directory::sender_change(&id, &key, sender) else { return Ok((id, key)) };
                match self.ask_once(&change, &|reply| directory::saved(reply, "UpdateItem")).await {
                    Ok((_, newer)) if !newer.is_empty() => Ok((id, newer)),
                    _ => Ok((id, key)),
                }
            }
            other => other,
        }
    }

    /// Answer a meeting. Sent, the server writes to the organizer; not sent, the answer it saves
    /// is deleted again, and nobody hears of it.
    async fn answer(&mut self, op: &EventOp, target: &str, key: &str) -> Result<(), Asked> {
        let answer = match op.response {
            mailcraft_model::Response::Accepted => Answer::Accept,
            mailcraft_model::Response::Tentative => Answer::Tentative,
            mailcraft_model::Response::Declined => Answer::Decline,
            mailcraft_model::Response::None => return Err(Asked::Bad),
        };
        let element = directory::meeting_answer(answer, target, key, &op.comment, op.send);
        let saved = self.ask_once(&element, &|reply| directory::answered(reply)).await?;
        if let Some((draft, draft_key)) = saved.filter(|_| !op.send) {
            // (Not sent: the reply the server kept as a draft goes. Should that fail, or the
            // server not say its version, an unsent draft is left, never a message.)
            let gone = match directory::delete_item(&draft, &draft_key, false, true) {
                Some(element) => self.ask_once(&element, &|reply| directory::deleted(reply)).await.is_ok(),
                None => false,
            };
            if !gone {
                log::info!("ews calendar: an unsent meeting answer stayed in Drafts");
            }
        }
        Ok(())
    }

    /// The occurrence of `op`'s series that falls when `op` says, and its version: the
    /// occurrences of the series' calendar around then that share the series' `UID`, the one
    /// whose time (as the series has it) is nearest. `None` when there is none. The series must
    /// still be the version the change was made to (or one this run made of it).
    async fn find_occurrence(&mut self, op: &EventOp, pushing: &Pushing<'_>) -> Result<Option<(String, String)>, Asked> {
        if op.occurrence == 0 {
            return Ok(None);
        }
        let get = directory::get_uid(&op.series);
        let (uid, series_key) = match self.ask(&get, &|reply| directory::read_uid(reply)).await {
            Ok(found) => found,
            Err(Asked::Code(ResponseCode::ItemNotFound)) => return Ok(None),
            Err(other) => return Err(other),
        };
        // Made to the version before this run's own change: only the very version that change
        // left will do; one this run couldn't read is tried again later.
        let ours = pushing.before.get(&op.series).is_some_and(|before| *before == op.change_key);
        if op.change_key.is_empty() || (series_key != op.change_key && !ours) {
            return Err(Asked::Code(ResponseCode::ChangeKeyRequired));
        }
        if series_key != op.change_key {
            match pushing.after.get(&op.series).map(String::as_str) {
                Some("") | None => return Err(Asked::Bad),
                Some(left) if left != series_key => return Err(Asked::Code(ResponseCode::ChangeKeyRequired)),
                Some(_) => {}
            }
        }
        if uid.is_empty() {
            return Ok(None);
        }
        let (from, to) = (op.occurrence.saturating_sub(mailcraft_time::DAY), op.occurrence.saturating_add(mailcraft_time::DAY));
        let find = directory::FindItems::new(&op.calendar, 0, directory::MAX_PAGE).in_mailbox(pushing.mailbox).view(from, to);
        // (In another mailbox's calendar, plain, as its read is: a server may answer a view
        // there that asks for more with an empty page, which would be taken for "no such day".
        // The items are read whole below either way.)
        let find = if pushing.mailbox.is_empty() { find } else { find.plain() };
        let page = self.ask(&find.element(), &|reply| find.answer(reply)).await?;
        let listed_whole = page.last && page.items.len() >= page.listed;
        // The occurrences of the series there, read whole: one that was moved is known by its
        // original time, which only `GetItem` gives.
        let ids: Vec<String> = page.items.into_iter().filter(|item| item.uid == uid || item.uid.is_empty()).map(|item| item.id).collect();
        // (One day of one series, from one page, within a room of its own. A lookup the room cut
        // short may have missed the very occurrence: nothing is picked from it, it is tried later.)
        let mut room = EventsRoom::new();
        let (items, read_whole, _) = self.read_whole(&ids, &mut room).await?;
        if room.spent() {
            return Err(Asked::Bad);
        }
        match nearest_occurrence(&items, &uid, op.occurrence) {
            Some(found) => Ok(Some(found)),
            None if listed_whole && read_whole => Ok(None),
            // (Not looked for in full: not taken for gone, and tried again later.)
            None => Err(Asked::Bad),
        }
    }

    /// Carry out a contact `op`: what became of it, and what stopped the run, if something did.
    async fn push_contact(&mut self, op: &ContactOp, mailbox: &str) -> (ContactOutcome, Option<Stop>) {
        let outcome = ContactOutcome { op: op.clone(), ..Default::default() };
        match self.push_contact_one(op, mailbox).await {
            Ok((id, key)) => {
                let mut outcome = ContactOutcome { result: ContactResult::Done, ..outcome };
                // (A create whose answer said nothing of an id stays Done without one: the
                // mailbox marks it unconfirmed and a later whole list finds it again or says the
                // server didn't make it. It is never sent again in the meantime.)
                if !id.is_empty() {
                    outcome.remote = id;
                }
                outcome.change_key = key;
                (outcome, None)
            }
            Err(Asked::Stop(stop)) => (refusal_contact(outcome, Asked::Stop(stop.clone())), Some(stop)),
            Err(asked) => {
                let claims = matches!(op.kind, ContactChangeKind::Change | ContactChangeKind::Delete) && claims_changed(&asked);
                let outcome = refusal_contact(outcome, asked);
                if claims { self.contact_moved_after_all(outcome).await } else { (outcome, None) }
            }
        }
    }

    /// [`Run::push_contact`]'s work: the server's id and version of the contact, when there is
    /// one. Nothing is changed or deleted but the version the change was made to: one without a
    /// version to name would overwrite whatever the server has now.
    async fn push_contact_one(&mut self, op: &ContactOp, mailbox: &str) -> Result<(String, String), Asked> {
        // Whose mailbox the folder stands in: the one the folder's owner names, else the run's.
        let holder = op.owner.address().unwrap_or(mailbox);
        match op.kind {
            ContactChangeKind::Create => {
                let element = directory::create_contact(&op.folder, holder, &op.values);
                self.ask_once(&element, &|reply| directory::answered(reply)).await.map(|found| found.unwrap_or_default())
            }
            ContactChangeKind::Change => {
                if op.remote.trim().is_empty() {
                    return Err(Asked::Code(ResponseCode::Other(NOT_KNOWN_CONTACT.to_owned())));
                }
                // Notes kept here only in part (cut, or too long to read) are never written back
                // over what the server has whole; one that can't be asked about isn't either.
                if op.fields.contains(&ContactField::Notes) {
                    let get = directory::get_notes(&op.remote);
                    if let Some(why) = self.ask(&get, &|reply| directory::read_kept(reply, true, false)).await? {
                        return Err(Asked::Code(ResponseCode::Other(why.to_owned())));
                    }
                }
                let element = directory::update_contact(&op.fields, &op.values, &op.remote, &op.values.change_key)
                    .ok_or(Asked::Code(ResponseCode::ChangeKeyRequired))?;
                self.ask_once(&element, &|reply| directory::saved(reply, "UpdateItem")).await
            }
            ContactChangeKind::Delete => {
                if op.remote.trim().is_empty() {
                    return Err(Asked::Code(ResponseCode::Other(NOT_KNOWN_CONTACT.to_owned())));
                }
                let element =
                    directory::delete_item(&op.remote, &op.values.change_key, false, false).ok_or(Asked::Code(ResponseCode::ChangeKeyRequired))?;
                self.ask_once(&element, &|reply| directory::deleted(reply)).await.map(|()| (String::new(), String::new()))
            }
        }
    }
}

/// What the changes of one run share: the zone, whose the appointments are, the mailbox they are
/// in, and the version each series had before this run changed it.
struct Pushing<'a> {
    zone: &'a str,
    owner: &'a mailcraft_model::Address,
    mailbox: &'a str,
    /// The version a series had before this run's own change to it, by the series' id.
    before: std::collections::HashMap<String, String>,
    /// The version this run's latest change to a series left it (empty: not read).
    after: std::collections::HashMap<String, String>,
}

/// Take in what one `GetItem` answer brought for `ids`, as far as `room` lets: whether every one
/// of them was read and kept.
fn took(ids: &[String], items: Vec<directory::Got>, out: &mut Vec<RemoteEvent>, gone: &mut Vec<String>, room: &mut EventsRoom) -> bool {
    let mut whole = true;
    for (id, item) in ids.iter().zip(items) {
        match item {
            directory::Got::Item(event) => {
                if !room.spend(&event) {
                    // (The run has read enough: this and the rest are not kept.)
                    return false;
                }
                out.push(*event);
            }
            directory::Got::Gone => {
                whole = false;
                gone.push(id.clone());
            }
            directory::Got::Failed => whole = false,
        }
    }
    whole
}

/// Cut `download` to what a download is taken with: one cut is not whole, so nothing cut is
/// taken for gone.
fn cap_download(download: &mut EventsDownload) {
    if download.events.len() > mailcraft_model::remote::MAX_EVENTS {
        download.complete = false;
        download.events.truncate(mailcraft_model::remote::MAX_EVENTS);
    }
}

/// Whether a change done leaves a series that is still there another version: a change or an
/// answer to it or one of its days, or one of its days deleted.
fn changes_series(op: &EventOp) -> bool {
    match op.kind {
        EventChangeKind::Update | EventChangeKind::Respond => true,
        EventChangeKind::Delete => op.of_occurrence(),
        EventChangeKind::Create | EventChangeKind::Forward => false,
    }
}

/// What a change to an item the server's id of isn't known here says.
const NOT_KNOWN: &str = "the server's copy of this event is not known here";
/// The same for a contact.
const NOT_KNOWN_CONTACT: &str = "the server's copy of this contact is not known here";

/// How near to the time it is asked for by an occurrence has to be to be the one (seconds): a
/// timed one to the minute and a half, a whole-day one within half a day (it is named by its day).
const NEAR: i64 = 90;
const NEAR_DAY: i64 = 12 * 3_600 - 1;

/// The reasons this program gives itself for not making a change ([`refusal`], [`refusal_contact`]).
const OWN_REASONS: [&str; 7] = [
    NOT_KNOWN,
    directory::UNKEPT_REPEAT,
    NOT_KNOWN_CONTACT,
    CANT_LOOK,
    "its notes on the server are longer than are kept here",
    "it has more people invited than are kept here",
    "somebody invited has no address that can be written back from here",
];

/// What a new event tried before says when the server never could be asked whether it has it.
const CANT_LOOK: &str = "the server can't say whether it has this event already";

/// How many times a new event is tried again while the server won't be asked for it by its mark,
/// before the owner is told it stays here only.
const LOOK_TRIES: u32 = 5;

/// What a change to an item that was changed on the server since it was read says.
const CHANGED_THERE: &str = "it was changed on the server meanwhile";

/// Among `items`, the occurrence of the series `uid` that the series has at `at`: by its original
/// time when it was moved, else its start.
fn nearest_occurrence(items: &[RemoteEvent], uid: &str, at: mailcraft_time::Timestamp) -> Option<(String, String)> {
    items
        .iter()
        .filter(|item| matches!(item.kind, RemoteEventKind::Occurrence | RemoteEventKind::Exception) && item.uid == uid)
        .filter_map(|item| {
            let off = item.original.unwrap_or(item.start).saturating_sub(at).saturating_abs();
            (off <= if item.all_day { NEAR_DAY } else { NEAR }).then_some((off, item))
        })
        .min_by_key(|(off, _)| *off)
        .map(|(_, item)| (item.id.clone(), item.change_key.clone()))
}

/// The outcome of a change the server didn't take, by why.
fn refusal(mut outcome: EventOutcome, asked: Asked) -> EventOutcome {
    let (result, error) = match asked {
        Asked::Code(ResponseCode::ItemNotFound | ResponseCode::FolderNotFound) => (EventResult::Gone, ""),
        Asked::Code(ResponseCode::AccessDenied) => (EventResult::Denied, ""),
        Asked::Code(
            ResponseCode::ServerBusy | ResponseCode::InternalServerError | ResponseCode::MailboxUnavailable | ResponseCode::TimeoutExpired,
        ) => (EventResult::Failed, "the server couldn't do it just now"),
        // Changed on the server since it was read: the server's version is kept, and the owner
        // told (the read that follows brings it).
        Asked::Code(ResponseCode::ChangeKeyRequired) => (EventResult::Refused, CHANGED_THERE),
        Asked::Code(ResponseCode::Other(code)) if code == "ErrorIrresolvableConflict" || code == "ErrorStaleObject" => {
            (EventResult::Refused, CHANGED_THERE)
        }
        // (A reason of this program's own, said as it is.)
        Asked::Code(ResponseCode::Other(why)) if OWN_REASONS.contains(&why.as_str()) => {
            outcome.result = EventResult::Refused;
            outcome.error = why;
            return outcome;
        }
        Asked::Code(_) => (EventResult::Refused, "the server won't do it"),
        Asked::Stop(Stop::Busy(seconds)) => {
            outcome.retry_after = Some(seconds.max(1));
            (EventResult::Failed, "")
        }
        Asked::Stop(Stop::Auth) => (EventResult::Failed, "the server turned the sign-in down"),
        Asked::Stop(Stop::Unreachable | Stop::Tls) => (EventResult::Failed, "the server couldn't be reached"),
        // (A change whose answer was lost may have been made: it is asked again only after a
        // read, which finds a new event by its mark.)
        _ => (EventResult::Failed, "the server's answer couldn't be used"),
    };
    outcome.result = result;
    outcome.error = error.to_owned();
    outcome
}

/// The outcome of a contact change the server didn't take, by why.
fn refusal_contact(mut outcome: ContactOutcome, asked: Asked) -> ContactOutcome {
    let (result, error) = match asked {
        Asked::Code(ResponseCode::ItemNotFound | ResponseCode::FolderNotFound) => (ContactResult::Gone, ""),
        Asked::Code(ResponseCode::AccessDenied) => (ContactResult::Denied, ""),
        Asked::Code(
            ResponseCode::ServerBusy | ResponseCode::InternalServerError | ResponseCode::MailboxUnavailable | ResponseCode::TimeoutExpired,
        ) => (ContactResult::Failed, "the server couldn't do it just now"),
        // Changed on the server since it was read: the server's version is kept, and the owner
        // told (the read that follows brings it).
        Asked::Code(ResponseCode::ChangeKeyRequired) => (ContactResult::Refused, CHANGED_THERE),
        Asked::Code(ResponseCode::Other(code)) if code == "ErrorIrresolvableConflict" || code == "ErrorStaleObject" => {
            (ContactResult::Refused, CHANGED_THERE)
        }
        // (A reason of this program's own, said as it is.)
        Asked::Code(ResponseCode::Other(why)) if OWN_REASONS.contains(&why.as_str()) => {
            outcome.result = ContactResult::Refused;
            outcome.error = why;
            return outcome;
        }
        Asked::Code(_) => (ContactResult::Refused, "the server won't do it"),
        Asked::Stop(Stop::Busy(seconds)) => {
            outcome.retry_after = Some(seconds.max(1));
            (ContactResult::Failed, "")
        }
        Asked::Stop(Stop::Auth) => (ContactResult::Failed, "the server turned the sign-in down"),
        // (A connection that died on a create may have died after the request went out: taken
        // like a lost answer, unnamed, waiting for a read. Only an asked-for create comes here
        // as a Stop; one the run never sent is failed at the call site, so it stays queued.)
        Asked::Stop(Stop::Unreachable | Stop::Tls) if matches!(outcome.op.kind, ContactChangeKind::Create) => (ContactResult::Done, ""),
        Asked::Stop(Stop::Unreachable | Stop::Tls) => (ContactResult::Failed, "the server couldn't be reached"),
        // (A create whose answer was lost may well have been made: it stays unnamed and waits
        // for a read, which finds it or says the server doesn't have it. A change tries again
        // with the version it had: gone by then, the server says so and its own version is kept.
        // A deletion tries again and a second no is just as good as the first.)
        Asked::Lost if matches!(outcome.op.kind, ContactChangeKind::Create) => (ContactResult::Done, ""),
        _ => (ContactResult::Failed, "the server's answer couldn't be used"),
    };
    outcome.result = result;
    outcome.error = error.to_owned();
    outcome
}

/// The name a contacts folder is shown under.
fn clean_book_name(name: &str) -> String {
    let name = name.chars().filter(|c| !c.is_control()).take(255).collect::<String>();
    if name.trim().is_empty() { MAIN_FOLDER_NAME.to_owned() } else { name }
}

/// The name a calendar is shown under.
fn clean_name(name: &str) -> String {
    let name = name.chars().filter(|c| !c.is_control()).take(255).collect::<String>();
    if name.trim().is_empty() { "Calendar".to_owned() } else { name }
}

/// An event from the fields an upload says.
fn event_from_fields(op: &EventOp) -> RemoteEvent {
    let fields = &op.fields;
    let (start, end, all_day) = fields.time.map_or((0, 0, false), |time| (time.start, time.end.max(time.start), time.all_day));
    let recurrence = fields.repeat.as_ref().and_then(|repeat| repeat.rule.clone());
    RemoteEvent {
        id: op.remote.clone(),
        token: op.token.clone(),
        title: fields.title.clone().unwrap_or_default(),
        location: fields.location.clone().unwrap_or_default(),
        description: fields.description.clone().unwrap_or_default(),
        start,
        end,
        all_day,
        show_as: fields.show_as.unwrap_or_default(),
        private: fields.private.unwrap_or(false),
        reminder_minutes: fields.reminder.as_ref().map(|reminder| reminder.minutes),
        recurrence,
        series_day: fields.repeat.as_ref().map(|repeat| repeat.first),
        attendees: fields.attendees.clone().unwrap_or_default(),
        categories: fields.categories.clone().unwrap_or_default(),
        importance: fields.importance.unwrap_or_default(),
        options: mailcraft_model::ResponseOptions {
            request_responses: fields.request_responses.unwrap_or(true),
            allow_proposals: fields.allow_proposals.unwrap_or(true),
        },
        ..RemoteEvent::default()
    }
}

/// `CreateItem` with a `ForwardItem` for a meeting sent on to other people, in the schema's order
/// (the people, then the item it forwards, then the note).
fn forward_item(id: &str, to: &[mailcraft_model::Address], comment: &str) -> Element {
    let recipients =
        to.iter().filter(|address| address.is_valid()).take(directory::MAX_FORWARD).fold(Element::new("t:ToRecipients"), |list, address| {
            let mut mailbox = Element::new("t:Mailbox");
            let name: String = address.name.chars().filter(|c| !c.is_control()).take(256).collect();
            if !name.trim().is_empty() {
                mailbox = mailbox.child(Element::new("t:Name").text(name.trim()));
            }
            list.child(mailbox.child(Element::new("t:EmailAddress").text(address.email.trim())))
        });
    let mut item = Element::new("t:ForwardItem").child(recipients).child(Element::new("t:ReferenceItemId").attr("Id", id));
    if !comment.trim().is_empty() {
        let note: String = comment.chars().filter(|c| *c == '\n' || !c.is_control()).take(2_000).collect();
        item = item.child(Element::new("t:NewBodyContent").attr("BodyType", "Text").text(&note));
    }
    Element::new("m:CreateItem").attr("MessageDisposition", "SendAndSaveCopy").child(Element::new("m:Items").child(item))
}

/// How long a change waits before it is asked again after a refused claim, in seconds.
const CLAIM_RETRY_SECONDS: u32 = 300;

/// What an arbiter's read of the item a server claimed as changed had to say.
enum Claim {
    /// It still carries the version the change named: the claim was for nothing.
    Same,
    /// It carries a different version: the claim holds, and the server's version wins.
    Changed,
    /// It is off the server: the same sense as `refusal`'s `ErrorItemNotFound`.
    Gone,
    /// The read couldn't be made to say: the claim stands unverified, and the edit waits.
    Unknown,
}

/// Whether `asked` is a server's claim that the item changed under the change's feet — the
/// claims worth arbitrating, on the ops that name a version of one item (a meeting answer and
/// a create are not: their conflict is answered by the rules they already follow). A typed answer, so a rewording of `refusal`'s texts can never
/// switch the arbiter off quietly.
fn claims_changed(asked: &Asked) -> bool {
    match asked {
        // A server that demands a version we didn't name says something about our request, not
        // about the item changing: asking again after a read is the old answer, not an arbiter.
        Asked::Code(ResponseCode::ChangeKeyRequired) => false,
        Asked::Code(ResponseCode::Other(code)) => code == "ErrorIrresolvableConflict" || code == "ErrorStaleObject",
        _ => false,
    }
}

impl<E: HttpExchange> Run<'_, E> {
    /// A server that claims an event "changed there" may be mistaken: Kerio Connect refuses a
    /// change with `ErrorIrresolvableConflict` while the item still carries the very version the
    /// change named, for minutes at a time, and its own read then names that version back. Ask
    /// the item, and let the read rather than the claim decide: only a read that shows a newer
    /// version keeps the claim and drops the owner's edit in the server's favour — the same
    /// version fails the change for a later retry, a gone item says gone, and a read that can't
    /// say anything waits too, because an unverified claim has not proved the edit beaten.
    /// Along with the outcome, whether the read's own answer stopped the run.
    async fn item_moved_after_all(&mut self, mut outcome: EventOutcome) -> (EventOutcome, Option<Stop>) {
        if outcome.result != EventResult::Refused || outcome.op.remote.is_empty() || !crate::folder::valid_id(&outcome.op.remote) {
            return (outcome, None);
        }
        if outcome.op.change_key.is_empty() {
            // No version named, nothing to compare: no answer could ever say the item changed
            // under a version we never held. Wait; the next read brings a key to name.
            outcome.result = EventResult::Failed;
            outcome.error = "the server reported a conflict that couldn't be checked; it will be tried again".to_owned();
            outcome.retry_after = Some(CLAIM_RETRY_SECONDS);
            return (outcome, None);
        }
        let ask = directory::GetCalendarItems::new(std::slice::from_ref(&outcome.op.remote));
        let (claim, stop) = match self.ask(&ask.element(), &|reply| ask.answer(reply)).await {
            Ok(items) => (
                match items.first() {
                    Some(directory::Got::Item(item)) if item.id == outcome.op.remote && !item.change_key.is_empty() => {
                        if item.change_key == outcome.op.change_key { Claim::Same } else { Claim::Changed }
                    }
                    Some(directory::Got::Gone) => Claim::Gone,
                    _ => Claim::Unknown,
                },
                None,
            ),
            Err(Asked::Stop(stop)) => (Claim::Unknown, Some(stop)),
            Err(_) => (Claim::Unknown, None),
        };
        match claim {
            Claim::Gone => {
                outcome.result = EventResult::Gone;
                outcome.error = String::new();
            }
            Claim::Same => {
                log::info!("ews calendar: the server claimed the item {} had changed, then read it back unchanged", outcome.op.remote);
                outcome.result = EventResult::Failed;
                outcome.error = "the server reported a conflict but read back the same version; it will be tried again".to_owned();
                outcome.retry_after = Some(CLAIM_RETRY_SECONDS);
            }
            Claim::Unknown => {
                outcome.result = EventResult::Failed;
                outcome.error = "the server reported a conflict that couldn't be checked; it will be tried again".to_owned();
                outcome.retry_after = Some(CLAIM_RETRY_SECONDS);
            }
            // The read names a newer version: the claim holds exactly as `refusal` left it.
            Claim::Changed => {}
        }
        (outcome, stop)
    }

    /// [`Run::item_moved_after_all`] over a contact: same claim, same check, same waiting.
    async fn contact_moved_after_all(&mut self, mut outcome: ContactOutcome) -> (ContactOutcome, Option<Stop>) {
        let key_held = outcome.op.values.change_key.clone();
        if outcome.result != ContactResult::Refused || outcome.op.remote.is_empty() || !crate::folder::valid_id(&outcome.op.remote) {
            return (outcome, None);
        }
        if key_held.is_empty() {
            outcome.result = ContactResult::Failed;
            outcome.error = "the server reported a conflict that couldn't be checked; it will be tried again".to_owned();
            outcome.retry_after = Some(CLAIM_RETRY_SECONDS);
            return (outcome, None);
        }
        let ask = directory::GetContactItems::new(&[(outcome.op.remote.clone(), key_held.clone())]);
        let (claim, stop) = match self.ask(&ask.element(), &|reply| ask.answer(reply)).await {
            Ok(items) => (
                match items.first() {
                    Some(directory::GotContact::Item(item)) if item.id == outcome.op.remote && !item.change_key.is_empty() => {
                        if item.change_key == key_held { Claim::Same } else { Claim::Changed }
                    }
                    Some(directory::GotContact::Gone) => Claim::Gone,
                    _ => Claim::Unknown,
                },
                None,
            ),
            Err(Asked::Stop(stop)) => (Claim::Unknown, Some(stop)),
            Err(_) => (Claim::Unknown, None),
        };
        match claim {
            Claim::Gone => {
                outcome.result = ContactResult::Gone;
                outcome.error = String::new();
            }
            Claim::Same => {
                log::info!("ews contacts: the server claimed the contact {} had changed, then read it back unchanged", outcome.op.remote);
                outcome.result = ContactResult::Failed;
                outcome.error = "the server reported a conflict but read back the same version; it will be tried again".to_owned();
                outcome.retry_after = Some(CLAIM_RETRY_SECONDS);
            }
            Claim::Unknown => {
                outcome.result = ContactResult::Failed;
                outcome.error = "the server reported a conflict that couldn't be checked; it will be tried again".to_owned();
                outcome.retry_after = Some(CLAIM_RETRY_SECONDS);
            }
            Claim::Changed => {}
        }
        (outcome, stop)
    }
}

#[cfg(test)]
#[path = "directory_run_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "calendar_rules_tests.rs"]
mod rules_tests;

#[cfg(test)]
#[path = "contact_notes_tests.rs"]
mod contact_notes_tests;

#[cfg(test)]
#[path = "directory_conflict_tests.rs"]
mod conflict_tests;
