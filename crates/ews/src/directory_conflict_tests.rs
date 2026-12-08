// SPDX-FileCopyrightText: MailCraft contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! What a run makes of a server that claims an item changed there — and of what its own read
//! says about that claim, as Kerio Connect is seen to refuse a change while naming back the
//! very version the change was made to. Only a read that shows a newer version may drop the
//! owner's edit; every other answer waits and tries again.

use std::future::{Future, ready};
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use mailcraft_model::Response;
use mailcraft_model::contact_sync::{ContactChangeKind, ContactOp};
use mailcraft_model::remote::{EventChangeKind, EventFields, EventOp, RemoteContact};

use super::*;

/// How the stand-in answers the arbiter's `GetItem`.
enum Read {
    /// The given `GetItemResponseMessage`, as a success.
    Answer(&'static str),
    /// A success that says nothing of the item.
    Empty,
    /// Bytes that are not an answer at all.
    Garbage,
    /// No answer: the connection dies.
    Down,
}

/// Refuses every change operation with `code`, then answers the reads as `read`.
struct ClaimThenRead {
    code: &'static str,
    read: Read,
    seen: Mutex<Vec<String>>,
}

impl crate::http::HttpExchange for ClaimThenRead {
    fn exchange(&self, request: &crate::http::HttpRequest) -> impl Future<Output = Result<crate::http::HttpResponse, crate::http::TransportError>> {
        let body = String::from_utf8_lossy(request.body()).to_string();
        self.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).push(body.clone());
        for verb in ["<m:UpdateItem", "<m:DeleteItem", "<m:CreateItem"] {
            if body.contains(verb) {
                let operation = verb.trim_start_matches("<m:");
                let answer = crate::standin::response(
                    operation,
                    &format!(
                        r#"<m:{operation}ResponseMessage ResponseClass="Error"><m:ResponseCode>{}</m:ResponseCode></m:{operation}ResponseMessage>"#,
                        self.code
                    ),
                );
                return ready(Ok(crate::http::HttpResponse::new(200, answer.into_bytes())));
            }
        }
        if body.contains("<m:GetItem") {
            let answer: Result<crate::http::HttpResponse, crate::http::TransportError> = match &self.read {
                Read::Answer(message) => Ok(crate::http::HttpResponse::new(200, crate::standin::response("GetItem", message).into_bytes())),
                Read::Empty => Ok(crate::http::HttpResponse::new(200, crate::standin::response("GetItem", "").into_bytes())),
                Read::Garbage => Ok(crate::http::HttpResponse::new(200, b"not xml at all".to_vec())),
                Read::Down => Err(crate::http::TransportError::Unreachable),
            };
            return ready(answer);
        }
        ready(Ok(crate::http::HttpResponse::new(200, crate::standin::response("GetFolder", "").into_bytes())))
    }
}

fn run_with(changes: mailcraft_model::sync::EwsDirectoryRequest, exchange: &ClaimThenRead) -> mailcraft_model::sync::EwsDirectoryResult {
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let cancel = AtomicBool::new(false);
    crate::standin::block_on(sync_directory(&client, exchange, &changes, &cancel, &mut |_| true)).unwrap()
}

fn events(ops: Vec<EventOp>) -> mailcraft_model::sync::EwsDirectoryRequest {
    mailcraft_model::sync::EwsDirectoryRequest {
        changes: Some(mailcraft_model::remote::EventsUpload { ops, ..Default::default() }),
        ..Default::default()
    }
}

fn contacts(ops: Vec<ContactOp>) -> mailcraft_model::sync::EwsDirectoryRequest {
    mailcraft_model::sync::EwsDirectoryRequest {
        contact_changes: Some(mailcraft_model::contact_sync::ContactsUpload { ops, ..Default::default() }),
        ..Default::default()
    }
}

fn event_change(kind: EventChangeKind, key: &str) -> EventOp {
    EventOp {
        kind,
        remote: "event-id".into(),
        change_key: key.into(),
        fields: EventFields { title: Some("New title".into()), ..Default::default() },
        ..Default::default()
    }
}

fn contact_change(key: &str) -> ContactOp {
    ContactOp {
        kind: ContactChangeKind::Change,
        remote: "c-1".into(),
        values: RemoteContact { id: "c-1".into(), change_key: key.into(), display_name: "Renamed".into(), ..Default::default() },
        ..Default::default()
    }
}

