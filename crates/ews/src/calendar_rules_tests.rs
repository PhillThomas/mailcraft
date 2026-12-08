// SPDX-FileCopyrightText: MailCraft contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! The rules a calendar change keeps on its way to an Exchange server: it names the version it
//! was made to, says only what changed, sends mail only with the owner's yes, and a change the
//! server refuses because the item changed there leaves the server's version.

use std::collections::VecDeque;
use std::future::{Future, ready};
use std::sync::Mutex;

use mailcraft_model::remote::{EventChangeKind, EventFields, EventOp, EventOutcome, EventRepeat, EventResult, EventsUpload};
use mailcraft_model::{Freq, Recurrence, Response};
use mailcraft_time::Date;

use crate::directory_run::sync_directory;
use crate::standin::response;

/// A server that answers each request with the next of its answers, and writes the requests down.
pub(super) struct Script {
    answers: Mutex<VecDeque<String>>,
    asked: Mutex<Vec<String>>,
    /// Whether each request may be sent again after a lost connection.
    repeatable: Mutex<Vec<bool>>,
}

impl Script {
    pub(super) fn new(answers: &[String]) -> Self {
        Self { answers: Mutex::new(answers.iter().cloned().collect()), asked: Mutex::new(Vec::new()), repeatable: Mutex::new(Vec::new()) }
    }

    pub(super) fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }
}

impl crate::http::HttpExchange for Script {
    fn exchange(&self, request: &crate::http::HttpRequest) -> impl Future<Output = Result<crate::http::HttpResponse, crate::http::TransportError>> {
        self.asked.lock().unwrap().push(String::from_utf8_lossy(request.body()).into_owned());
        self.repeatable.lock().unwrap().push(request.is_repeatable());
        let body = self.answers.lock().unwrap().pop_front().unwrap_or_else(|| response("Nothing", ""));
        ready(Ok(crate::http::HttpResponse::new(200, body.into_bytes())))
    }
}

pub(super) fn ok(operation: &str, items: &str) -> String {
    response(
        operation,
        &format!(
            r#"<m:{operation}ResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{items}</m:Items></m:{operation}ResponseMessage>"#
        ),
    )
}