/// The whole thread of one event operation, read answered as given.
fn claimed_event(kind: EventChangeKind, code: &'static str, read: Read) -> (EventOutcome, ClaimThenRead) {
    let exchange = ClaimThenRead { code, read, seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![event_change(kind, "key-1")]), &exchange);
    (result.uploaded.unwrap().outcomes.into_iter().next().unwrap(), exchange)
}

fn present(key: &str) -> Read {
    Read::Answer(Box::leak(
        format!(
            r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="event-id" ChangeKey="{key}"/><t:Start>2026-10-10T10:00:00Z</t:Start><t:End>2026-10-10T11:00:00Z</t:End></t:CalendarItem></m:Items></m:GetItemResponseMessage>"#
        ).into_boxed_str(),
    ))
}

const GONE: Read =
    Read::Answer(r#"<m:GetItemResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorItemNotFound</m:ResponseCode></m:GetItemResponseMessage>"#);

/// The item still carries the version the change named: the claim was for nothing, so the
/// change waits and is asked again, and the owner's edit is not lost.
#[test]
fn a_claim_the_read_denies_fails_the_change_for_a_retry() {
    let (outcome, exchange) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", present("key-1"));
    assert_eq!(outcome.result, EventResult::Failed);
    assert_eq!(outcome.retry_after, Some(CLAIM_RETRY_SECONDS));
    assert_ne!(outcome.error, CHANGED_THERE, "a waiting change must not blame the server's copy");
    // The item was asked for by name, once.
    let asked = exchange.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert_eq!(asked.iter().filter(|body| body.contains("<m:GetItem")).count(), 1);
}

/// The read says the server has a newer version — and it is the only answer that may drop the
/// edit: the claim holds, and the owner is told, as before.
#[test]
fn a_claim_the_read_confirms_stands() {
    let (outcome, _) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", present("key-9"));
    assert_eq!(outcome.result, EventResult::Refused);
    assert_eq!(outcome.error, CHANGED_THERE);
}

/// The item is off the server after all: the same answer as a not-found, whichever the change
/// was — a deletion is done, a change has nothing to change.
#[test]
fn a_claim_about_a_gone_item_says_gone() {
    let (outcome, _) = claimed_event(EventChangeKind::Update, "ErrorStaleObject", GONE);
    assert_eq!(outcome.result, EventResult::Gone);
}

/// A deletion the same claim tries to stop: the same version read back means wait and delete
/// again; a gone item means the deletion is done.
#[test]
fn a_claim_about_a_deletion_waits_or_completes() {
    let (outcome, _) = claimed_event(EventChangeKind::Delete, "ErrorIrresolvableConflict", present("key-1"));
    assert_eq!(outcome.result, EventResult::Failed);
    let (outcome, _) = claimed_event(EventChangeKind::Delete, "ErrorIrresolvableConflict", GONE);
    assert_eq!(outcome.result, EventResult::Gone);
}

/// A read that can't say anything — bytes that aren't an answer, or a success that names no
/// item — never drops the edit: the unverified claim waits too.
#[test]
fn a_claim_that_cannot_be_checked_waits() {
    for read in [Read::Garbage, Read::Empty] {
        let (outcome, _) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", read);
        assert_eq!(outcome.result, EventResult::Failed);
        assert_eq!(outcome.retry_after, Some(CLAIM_RETRY_SECONDS));
    }
}

/// A read that couldn't even be attempted (the connection dies) is the same wait, and the
/// stop it rode in on is not swallowed: the outcome still says wait.
#[test]
fn a_claim_over_a_dead_read_waits() {
    let (outcome, _) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", Read::Down);
    assert_eq!(outcome.result, EventResult::Failed);
}

/// The schema makes `ChangeKey` optional: an item read back without one has said nothing, and
/// silence is not proof the item changed.
#[test]
fn a_read_without_a_version_waits() {
    let read = Read::Answer(
        r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="event-id"/><t:Start>2026-10-10T10:00:00Z</t:Start><t:End>2026-10-10T11:00:00Z</t:End></t:CalendarItem></m:Items></m:GetItemResponseMessage>"#,
    );
    let (outcome, _) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", read);
    assert_eq!(outcome.result, EventResult::Failed);
}

/// An item answered under another id has not answered about ours: wait rather than drop.
#[test]
fn a_read_under_another_id_waits() {
    let read = Read::Answer(
        r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:CalendarItem><t:ItemId Id="other-id" ChangeKey="key-1"/><t:Start>2026-10-10T10:00:00Z</t:Start><t:End>2026-10-10T11:00:00Z</t:End></t:CalendarItem></m:Items></m:GetItemResponseMessage>"#,
    );
    let (outcome, _) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", read);
    assert_eq!(outcome.result, EventResult::Failed);
}

/// The dialect's other claims (`ErrorStaleObject` among them) take the same arbiter.
#[test]
fn every_conflict_dialect_takes_the_arbiter() {
    for code in ["ErrorStaleObject", "ErrorIrresolvableConflict"] {
        let (outcome, _) = claimed_event(EventChangeKind::Update, code, present("key-1"));
        assert_eq!(outcome.result, EventResult::Failed, "{code}");
    }
}

/// The same arbiter over a contact: named-back version, waiting retry; newer version, the
/// claim stands.
#[test]
fn contacts_take_the_same_arbiter() {
    let exchange = ClaimThenRead {
        code: "ErrorIrresolvableConflict",
        read: Read::Answer(
            r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Contact><t:ItemId Id="c-1" ChangeKey="k-1"/><t:DisplayName>Renamed?</t:DisplayName></t:Contact></m:Items></m:GetItemResponseMessage>"#,
        ),
        seen: Mutex::new(Vec::new()),
    };
    let result = run_with(contacts(vec![contact_change("k-1")]), &exchange);
    let outcome = result.contacts_uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, ContactResult::Failed);
    assert_eq!(outcome.retry_after, Some(CLAIM_RETRY_SECONDS));

    let exchange = ClaimThenRead {
        code: "ErrorIrresolvableConflict",
        read: Read::Answer(
            r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Contact><t:ItemId Id="c-1" ChangeKey="k-9"/><t:DisplayName>Someone else</t:DisplayName></t:Contact></m:Items></m:GetItemResponseMessage>"#,
        ),
        seen: Mutex::new(Vec::new()),
    };
    let result = run_with(contacts(vec![contact_change("k-1")]), &exchange);
    let outcome = result.contacts_uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, ContactResult::Refused);
}

/// An ordinary refusal (no claim of a change) is not arbitrated: no read follows it. And a
/// create, which names no version, never starts a read either — its remote id is still empty.
#[test]
fn a_plain_refusal_and_a_create_are_not_read_again() {
    let exchange = ClaimThenRead { code: "ErrorAccessDenied", read: Read::Empty, seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![event_change(EventChangeKind::Update, "key-1")]), &exchange);
    let outcome = result.uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, EventResult::Denied);

    let exchange = ClaimThenRead { code: "ErrorIrresolvableConflict", read: Read::Empty, seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![EventOp { kind: EventChangeKind::Create, event: 7, ..Default::default() }]), &exchange);
    let outcome = result.uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, EventResult::Refused);
    let asked = exchange.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(!asked.iter().any(|body| body.contains("<m:GetItem")), "a create was arbitrated");
}

/// The arbiter's read names the item by id and carries no version: a pinned read could be
/// refused by the very false claim being checked (contact read: same proof).
#[test]
fn the_arbiter_read_is_never_version_pinned() {
    let (outcome, exchange) = claimed_event(EventChangeKind::Update, "ErrorIrresolvableConflict", present("key-1"));
    assert_eq!(outcome.result, EventResult::Failed);
    let asked = exchange.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let read = asked.iter().find(|body| body.contains("<m:GetItem")).expect("the arbiter read");
    assert!(read.contains(r#"Id="event-id""#), "{read}");
    assert!(!read.contains("ChangeKey="), "the arbiter read carried a version: {read}");

    let exchange = ClaimThenRead {
        code: "ErrorIrresolvableConflict",
        read: Read::Answer(
            r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Contact><t:ItemId Id="c-1" ChangeKey="k-1"/><t:DisplayName>x</t:DisplayName></t:Contact></m:Items></m:GetItemResponseMessage>"#,
        ),
        seen: Mutex::new(Vec::new()),
    };
    let result = run_with(contacts(vec![contact_change("k-1")]), &exchange);
    assert_eq!(result.contacts_uploaded.unwrap().outcomes.into_iter().next().unwrap().result, ContactResult::Failed);
    let asked = exchange.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let read = asked.iter().find(|body| body.contains("<m:GetItem")).expect("the arbiter read");
    assert!(read.contains(r#"Id="c-1""#) && !read.contains("ChangeKey="), "{read}");
}

/// A change that names no version never reaches the server at all: our own rule refuses it
/// before asking, so the arbiter's empty-key guard is belt-and-braces, and no read follows.
#[test]
fn a_change_holding_no_version_never_reaches_the_server() {
    let exchange = ClaimThenRead { code: "ErrorIrresolvableConflict", read: present("key-1"), seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![event_change(EventChangeKind::Update, "")]), &exchange);
    let outcome = result.uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, EventResult::Refused);

    let exchange = ClaimThenRead { code: "ErrorIrresolvableConflict", read: Read::Empty, seen: Mutex::new(Vec::new()) };
    let result = run_with(contacts(vec![contact_change("")]), &exchange);
    let outcome = result.contacts_uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, ContactResult::Refused);
    let asked = exchange.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).concat();
    assert!(!asked.contains("<m:UpdateItem") && !asked.contains("<m:GetItem"), "a versionless change was sent: {asked}");
}