fn refused(operation: &str, code: &str) -> String {
    response(
        operation,
        &format!(r#"<m:{operation}ResponseMessage ResponseClass="Error"><m:ResponseCode>{code}</m:ResponseCode></m:{operation}ResponseMessage>"#),
    )
}

fn deleted() -> String {
    response(
        "DeleteItem",
        r#"<m:DeleteItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode></m:DeleteItemResponseMessage>"#,
    )
}

/// Send `op` up through `server`: its outcome.
fn push(server: &Script, op: EventOp) -> EventOutcome {
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let request = mailcraft_model::sync::EwsDirectoryRequest {
        account: 1,
        email: "ada@example.org".into(),
        changes: Some(EventsUpload { ops: vec![op], ..Default::default() }),
        ..Default::default()
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let result = crate::standin::block_on(sync_directory(&client, server, &request, &cancel, &mut |_| true)).unwrap();
    result.uploaded.unwrap().outcomes.into_iter().next().unwrap()
}

fn update(fields: EventFields) -> EventOp {
    EventOp { kind: EventChangeKind::Update, remote: "e-1".into(), change_key: "ck-1".into(), fields, ..Default::default() }
}

#[test]
fn a_change_names_the_version_it_was_made_to_and_only_what_changed() {
    let server = Script::new(&[ok("UpdateItem", r#"<t:CalendarItem><t:ItemId Id="e-1" ChangeKey="ck-2"/></t:CalendarItem>"#)]);
    let outcome = push(&server, update(EventFields { title: Some("Board".into()), ..Default::default() }));
    assert_eq!((outcome.result, outcome.change_key.as_str()), (EventResult::Done, "ck-2"));
    let asked = server.asked();
    let [sent] = asked.as_slice() else { panic!("{asked:?}") };
    assert!(sent.contains(r#"Id="e-1" ChangeKey="ck-1""#), "{sent}");
    // (Never `AutoResolve`, which overwrites most of what changed there.)
    assert!(sent.contains(r#"ConflictResolution="NeverOverwrite""#), "{sent}");
    assert!(sent.contains("item:Subject"), "{sent}");
    // Nothing else is set, and nothing is cleared.
    assert_eq!(sent.matches("<t:SetItemField>").count(), 1, "{sent}");
    assert!(!sent.contains("DeleteItemField"), "{sent}");
    // Not a meeting the owner said to tell anybody about.
    assert!(sent.contains(r#"SendMeetingInvitationsOrCancellations="SendToNone""#), "{sent}");
}

#[test]
fn a_change_without_a_version_to_name_is_not_sent() {
    let server = Script::new(&[]);
    let op = EventOp { change_key: String::new(), ..update(EventFields { title: Some("Board".into()), ..Default::default() }) };
    let outcome = push(&server, op);
    assert_eq!(outcome.result, EventResult::Refused);
    assert!(server.asked().iter().all(|sent| !sent.contains("UpdateItem")));
}

#[test]
fn a_change_to_an_item_changed_on_the_server_leaves_the_server_s_version() {
    for code in ["ErrorIrresolvableConflict", "ErrorStaleObject"] {
        // The claim, this time, is honest: the read of the item (the arbiter the refusal sends)
        // names a newer version than the change was made to — Refused, the engine puts the
        // server's version back and tells the owner. A read that says otherwise is the
        // arbiter's own tests, in `directory_conflict_tests`.
        let newer = r#"<t:CalendarItem><t:ItemId Id="e-1" ChangeKey="ck-9"/><t:Start>2026-10-10T10:00:00Z</t:Start><t:End>2026-10-10T11:00:00Z</t:End></t:CalendarItem>"#;
        let server = Script::new(&[refused("UpdateItem", code), ok("GetItem", newer)]);
        let outcome = push(&server, update(EventFields { title: Some("Board".into()), ..Default::default() }));
        assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "it was changed on the server meanwhile"), "{code}");
    }
}

#[test]
fn a_series_rule_changed_without_its_time_counts_from_its_own_first_day() {
    let server = Script::new(&[ok("UpdateItem", r#"<t:CalendarItem><t:ItemId Id="e-1" ChangeKey="ck-2"/></t:CalendarItem>"#)]);
    let rule = Recurrence { freq: Freq::Monthly, interval: 1, ..Recurrence::default() };
    let first = Date { year: 2026, month: 10, day: 15 };
    push(&server, update(EventFields { repeat: Some(EventRepeat { rule: Some(rule), first }), ..Default::default() }));
    let sent = server.asked().concat();
    assert!(sent.contains("<t:DayOfMonth>15</t:DayOfMonth>"), "{sent}");
    assert!(sent.contains("<t:StartDate>2026-10-15</t:StartDate>"), "{sent}");
    assert!(!sent.contains("1970"), "{sent}");
}

#[test]
fn a_deletion_names_its_version_and_cancels_only_with_the_owner_s_yes() {
    let server = Script::new(&[deleted()]);
    let op = EventOp { kind: EventChangeKind::Delete, remote: "e-1".into(), change_key: "ck-1".into(), ..Default::default() };
    assert_eq!(push(&server, op).result, EventResult::Done);
    let sent = server.asked().concat();
    assert!(sent.contains(r#"ChangeKey="ck-1""#) && sent.contains(r#"SendMeetingCancellations="SendToNone""#), "{sent}");
}

fn answer(send: bool) -> EventOp {
    EventOp {
        kind: EventChangeKind::Respond,
        remote: "e-1".into(),
        change_key: "ck-1".into(),
        response: Response::Declined,
        send,
        comment: "Away that week".into(),
        ..Default::default()
    }
}

#[test]
fn an_answer_is_sent_by_the_server_only_with_the_owner_s_yes() {
    // Sent: the server sends it, with the note.
    let server = Script::new(&[ok("CreateItem", "")]);
    assert_eq!(push(&server, answer(true)).result, EventResult::Done);
    let asked = server.asked();
    // (Then the version the answer left the item, for what else waits for it.)
    let [sent, _version] = asked.as_slice() else { panic!("{asked:?}") };
    assert!(sent.contains(r#"MessageDisposition="SendAndSaveCopy""#) && sent.contains("Away that week"), "{sent}");
    assert!(sent.contains(r#"<t:ReferenceItemId Id="e-1" ChangeKey="ck-1""#), "{sent}");

    // Not sent: only saved, without the note, and what the server saved is deleted again.
    let draft = r#"<t:MeetingResponseMessage><t:ItemId Id="d-1" ChangeKey="dk-1"/></t:MeetingResponseMessage>"#;
    let server = Script::new(&[ok("CreateItem", draft), deleted()]);
    assert_eq!(push(&server, answer(false)).result, EventResult::Done);
    let asked = server.asked();
    let [made, gone, _version] = asked.as_slice() else { panic!("{asked:?}") };
    assert!(made.contains(r#"MessageDisposition="SaveOnly""#) && !made.contains("SendAndSaveCopy"), "{made}");
    assert!(!made.contains("Away that week"), "{made}");
    assert!(gone.contains("<m:DeleteItem") && gone.contains(r#"Id="d-1""#) && gone.contains("SoftDelete"), "{gone}");
}

#[test]
fn an_answer_to_an_older_version_of_the_meeting_leaves_the_server_s() {
    // The answer's claim about the meeting goes through the arbiter too: the read names a newer
    // version than the answer held, so the claim stands and the old rule keeps the server's item.
    let newer = r#"<t:CalendarItem><t:ItemId Id="e-1" ChangeKey="ck-9"/><t:Start>2026-10-10T10:00:00Z</t:Start><t:End>2026-10-10T11:00:00Z</t:End></t:CalendarItem>"#;
    let server = Script::new(&[refused("CreateItem", "ErrorIrresolvableConflict"), ok("GetItem", newer)]);
    let outcome = push(&server, answer(true));
    assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "it was changed on the server meanwhile"));
}

#[test]
fn a_meeting_forwarded_without_the_owner_s_yes_writes_to_nobody() {
    let server = Script::new(&[]);
    let op = EventOp {
        kind: EventChangeKind::Forward,
        remote: "e-1".into(),
        to: vec![mailcraft_model::Address::new("Bo", "bo@example.org")],
        send: false,
        ..Default::default()
    };
    assert_ne!(push(&server, op).result, EventResult::Done);
    assert!(server.asked().is_empty());
}

/// The series' master, as `GetItem` of its UID gives it, at the version `key`.
fn master(key: &str) -> String {
    ok("GetItem", &format!(r#"<t:CalendarItem><t:ItemId Id="s-1" ChangeKey="{key}"/><t:UID>uid-1</t:UID></t:CalendarItem>"#))
}

/// One occurrence of a series, as a calendar view gives it.
fn occurrence(id: &str, key: &str, uid: &str, start: &str) -> String {
    format!(
        r#"<t:CalendarItem><t:ItemId Id="{id}" ChangeKey="{key}"/><t:Start>{start}</t:Start><t:End>{start}</t:End><t:UID>{uid}</t:UID><t:CalendarItemType>Occurrence</t:CalendarItemType></t:CalendarItem>"#
    )
}

/// A `GetItem` answer: one message for each of `items`, the item whole, or (`None`) an error.
fn whole(items: &[Option<String>]) -> String {
    let messages: String = items
        .iter()
        .map(|item| match item {
            Some(item) => format!(
                r#"<m:GetItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:Items>{item}</m:Items></m:GetItemResponseMessage>"#
            ),
            None => r#"<m:GetItemResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorItemNotFound</m:ResponseCode><m:Items/></m:GetItemResponseMessage>"#.to_owned(),
        })
        .collect();
    response("GetItem", &messages)
}

fn view(items: &str) -> String {
    response(
        "FindItem",
        &format!(
            r#"<m:FindItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder IncludesLastItemInRange="true"><t:Items>{items}</t:Items></m:RootFolder></m:FindItemResponseMessage>"#
        ),
    )
}

#[test]
fn one_occurrence_of_a_series_is_found_by_its_time_and_deleted_alone() {
    let at = mailcraft_time::iso_to_timestamp("2026-10-14T09:00:00Z", 0).unwrap();
    let items = [
        occurrence("o-13", "k-13", "uid-1", "2026-10-13T09:00:00Z"),
        occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z"),
        // Another series at the same time.
        occurrence("x-14", "k-x", "uid-2", "2026-10-14T09:00:00Z"),
    ]
    .concat();
    let read = whole(&[
        Some(occurrence("o-13", "k-13", "uid-1", "2026-10-13T09:00:00Z")),
        Some(occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z")),
    ]);
    let server = Script::new(&[master("sk-1"), view(&items), read, deleted()]);
    let op = EventOp { kind: EventChangeKind::Delete, series: "s-1".into(), change_key: "sk-1".into(), occurrence: at, ..Default::default() };
    assert_eq!(push(&server, op).result, EventResult::Done);
    let asked = server.asked();
    let [uid, listed, read, gone, _version] = asked.as_slice() else { panic!("{asked:?}") };
    // The list asks for nothing a list can't give; the occurrences of that series are read whole.
    assert!(!listed.contains("item:Body") && !listed.contains("calendar:Recurrence"), "{listed}");
    assert!(read.contains(r#"Id="o-14""#) && !read.contains(r#"Id="x-14""#), "{read}");
    assert!(uid.contains(r#"<t:ItemId Id="s-1""#), "{uid}");
    assert!(gone.contains(r#"Id="o-14" ChangeKey="k-14""#), "{gone}");

    // The day is no longer there: gone, and nothing is deleted.
    let server = Script::new(&[master("sk-1"), view("")]);
    let op = EventOp { kind: EventChangeKind::Delete, series: "s-1".into(), change_key: "sk-1".into(), occurrence: at, ..Default::default() };
    assert_eq!(push(&server, op).result, EventResult::Gone);
    assert!(server.asked().iter().all(|sent| !sent.contains("<m:DeleteItem")));
}

#[test]
fn one_occurrence_changed_becomes_the_series_exception_under_its_own_name() {
    let at = mailcraft_time::iso_to_timestamp("2026-10-14T09:00:00Z", 0).unwrap();
    let server = Script::new(&[
        master("sk-1"),
        view(&occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z")),
        whole(&[Some(occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z"))]),
        ok("UpdateItem", r#"<t:CalendarItem><t:ItemId Id="o-14" ChangeKey="k-15"/></t:CalendarItem>"#),
    ]);
    let op = EventOp {
        kind: EventChangeKind::Update,
        series: "s-1".into(),
        change_key: "sk-1".into(),
        occurrence: at,
        fields: EventFields { location: Some("Room 2".into()), ..Default::default() },
        ..Default::default()
    };
    let outcome = push(&server, op);
    assert_eq!((outcome.result, outcome.remote.as_str(), outcome.change_key.as_str()), (EventResult::Done, "o-14", "k-15"));
    let asked = server.asked();
    assert!(asked.get(3).is_some_and(|sent| sent.contains(r#"Id="o-14" ChangeKey="k-14""#) && sent.contains("calendar:Location")), "{asked:?}");
}

#[test]
fn a_new_event_carries_its_mark_and_a_read_brings_it_back() {
    let server =
        Script::new(&[view(""), ok("CreateItem", r#"<t:CalendarItem><t:ItemId Id="e-9" ChangeKey="ck-9"/></t:CalendarItem>"#), ok("UpdateItem", "")]);
    let op = EventOp {
        kind: EventChangeKind::Create,
        token: "mc-token-1".into(),
        fields: EventFields { title: Some("Lunch".into()), ..Default::default() },
        ..Default::default()
    };
    assert_eq!(push(&server, op).result, EventResult::Done);
    let made = server.asked().into_iter().nth(1).unwrap();
    assert!(made.contains(r#"PropertyName="MailCraftToken""#) && made.contains("<t:Value>mc-token-1</t:Value>"), "{made}");
    // And a read brings it back.
    let read = format!(
        r#"<t:CalendarItem><t:ItemId Id="e-9" ChangeKey="ck-9"/><t:Start>2026-10-14T09:00:00Z</t:Start><t:End>2026-10-14T10:00:00Z</t:End><t:ExtendedProperty><t:ExtendedFieldURI PropertySetId="{}" PropertyName="MailCraftToken" PropertyType="String"/><t:Value>mc-token-1</t:Value></t:ExtendedProperty></t:CalendarItem>"#,
        "6F1C3D2E-8A4B-4C5D-9E7F-1A2B3C4D5E6F"
    );
    let find = crate::directory::FindItems::new("f-1", 0, 10);
    let reply = crate::reply::Reply::parse(view(&read).as_bytes()).unwrap();
    let page = find.answer(&reply).unwrap();
    assert_eq!(page.items[0].token, "mc-token-1");
    // Asked for when items are read whole, not in a list.
    assert!(crate::directory::GetCalendarItems::new(&["e-9".to_owned()]).element().write().contains("MailCraftToken"));
}

/// A calendar is read as a list of what is in it, then each item whole, a batch to a request: an
/// item the server can't give fails that item alone, and the read is then not taken for whole
/// (so nothing missing from it is taken for gone).
#[test]
fn a_calendar_is_listed_then_read_whole_and_an_item_that_fails_fails_alone() {
    let single = |id: &str| {
        format!(
            r#"<t:CalendarItem><t:ItemId Id="{id}" ChangeKey="k"/><t:Subject>{id}</t:Subject><t:Body BodyType="Text">Notes</t:Body><t:Start>2026-10-14T09:00:00Z</t:Start><t:End>2026-10-14T10:00:00Z</t:End><t:CalendarItemType>Single</t:CalendarItemType></t:CalendarItem>"#
        )
    };
    let listed = format!("{}{}", single("a-1"), single("a-2"));
    let server = Script::new(&[view(""), view(&listed), whole(&[Some(single("a-1")), None])]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    assert_eq!(read.events.iter().map(|e| (e.id.as_str(), e.description.as_str())).collect::<Vec<_>>(), [("a-1", "Notes")]);
    assert!(!read.complete);
    let asked = server.asked();
    assert!(asked.iter().take(2).all(|sent| sent.contains("<t:BaseShape>IdOnly</t:BaseShape>") && !sent.contains("item:Body")), "{asked:?}");
    assert!(asked.get(2).is_some_and(|sent| sent.contains("<m:GetItem") && sent.contains("item:Body") && sent.contains(r#"Id="a-2""#)), "{asked:?}");
}

/// Send `ops` up through `server`, in one run: their outcomes.
fn push_all(server: &Script, ops: Vec<EventOp>) -> Vec<EventOutcome> {
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let request = mailcraft_model::sync::EwsDirectoryRequest {
        account: 1,
        email: "ada@example.org".into(),
        changes: Some(EventsUpload { ops, ..Default::default() }),
        ..Default::default()
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let result = crate::standin::block_on(sync_directory(&client, server, &request, &cancel, &mut |_| true)).unwrap();
    result.uploaded.unwrap().outcomes
}

fn at_14() -> i64 {
    mailcraft_time::iso_to_timestamp("2026-10-14T09:00:00Z", 0).unwrap()
}

/// A change to one occurrence is made to the version of the series the owner saw: a series that
/// was changed on the server since (its master's version is another) keeps the server's, and the
/// owner is told; nothing is changed, deleted or answered.
#[test]
fn a_change_to_one_occurrence_of_a_series_changed_there_since_leaves_the_server_s() {
    for kind in [EventChangeKind::Update, EventChangeKind::Delete, EventChangeKind::Respond] {
        let server = Script::new(&[
            master("sk-2"),
            view(&occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z")),
            whole(&[Some(occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z"))]),
            ok("UpdateItem", r#"<t:CalendarItem><t:ItemId Id="o-14" ChangeKey="k-15"/></t:CalendarItem>"#),
            deleted(),
            ok("CreateItem", ""),
        ]);
        let op = EventOp {
            kind,
            series: "s-1".into(),
            change_key: "sk-1".into(),
            occurrence: at_14(),
            response: if kind == EventChangeKind::Respond { Response::Accepted } else { Response::None },
            fields: EventFields { location: Some("Room 2".into()), ..Default::default() },
            ..Default::default()
        };
        let outcome = push(&server, op);
        assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "it was changed on the server meanwhile"), "{kind:?}");
        let asked = server.asked();
        assert!(
            asked.iter().all(|sent| !sent.contains("<m:UpdateItem") && !sent.contains("<m:DeleteItem") && !sent.contains("<m:CreateItem")),
            "{asked:?}"
        );
        // Nor without a version of the series to name.
        let server = Script::new(&[master("sk-1")]);
        let op = EventOp { kind, series: "s-1".into(), occurrence: at_14(), response: Response::Accepted, ..Default::default() };
        assert_eq!(push(&server, op).result, EventResult::Refused, "{kind:?}");
    }
}

/// Two occurrences of one series changed here go up in one run: the second is not refused for
/// the change the first made to the series there.
#[test]
fn two_occurrences_of_one_series_go_up_in_one_run() {
    let server = Script::new(&[
        master("sk-1"),
        view(&occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z")),
        whole(&[Some(occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z"))]),
        deleted(),
        // (The series' version once this run's own change was made, then as the next change finds it.)
        master("sk-2"),
        master("sk-2"),
        view(&occurrence("o-15", "k-15", "uid-1", "2026-10-15T09:00:00Z")),
        whole(&[Some(occurrence("o-15", "k-15", "uid-1", "2026-10-15T09:00:00Z"))]),
        deleted(),
        master("sk-3"),
    ]);
    let one =
        |at: i64| EventOp { kind: EventChangeKind::Delete, series: "s-1".into(), change_key: "sk-1".into(), occurrence: at, ..Default::default() };
    let outcomes = push_all(&server, vec![one(at_14()), one(at_14().saturating_add(86_400))]);
    assert_eq!(outcomes.iter().map(|o| o.result).collect::<Vec<_>>(), [EventResult::Done, EventResult::Done], "{outcomes:?}");
    // And each says the series' version it left, for what else waits for that series.
    assert_eq!(outcomes.iter().map(|o| o.series_key.as_str()).collect::<Vec<_>>(), ["sk-2", "sk-3"]);

    // Somebody else changed the series after this run's own change: the second is refused.
    let server = Script::new(&[
        master("sk-1"),
        view(&occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z")),
        whole(&[Some(occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z"))]),
        deleted(),
        master("sk-2"),
        master("sk-3"),
    ]);
    let outcomes = push_all(&server, vec![one(at_14()), one(at_14().saturating_add(86_400))]);
    assert_eq!(outcomes.iter().map(|o| o.result).collect::<Vec<_>>(), [EventResult::Done, EventResult::Refused], "{outcomes:?}");
}

/// A change or a deletion that writes to the people invited is sent once: should its answer be
/// lost, it is not sent again by itself (the people would have it twice).
#[test]
fn a_change_that_writes_to_people_is_never_sent_twice() {
    let server = Script::new(&[ok("UpdateItem", r#"<t:CalendarItem><t:ItemId Id="e-1" ChangeKey="ck-2"/></t:CalendarItem>"#)]);
    let op = EventOp { send: true, ..update(EventFields { title: Some("Board".into()), ..Default::default() }) };
    assert_eq!(push(&server, op).result, EventResult::Done);
    assert_eq!(*server.repeatable.lock().unwrap(), [false]);
    let server = Script::new(&[deleted()]);
    let op =
        EventOp { kind: EventChangeKind::Delete, remote: "e-1".into(), change_key: "ck-1".into(), cancel: true, send: true, ..Default::default() };
    assert_eq!(push(&server, op).result, EventResult::Done);
    assert_eq!(*server.repeatable.lock().unwrap(), [false]);
}

fn lunch(token: &str) -> EventOp {
    EventOp {
        kind: EventChangeKind::Create,
        token: token.into(),
        fields: EventFields { title: Some("Lunch".into()), ..Default::default() },
        ..Default::default()
    }
}

/// A new event whose making may have reached the server (an answer lost) is looked for by its
/// mark first, in the whole calendar: found, it is not made again.
#[test]
fn a_new_event_already_on_the_server_is_not_made_twice() {
    let found = r#"<t:CalendarItem><t:ItemId Id="e-9" ChangeKey="ck-9"/></t:CalendarItem>"#;
    let server = Script::new(&[view(found)]);
    let outcome = push(&server, lunch("mc-token-1"));
    assert_eq!((outcome.result, outcome.remote.as_str(), outcome.change_key.as_str()), (EventResult::Done, "e-9", "ck-9"));
    let asked = server.asked();
    let [looked] = asked.as_slice() else { panic!("{asked:?}") };
    assert!(looked.contains("<m:Restriction>") && looked.contains("mc-token-1") && !looked.contains("CalendarView"), "{looked}");

    // Not there: made.
    let server =
        Script::new(&[view(""), ok("CreateItem", r#"<t:CalendarItem><t:ItemId Id="e-9" ChangeKey="ck-9"/></t:CalendarItem>"#), ok("UpdateItem", "")]);
    assert_eq!(push(&server, lunch("mc-token-1")).result, EventResult::Done);
    assert!(server.asked().get(1).is_some_and(|sent| sent.contains("<m:CreateItem")));

    // Tried before, and the server can't be asked for it by its mark: not made again blind, and
    // tried again later; after a few tries the owner is told.
    let server = Script::new(&[refused("FindItem", "ErrorInvalidRestriction")]);
    let outcome = push(&server, EventOp { tries: 1, ..lunch("mc-token-1") });
    assert_eq!(outcome.result, EventResult::Failed);
    assert!(server.asked().iter().all(|sent| !sent.contains("<m:CreateItem")));
    let server = Script::new(&[refused("FindItem", "ErrorInvalidRestriction")]);
    let outcome = push(&server, EventOp { tries: 5, ..lunch("mc-token-1") });
    assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "the server can't say whether it has this event already"));
    assert!(server.asked().iter().all(|sent| !sent.contains("<m:CreateItem")));
    // So too when its answer can't be read at all.
    let server = Script::new(&["<not xml".to_owned()]);
    let outcome = push(&server, EventOp { tries: 5, ..lunch("mc-token-1") });
    assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "the server can't say whether it has this event already"));
    assert!(server.asked().iter().all(|sent| !sent.contains("<m:CreateItem")));
}

fn single_with(id: &str, extra: &str) -> String {
    format!(
        r#"<t:CalendarItem><t:ItemId Id="{id}" ChangeKey="ck-1"/><t:Subject>{id}</t:Subject>{extra}<t:Start>2026-10-14T09:00:00Z</t:Start><t:End>2026-10-14T10:00:00Z</t:End><t:CalendarItemType>Single</t:CalendarItemType></t:CalendarItem>"#
    )
}

/// Notes longer than a line of XML text are read whole, up to what the mailbox keeps.
#[test]
fn long_notes_are_read_whole() {
    let notes = "Agenda. ".repeat(2_500);
    let item = single_with("a-1", &format!(r#"<t:Body BodyType="Text">{notes}</t:Body>"#));
    let reply = crate::reply::Reply::parse(whole(&[Some(item)]).as_bytes()).unwrap();
    let got = crate::directory::GetCalendarItems::new(&["a-1".to_owned()]).answer(&reply).unwrap();
    let Some(Some(event)) = got.first().map(|g| g.clone().event()) else { panic!("{got:?}") };
    assert_eq!(event.description, notes);
}

/// The notes or the people of an event that the mailbox couldn't keep whole (notes longer than
/// it keeps, somebody with no address it can write, more people than it keeps) are never
/// written back: what is here is less than the server has.
#[test]
fn notes_or_people_not_kept_whole_are_never_written_back() {
    let long = single_with("e-1", &format!(r#"<t:Body BodyType="Text">{}</t:Body>"#, "x".repeat(120_000)));
    let directory_person = single_with(
        "e-1",
        r#"<t:RequiredAttendees><t:Attendee><t:Mailbox><t:Name>Bo</t:Name><t:EmailAddress>/o=Example/ou=Admin/cn=Recipients/cn=bo</t:EmailAddress><t:RoutingType>EX</t:RoutingType></t:Mailbox></t:Attendee></t:RequiredAttendees>"#,
    );
    let many: String = (0..501).map(|n| format!(r#"<t:Attendee><t:Mailbox><t:EmailAddress>p{n}@example.org</t:EmailAddress><t:RoutingType>SMTP</t:RoutingType></t:Mailbox></t:Attendee>"#)).collect();
    let crowd = single_with("e-1", &format!("<t:OptionalAttendees>{many}</t:OptionalAttendees>"));
    let people =
        vec![mailcraft_model::Attendee { address: mailcraft_model::Address::new("Cy", "cy@example.org"), optional: false, response: Response::None }];
    for (server_has, fields) in [
        (long, EventFields { description: Some("Shorter".into()), ..Default::default() }),
        (directory_person, EventFields { attendees: Some(people.clone()), ..Default::default() }),
        (crowd, EventFields { attendees: Some(people.clone()), ..Default::default() }),
    ] {
        let server = Script::new(&[whole(&[Some(server_has)]), ok("UpdateItem", "")]);
        let outcome = push(&server, update(fields));
        assert_eq!(outcome.result, EventResult::Refused, "{outcome:?}");
        assert!(server.asked().iter().all(|sent| !sent.contains("<m:UpdateItem")));
    }
    // What can be kept whole goes.
    let server = Script::new(&[
        whole(&[Some(single_with("e-1", r#"<t:Body BodyType="Text">Short</t:Body>"#))]),
        ok("UpdateItem", r#"<t:CalendarItem><t:ItemId Id="e-1" ChangeKey="ck-2"/></t:CalendarItem>"#),
    ]);
    assert_eq!(push(&server, update(EventFields { description: Some("Shorter".into()), ..Default::default() })).result, EventResult::Done);
}

/// A series the mailbox has that the server no longer has goes: asked for by name, and gone only
/// when the server says there is no such item, never for any other answer.
#[test]
fn a_series_deleted_on_the_server_goes_here() {
    let refused_one = response(
        "GetItem",
        r#"<m:GetItemResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorItemNotFound</m:ResponseCode><m:Items/></m:GetItemResponseMessage><m:GetItemResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorAccessDenied</m:ResponseCode><m:Items/></m:GetItemResponseMessage>"#,
    );
    let server = Script::new(&[view(""), refused_one, view("")]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let known = ["s-gone".to_owned(), "s-unsure".to_owned()];
    let Some(Ok(read)) = crate::standin::block_on(run.read_events(
        &calendar_folder(),
        "",
        0,
        2_000_000_000,
        false,
        &known,
        &mut crate::directory_run::EventsRoom::new(),
    )) else {
        panic!("not read")
    };
    assert_eq!(read.gone, ["s-gone"]);
}

fn calendar_folder() -> crate::folder::FolderInfo {
    crate::folder::FolderInfo {
        id: crate::folder::FolderId::new("f-1").unwrap(),
        change_key: None,
        display_name: "Calendar".into(),
        total_count: None,
        unread_count: None,
        child_folder_count: None,
        class: "IPF.Appointment".into(),
        rights: mailcraft_model::Rights::Edit,
    }
}

/// A run over `server`, for reading one calendar.
fn test_run<'a>(client: &'a crate::Client, server: &'a Script) -> crate::run::Run<'a, Script> {
    static CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    crate::run::Run {
        client,
        exchange: server,
        cancel: &CANCEL,
        wait: Box::leak(Box::new(|_| true)),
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
    }
}

/// An occurrence that couldn't be looked for in full (its item unreadable, or the view cut
/// short) is not taken for gone: the change waits and is tried again (CodeRabbit on #962).
#[test]
fn an_occurrence_not_looked_for_in_full_is_not_gone() {
    let listed = occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z");
    let unread = whole(&[None]);
    let cut = response(
        "FindItem",
        r#"<m:FindItemResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder IncludesLastItemInRange="false"><t:Items/></m:RootFolder></m:FindItemResponseMessage>"#,
    );
    for answers in [vec![master("sk-1"), view(&listed), unread], vec![master("sk-1"), cut]] {
        let server = Script::new(&answers);
        let op =
            EventOp { kind: EventChangeKind::Delete, series: "s-1".into(), change_key: "sk-1".into(), occurrence: at_14(), ..Default::default() };
        assert_eq!(push(&server, op).result, EventResult::Failed);
    }
}

/// A listed item that can't be read leaves the read not whole, so nothing is taken for gone for
/// not being in it (CodeRabbit on #962).
#[test]
fn a_listed_item_that_cant_be_read_leaves_the_read_not_whole() {
    let odd = r#"<t:CalendarItem><t:ItemId Id="a-1" ChangeKey="k"/><t:Start>not a time</t:Start></t:CalendarItem>"#;
    let server = Script::new(&[view(""), view(odd)]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    assert!(!read.complete);
}

/// A timed series' first day is the day its rule starts on, in its own zone, not the day of its
/// start in UTC (CodeRabbit on #962): a Monday evening series in New York is on Mondays.
#[test]
fn a_timed_series_starts_on_its_own_day_not_utc_s() {
    let item = r#"<t:CalendarItem><t:ItemId Id="s-1" ChangeKey="k"/><t:Start>2027-01-12T01:00:00Z</t:Start><t:End>2027-01-12T02:00:00Z</t:End><t:CalendarItemType>RecurringMaster</t:CalendarItemType><t:Recurrence><t:WeeklyRecurrence><t:Interval>1</t:Interval><t:DaysOfWeek>Monday</t:DaysOfWeek></t:WeeklyRecurrence><t:NoEndRecurrence><t:StartDate>2027-01-11-05:00</t:StartDate></t:NoEndRecurrence></t:Recurrence><t:StartTimeZone Id="Eastern Standard Time"/></t:CalendarItem>"#;
    let reply = crate::reply::Reply::parse(whole(&[Some(item.to_owned())]).as_bytes()).unwrap();
    let got = crate::directory::GetCalendarItems::new(&["s-1".to_owned()]).answer(&reply).unwrap();
    let event = got.into_iter().next().and_then(crate::directory::Got::event).unwrap();
    assert_eq!(event.series_day, Date::new(2027, 1, 11));
}

/// A folder a listing gives that can't be read is counted, so that a list missing it is not
/// taken for the whole list of calendars (CodeRabbit on #962).
#[test]
fn a_folder_that_cant_be_read_is_counted() {
    let reply = response(
        "FindFolder",
        r#"<m:FindFolderResponseMessage ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode><m:RootFolder IncludesLastItemInRange="true"><t:Folders><t:CalendarFolder><t:DisplayName>No id</t:DisplayName><t:FolderClass>IPF.Appointment</t:FolderClass></t:CalendarFolder></t:Folders></m:RootFolder></m:FindFolderResponseMessage>"#,
    );
    let reply = crate::reply::Reply::parse(reply.as_bytes()).unwrap();
    let find = crate::folder::FindFolder::new(crate::folder::DistinguishedFolder::MessageRoot, true, 0, 10);
    let page = find.answer(&reply).unwrap();
    assert_eq!((page.folders.len(), page.listed), (0, 1));
}

/// A batch the server's answer to can't be used (too big, too many parts) is read again an item
/// at a time: only the item that can't be read fails (#962 review).
#[test]
fn a_batch_that_cant_be_read_is_read_an_item_at_a_time() {
    let listed = format!("{}{}", single_with("a-1", ""), single_with("a-2", ""));
    let server = Script::new(&[view(""), view(&listed), "<not xml".to_owned(), whole(&[Some(single_with("a-1", ""))]), "<not xml".to_owned()]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    assert_eq!(read.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a-1"]);
    assert!(!read.complete);
}

/// A read that lists without properties (another mailbox's calendar) reads each item whole once,
/// not again for the stretch when its version is the same (#962 review).
#[test]
fn an_item_read_whole_for_the_series_is_not_read_again_for_the_stretch() {
    let bare = r#"<t:CalendarItem><t:ItemId Id="a-1" ChangeKey="ck-1"/></t:CalendarItem>"#;
    let server = Script::new(&[view(bare), whole(&[Some(single_with("a-1", ""))]), view(bare)]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, true, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    assert_eq!(read.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a-1"]);
    assert!(read.complete);
    assert_eq!(server.asked().iter().filter(|sent| sent.contains("<m:GetItem")).count(), 1);
}

/// A server that won't take the request at all isn't asked an item at a time for every batch:
/// once every item of one batch failed so, the rest of the run reads in batches only (#962
/// review). The read is not whole, so nothing is taken for gone.
#[test]
fn a_server_that_reads_no_item_alone_is_not_asked_item_by_item_again() {
    let listed: String = (0..50).map(|n| single_with(&format!("a-{n}"), "")).collect();
    let mut answers = vec![view(""), view(&listed)];
    answers.extend(std::iter::repeat_n("<not xml".to_owned(), 1 + 25 + 1));
    let server = Script::new(&answers);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    assert!(read.events.is_empty() && !read.complete && read.gone.is_empty());
    assert_eq!(server.asked().iter().filter(|sent| sent.contains("<m:GetItem")).count(), 27);
}

/// A batch read again an item at a time that read every item is whole (#962 review).
#[test]
fn a_batch_read_whole_an_item_at_a_time_is_whole() {
    let listed = format!("{}{}", single_with("a-1", ""), single_with("a-2", ""));
    let server = Script::new(&[
        view(""),
        view(&listed),
        "<not xml".to_owned(),
        whole(&[Some(single_with("a-1", ""))]),
        whole(&[Some(single_with("a-2", ""))]),
    ]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    assert_eq!(read.events.iter().map(|e| e.id.as_str()).collect::<Vec<_>>(), ["a-1", "a-2"]);
    assert!(read.complete);
}

/// The series id each occurrence is given is spent from the run's budget too: a run never holds
/// more than its budget, however long the series id a server gives (CodeRabbit on #2450).
#[test]
fn the_series_id_an_occurrence_is_given_spends_the_budget() {
    let id = format!("s-{}", "x".repeat(400));
    let rule = r#"<t:Recurrence><t:DailyRecurrence><t:Interval>1</t:Interval></t:DailyRecurrence><t:NoEndRecurrence><t:StartDate>2026-10-14Z</t:StartDate></t:NoEndRecurrence></t:Recurrence>"#;
    let series = format!(
        r#"<t:CalendarItem><t:ItemId Id="{id}" ChangeKey="k"/><t:UID>uid-1</t:UID><t:Start>2026-10-14T09:00:00Z</t:Start><t:End>2026-10-14T10:00:00Z</t:End><t:CalendarItemType>RecurringMaster</t:CalendarItemType>{rule}</t:CalendarItem>"#
    );
    let day = occurrence("o-1", "k-1", "uid-1", "2026-10-14T09:00:00Z");
    let read_as = |item: &str, id: &str| {
        let reply = crate::reply::Reply::parse(whole(&[Some(item.to_owned())]).as_bytes()).unwrap();
        let got = crate::directory::GetCalendarItems::new(&[id.to_owned()]).answer(&reply).unwrap();
        got.into_iter().next().and_then(crate::directory::Got::event).unwrap()
    };
    // Room for the series and its day as the server gives them, and not a byte more.
    let budget = crate::directory_run::event_bytes(&read_as(&series, &id)) + crate::directory_run::event_bytes(&read_as(&day, "o-1"));
    let server = Script::new(&[view(&series), whole(&[Some(series.clone())]), view(&day), whole(&[Some(day.clone())])]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let mut room = crate::directory_run::EventsRoom { events: 10, bytes: budget };
    let Some(Ok(read)) = crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut room)) else {
        panic!("not read")
    };
    let held: usize = read.events.iter().map(crate::directory_run::event_bytes).sum();
    assert!(held <= budget, "{held} held in {budget}: {:?}", read.events.iter().map(|e| (&e.id, &e.series)).collect::<Vec<_>>());
    assert!(!read.complete, "what the budget left out is not whole");
}

/// A rule the schema can't say as it is (#2415): the change is refused with the reason, and
/// nothing is sent, so the series on the server and the people invited are left as they are.
#[test]
fn a_series_rule_the_server_cant_keep_is_refused_before_anything_is_sent() {
    let first = Date { year: 2026, month: 10, day: 30 };
    let fifth = Recurrence { freq: Freq::Monthly, interval: 1, by_day: vec![mailcraft_time::Weekday::Fri], nth: Some(5), ..Recurrence::default() };
    let repeat = Some(EventRepeat { rule: Some(fifth), first });
    let server = Script::new(&[]);
    let outcome = push(&server, update(EventFields { repeat: repeat.clone(), ..Default::default() }));
    assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "it repeats in a way the server has no way of keeping"));
    let server = Script::new(&[]);
    let create = EventOp {
        kind: EventChangeKind::Create,
        remote: String::new(),
        change_key: String::new(),
        token: "tok-1".into(),
        ..update(EventFields { title: Some("Board".into()), repeat, ..Default::default() })
    };
    let outcome = push(&server, create);
    assert_eq!((outcome.result, outcome.error.as_str()), (EventResult::Refused, "it repeats in a way the server has no way of keeping"));
    for sent in server.asked() {
        assert!(!sent.contains("UpdateItem") && !sent.contains("CreateItem") && !sent.contains("FindItem"), "{sent}");
    }
}
/// A server that answers a list in another mailbox that asks for added properties with an empty
/// page, as Grommunio does; anything else as `script` says.
struct EmptyWhenAsked(Script);

impl crate::http::HttpExchange for EmptyWhenAsked {
    async fn exchange(&self, request: &crate::http::HttpRequest) -> Result<crate::http::HttpResponse, crate::http::TransportError> {
        let body = String::from_utf8_lossy(request.body());
        if body.contains("<m:FindItem") && body.contains("<t:AdditionalProperties>") {
            self.0.asked.lock().unwrap().push(body.into_owned());
            return Ok(crate::http::HttpResponse::new(200, view("").into_bytes()));
        }
        self.0.exchange(request).await
    }
}

/// Send `op` up through `server`, for the calendar of the shared mailbox `team@example.org`.
fn push_shared(server: &EmptyWhenAsked, op: EventOp) -> EventOutcome {
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let request = mailcraft_model::sync::EwsDirectoryRequest {
        account: 1,
        email: "ada@example.org".into(),
        mailbox: "team@example.org".into(),
        changes: Some(EventsUpload { ops: vec![op], ..Default::default() }),
        ..Default::default()
    };
    let cancel = std::sync::atomic::AtomicBool::new(false);
    let result = crate::standin::block_on(sync_directory(&client, server, &request, &cancel, &mut |_| true)).unwrap();
    result.uploaded.unwrap().outcomes.into_iter().next().unwrap()
}

/// In a shared mailbox's calendar (#2416), one day of a series is looked for plain, as the
/// calendar is read: a server that answers a richer view there with an empty page doesn't have
/// the change taken for "no such day" and lost.
#[test]
fn one_day_of_a_series_in_a_shared_mailbox_is_looked_for_plain() {
    let at = mailcraft_time::iso_to_timestamp("2026-10-14T09:00:00Z", 0).unwrap();
    let listed = r#"<t:CalendarItem><t:ItemId Id="o-14" ChangeKey="k-14"/></t:CalendarItem>"#;
    let read = whole(&[Some(occurrence("o-14", "k-14", "uid-1", "2026-10-14T09:00:00Z"))]);
    let server = EmptyWhenAsked(Script::new(&[master("sk-1"), view(listed), read, deleted()]));
    let op = EventOp { kind: EventChangeKind::Delete, series: "s-1".into(), change_key: "sk-1".into(), occurrence: at, ..Default::default() };
    assert_eq!(push_shared(&server, op).result, EventResult::Done);
    let asked = server.0.asked();
    assert!(asked.iter().any(|sent| sent.contains(r#"<m:DeleteItem"#) && sent.contains(r#"Id="o-14""#)), "{asked:?}");
    assert!(asked.iter().filter(|sent| sent.contains("<m:FindItem")).all(|sent| !sent.contains("AdditionalProperties")), "{asked:?}");
}

/// A new event tried before in a shared mailbox's calendar is looked for by its mark plain: found,
/// it is not made a second time.
#[test]
fn a_new_event_in_a_shared_mailbox_is_found_by_its_mark_and_not_made_twice() {
    let found = r#"<t:CalendarItem><t:ItemId Id="e-9" ChangeKey="ck-9"/></t:CalendarItem>"#;
    let server = EmptyWhenAsked(Script::new(&[view(found)]));
    let outcome = push_shared(&server, EventOp { tries: 1, ..lunch("mc-token-1") });
    assert_eq!((outcome.result, outcome.remote.as_str()), (EventResult::Done, "e-9"));
    assert!(server.0.asked().iter().all(|sent| !sent.contains("<m:CreateItem")));
}

/// A series whose rule on the server can't be kept here comes down with no rule (CodeRabbit on
/// #2471): the merge then drops the rule kept here, and its occurrences are events of their own.
/// Left out, a series known here would keep its old rule, and its old days with it.
#[test]
fn a_series_whose_rule_cant_be_kept_comes_down_with_no_rule() {
    let master = r#"<t:CalendarItem><t:ItemId Id="s-1" ChangeKey="sk-2"/><t:Subject>Stand-up</t:Subject><t:Start>2026-10-05T09:00:00Z</t:Start><t:End>2026-10-05T09:30:00Z</t:End><t:UID>uid-1</t:UID><t:CalendarItemType>RecurringMaster</t:CalendarItemType><t:Recurrence><t:RelativeMonthlyRecurrence><t:Interval>1</t:Interval><t:DaysOfWeek>Weekday</t:DaysOfWeek><t:DayOfWeekIndex>Last</t:DayOfWeekIndex></t:RelativeMonthlyRecurrence><t:NoEndRecurrence><t:StartDate>2026-10-05</t:StartDate></t:NoEndRecurrence></t:Recurrence></t:CalendarItem>"#;
    let listed = r#"<t:CalendarItem><t:ItemId Id="s-1" ChangeKey="sk-2"/><t:Start>2026-10-05T09:00:00Z</t:Start><t:End>2026-10-05T09:30:00Z</t:End><t:CalendarItemType>RecurringMaster</t:CalendarItemType></t:CalendarItem>"#;
    let days = [occurrence("o-30", "k-30", "uid-1", "2026-10-30T09:00:00Z")];
    let server = Script::new(&[view(listed), whole(&[Some(master.to_owned())]), view(&days.concat()), whole(&[Some(days[0].clone())])]);
    let client = crate::Client::new("http://127.0.0.1/EWS/Exchange.asmx", crate::Secret::new("test")).unwrap();
    let mut run = test_run(&client, &server);
    let Some(Ok(read)) =
        crate::standin::block_on(run.read_events(&calendar_folder(), "", 0, 2_000_000_000, false, &[], &mut crate::directory_run::EventsRoom::new()))
    else {
        panic!("not read")
    };
    let series = read.events.iter().find(|e| e.id == "s-1").expect("the series comes down");
    assert_eq!((series.kind, series.recurrence.is_none()), (mailcraft_model::remote::RemoteEventKind::SeriesMaster, true));
    let day = read.events.iter().find(|e| e.id == "o-30").expect("its occurrence comes down");
    assert_eq!(day.series, "s-1");
    assert!(read.complete);
}