/// Contact deletion takes the same arbiter as its own: the same version waits, a newer one
/// stands and is told, a gone item means the deletion is done, an unreadable read waits.
#[test]
fn a_contact_deletion_takes_the_same_arbiter() {
    let deleted = || ContactOp {
        kind: ContactChangeKind::Delete,
        remote: "c-1".into(),
        values: RemoteContact { id: "c-1".into(), change_key: "k-1".into(), ..Default::default() },
        ..Default::default()
    };
    let contact_read = |key: &'static str| {
        Read::Answer(format!(r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items><t:Contact><t:ItemId Id="c-1" ChangeKey="{key}"/><t:DisplayName>x</t:DisplayName></t:Contact></m:Items></m:GetItemResponseMessage>"#).leak() as &'static str)
    };
    for (read, want) in [
        (contact_read("k-1"), ContactResult::Failed),
        (contact_read("k-9"), ContactResult::Refused),
        (
            Read::Answer(
                r#"<m:GetItemResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorItemNotFound</m:ResponseCode></m:GetItemResponseMessage>"#,
            ),
            ContactResult::Gone,
        ),
        (Read::Garbage, ContactResult::Failed),
    ] {
        let exchange = ClaimThenRead { code: "ErrorIrresolvableConflict", read, seen: Mutex::new(Vec::new()) };
        let result = run_with(contacts(vec![deleted()]), &exchange);
        let outcome = result.contacts_uploaded.unwrap().outcomes.into_iter().next().unwrap();
        assert_eq!(outcome.result, want);
    }
}

/// The stop that rode in on the dead read is not swallowed: the run stops, and the changes
/// that never got their turn come back as waiting, not lost.
#[test]
fn a_dead_read_stops_the_run_and_the_rest_wait() {
    let exchange = ClaimThenRead { code: "ErrorIrresolvableConflict", read: Read::Down, seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![event_change(EventChangeKind::Update, "key-1"), event_change(EventChangeKind::Update, "key-1")]), &exchange);
    let outcomes = result.uploaded.unwrap().outcomes;
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].result, EventResult::Failed);
    assert_eq!(outcomes[1].result, EventResult::Failed);
    assert_eq!(outcomes[1].error, "the server couldn't be reached");
}

/// A meeting answer refused with the false claim takes the same arbiter: the read shows the
/// meeting still at the answer's version, so the answer waits and is sent again.
#[test]
fn an_answer_claimed_changed_about_the_same_version_waits() {
    let respond = EventOp {
        kind: EventChangeKind::Respond,
        remote: "event-id".into(),
        change_key: "key-1".into(),
        response: Response::Declined,
        send: true,
        ..Default::default()
    };
    let exchange = ClaimThenRead { code: "ErrorIrresolvableConflict", read: present("key-1"), seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![respond]), &exchange);
    let outcome = result.uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, EventResult::Failed);
}

/// `ChangeKeyRequired` is about the request, not the item: it stays the old terminal answer and
/// never starts a read.
#[test]
fn a_demand_for_a_version_is_not_arbitrated() {
    let exchange = ClaimThenRead { code: "ErrorChangeKeyRequired", read: present("key-1"), seen: Mutex::new(Vec::new()) };
    let result = run_with(events(vec![event_change(EventChangeKind::Update, "key-1")]), &exchange);
    let outcome = result.uploaded.unwrap().outcomes.into_iter().next().unwrap();
    assert_eq!(outcome.result, EventResult::Refused);
    let asked = exchange.seen.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    assert!(!asked.iter().any(|body| body.contains("<m:GetItem")), "a key demand was arbitrated");
}
