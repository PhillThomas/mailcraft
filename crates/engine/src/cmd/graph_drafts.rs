// SPDX-FileCopyrightText: MailCraft contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! Drafts of a Microsoft account up through Microsoft Graph (R3.4.1; R3 spec S23–S26).
//!
//! A draft saved here ([`ServerDraft::pending`]) goes up with the next run: what differs from what
//! the server last had of it ([`ServerDraft::synced`]), field by field, its attachments when they
//! changed, everything for one the server hasn't got yet (made with MailCraft's marker, as an
//! answer or a forward when it was begun as one to a message the server has). What comes back is
//! taken in by the draft's id here and its marker: the server's id, what went up, its change key.
//! A draft saved again while its run was under way stays pending for the next one.

use mailcraft_model::sync::{AttachmentUp, AttachmentsUp, DraftBody, DraftDone, DraftState, DraftUp, ServerDraft, ServerMessage, fingerprint};
use mailcraft_model::{FolderKind, Id, Mailbox, Message, Queued};

use crate::Session;

/// The drafts of `account` that wait to go up: at most `limit` spelled out, and how many there are.
pub fn draft_changes(s: &Session, account: Id, limit: usize) -> (Vec<DraftUp>, usize) {
    let mb = &s.mailbox;
    let outbox = mb.folder_of_kind(account, FolderKind::Outbox);
    let mut waiting: Vec<&Message> = mb
        .messages
        .values()
        .map(AsRef::as_ref)
        .filter(|m| m.account == account && m.draft && !m.local_only && !to_be_encrypted(m) && Some(m.folder) != outbox)
        .filter(|m| m.server_draft.as_ref().is_some_and(|d| d.pending))
        .collect();
    waiting.sort_by_key(|m| m.id);
    let count = waiting.len();
    // Compared and sent whole: a draft's body and files kept on disk (R6.1) are read for it, so
    // that it neither looks changed nor goes up empty. One that can't be read waits for the next run.
    let ups = waiting
        .into_iter()
        .take(limit)
        .filter_map(|m| match s.loaded_message(m.id) {
            Ok(m) => draft_up(&m),
            Err(e) => {
                log::warn!("draft {} waits to go up: {e}", m.id);
                None
            }
        })
        .collect();
    (ups, count)
}

/// How many drafts of `account` wait to go up (cheap: nothing is compared).
pub fn pending(mb: &Mailbox, account: Id) -> usize {
    let outbox = mb.folder_of_kind(account, FolderKind::Outbox);
    mb.messages
        .values()
        .filter(|m| {
            m.account == account
                && m.draft
                && !m.local_only
                && !to_be_encrypted(m)
                && Some(m.folder) != outbox
                && m.server_draft.as_ref().is_some_and(|d| d.pending)
        })
        .count()
}

/// Whether `m` is to go Encrypted (asked for, or planned at Send): what a server would be given of
/// it as a draft is its clear text, so it never goes up as one, however it got back to Drafts
/// (Undo Send, Cancel Send: review of #1116).
fn to_be_encrypted(m: &Message) -> bool {
    m.encrypt == Some(true) || m.encrypt_with.is_some()
}

/// What of `m` goes up: what differs from what the server last had.
pub fn draft_up(m: &Message) -> Option<DraftUp> {
    let sd = m.server_draft.as_ref()?;
    let id = m.server.as_ref().filter(|s| !s.gone).map(|s| s.id.clone()).unwrap_or_default();
    let now = DraftState::of(m);
    let synced = sd.synced.as_ref();
    let differs = |same: &dyn Fn(&DraftState) -> bool| !synced.is_some_and(same);
    let names = |state: &DraftState| {
        let mut all: Vec<(String, u64)> = state.attachments.iter().map(|a| (a.name.clone(), a.hash)).collect();
        all.sort();
        all
    };
    let attachments = differs(&|was| names(was) == names(&now)).then(|| AttachmentsUp {
        here: m.attachments.iter().map(AttachmentUp::of).collect(),
        synced: synced.map(|was| was.attachments.clone()).unwrap_or_default(),
    });
    Some(DraftUp {
        message: m.id,
        of: if id.is_empty() { sd.of.clone() } else { None },
        id,
        marker: sd.marker.clone(),
        change_key: m.server.as_ref().filter(|s| !s.gone).map(|s| s.change_key.clone()).unwrap_or_default(),
        saves: sd.saves,
        subject: differs(&|was| was.subject == now.subject).then(|| m.subject.clone()),
        body: differs(&|was| was.body == now.body).then(|| DraftBody::of(m)),
        to: differs(&|was| was.to == now.to).then(|| m.to.clone()),
        cc: differs(&|was| was.cc == now.cc).then(|| m.cc.clone()),
        bcc: differs(&|was| was.bcc == now.bcc).then(|| m.bcc.clone()),
        // (Nothing to say of where replies go, for a draft the server never had: none is set.)
        reply_to: differs(&|was| was.reply_to == now.reply_to).then(|| m.reply_to.clone()).filter(|r| synced.is_some() || !r.is_empty()),
        importance: differs(&|was| was.importance == now.importance).then_some(m.importance),
        // (Nor of a read receipt, for a draft the server never had that asks for none.)
        read_receipt: differs(&|was| was.read_receipt == now.read_receipt).then_some(m.read_receipt).filter(|on| synced.is_some() || *on),
        attachments,
    })
}

/// Everything of `m` as the owner has it, for a draft that is to be sent: every field and the
/// whole set of attachments, whatever the server last had. What was changed on the server since
/// (a Bcc, the body, an attachment added) is written over before the draft is sent, never sent
/// (AU2-14). `None` when `m` is no draft of the server's.
pub fn draft_up_whole(m: &Message) -> Option<DraftUp> {
    let up = draft_up(m)?;
    let synced = m.server_draft.as_ref().and_then(|sd| sd.synced.as_ref()).map(|was| was.attachments.clone()).unwrap_or_default();
    Some(DraftUp {
        subject: Some(m.subject.clone()),
        body: Some(DraftBody::of(m)),
        to: Some(m.to.clone()),
        cc: Some(m.cc.clone()),
        bcc: Some(m.bcc.clone()),
        reply_to: Some(m.reply_to.clone()),
        importance: Some(m.importance),
        read_receipt: Some(m.read_receipt),
        attachments: Some(up.attachments.unwrap_or_else(|| AttachmentsUp { here: m.attachments.iter().map(AttachmentUp::of).collect(), synced })),
        ..up
    })
}

/// A marker for a draft: a value used once, of the mailbox's own tag ([`Mailbox::draft_tag`]),
/// the draft's id here and `seed`. (Markers made before the tag, without it, are still read: a
/// marker is only ever compared whole.)
pub fn marker(tag: &str, id: Id, seed: u64) -> String {
    format!("mailcraft-draft-{tag}-{id:x}-{seed:x}")
}

/// How many messages' clear copies a run looks for ([`clear_copies`]).
const MAX_CLEAR_COPIES: usize = 10;

/// Whether `m` was sent, or waits to be sent, Encrypted (or is kept Encrypted, or is a draft kept
/// on this computer) and was a draft with a marker on the server: a clear copy a save made of it
/// may be in its Drafts there.
/// (Or a draft kept on this computer since Encrypt was turned on, which kept the marker of a save
/// whose answer never came; or one that goes Encrypted by the account's setting alone: CodeRabbit
/// on #1116.)
fn may_have_clear_copy(mb: &Mailbox, m: &Message, now: i64) -> bool {
    (!m.draft || m.local_only) && went_encrypted_with_marker(mb, m, now) && m.server_draft.as_ref().is_some_and(|sd| !sd.clear_looked)
}

/// The markers of `account`'s messages whose clear copy is to be looked for in the server's Drafts
/// (#30 part 7, review of #1116): a save that set out in the clear before the owner turned Encrypt
/// on and sent it, whose answer never came back (the program closed, the mailbox changed), left
/// one there that nothing here knows the id of. Looked for by the marker, which the message keeps
/// until its first whole look, across a restart too; and then, or once the message is gone from
/// here, by the mailbox's own list until a save of it can no longer arrive
/// ([`mailcraft_model::sync::ClearMarker`]).
pub fn clear_copies(mb: &Mailbox, account: Id, now: i64) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // (Those of messages not yet on the mailbox's list first; then the list, in its order, which a
    // look puts each at the end of: every marker gets its turn, CodeRabbit on #1116.)
    let kept: Vec<&String> = mb.clear_markers.iter().filter(|c| c.account == account).map(|c| &c.marker).collect();
    let of_messages = mb
        .messages
        .values()
        .filter(|m| m.account == account && may_have_clear_copy(mb, m, now))
        .filter_map(|m| m.server_draft.as_ref().map(|sd| &sd.marker))
        .filter(|marker| !kept.contains(marker));
    for marker in of_messages.chain(kept.iter().copied()) {
        if out.len() >= MAX_CLEAR_COPIES {
            break;
        }
        if !marker.is_empty() && !out.contains(marker) {
            out.push(marker.clone());
        }
    }
    out
}

/// Whether `m`, a message of `account`'s, may have left a clear copy on the server by a save whose
/// answer was lost: it went, or goes, Encrypted (by its own choice or by the account's setting:
/// planned now), and carries the marker of a save. (Never one the server has as its draft, by its
/// id: that copy is what goes, or went, unencrypted, and is not taken away.)
fn went_encrypted_with_marker(mb: &Mailbox, m: &Message, now: i64) -> bool {
    if !m.server_draft.as_ref().is_some_and(|sd| !sd.marker.is_empty()) {
        return false;
    }
    if m.encrypt == Some(true) || m.encrypt_with.is_some() || m.sealed_draft || (m.draft && m.local_only) {
        return true;
    }
    m.encrypt.is_none()
        && m.server.as_ref().is_none_or(|s| s.gone)
        && mb.account(m.account).is_some_and(|a| a.encryption.when_possible)
        && super::encrypting::decided(mb, m.clone(), now).encrypt_with.is_some()
}

/// Keep looking for the clear copies of message `id` of `account` after it is gone from here (sent,
/// its copy the server's): its marker goes to the mailbox's own list, until a save of it can no
/// longer arrive (CodeRabbit on #1116). Whether it was added.
pub fn keep_marker(mb: &mut Mailbox, account: Id, id: Id, now: i64) -> bool {
    let Some(marker) = mb
        .message(id)
        .filter(|m| m.account == account && went_encrypted_with_marker(mb, m, now))
        .and_then(|m| m.server_draft.as_ref())
        .map(|sd| sd.marker.clone())
    else {
        return false;
    };
    add_marker(mb, account, marker, now.saturating_add(mailcraft_model::sync::LATE_SAVE))
}

/// Keep looking for `marker`'s clear copies, of `account`'s, by the mailbox's list until `until`.
pub(crate) fn add_marker(mb: &mut Mailbox, account: Id, marker: String, until: i64) -> bool {
    if let Some(kept) = mb.clear_markers.iter_mut().find(|c| c.account == account && c.marker == marker) {
        let later = until.max(kept.until);
        let changed = later != kept.until;
        kept.until = later;
        return changed;
    }
    // (The oldest go first: bounded.)
    while mb.clear_markers.len() >= mailcraft_model::sync::MAX_CLEAR_MARKERS {
        mb.clear_markers.remove(0);
    }
    mb.clear_markers.push(mailcraft_model::sync::ClearMarker { account, marker, until, told: false });
    true
}

/// Take in a look for the clear copies with `looked.marker`, made at `now`: the owner is told of
/// every copy found, taken away or not (a copy the server keeps, once). A message whose look read
/// the whole list isn't looked for by itself again, but its marker is, by the mailbox's list, until
/// a save of it whose answer was lost can no longer arrive; a marker on that list goes from it after
/// a whole look from then on. Whether anything changed.
pub fn clear_copies_done(
    mb: &mut Mailbox,
    account: Id,
    looked: &mailcraft_model::sync::ClearCopies,
    now: i64,
    lang: mailcraft_i18n::Lang,
    said: &mut Vec<String>,
) -> bool {
    let marker = &looked.marker;
    let ids: Vec<Id> = mb
        .messages
        .values()
        .filter(|m| m.account == account && may_have_clear_copy(mb, m, now) && m.server_draft.as_ref().is_some_and(|sd| sd.marker == *marker))
        .map(|m| m.id)
        .collect();
    let mut changed = !ids.is_empty();
    let mut told = false;
    for id in &ids {
        let Ok(m) = mb.message_mut(*id) else { continue };
        // (Only marked as looked for: what else it knows of the server's copy stays, as a message
        // still waiting to go needs it to be sent, and to take that copy away when it goes.)
        // (Not when the list wasn't read to its end: looked for again next run, CodeRabbit on #1116.)
        if let Some(sd) = m.server_draft.as_mut() {
            sd.clear_looked = !looked.unfinished;
        }
        // The server's copy this message knew of was one of them: it has none now (nothing is
        // taken away when it goes, which would take the copy out of Deleted Items for good).
        if m.server.as_ref().is_some_and(|server| looked.taken.contains(&server.id)) {
            m.server = None;
        }
        let subject: String = m.subject.chars().filter(|c| !c.is_control()).take(60).collect();
        say(&subject, looked, lang, said);
        told = true;
    }
    // Looked for again until a save whose answer was lost can no longer arrive; one whose look
    // didn't finish, kept on the list too, so that it waits its turn behind the others.
    if !ids.is_empty() {
        changed |= add_marker(mb, account, marker.clone(), now.saturating_add(mailcraft_model::sync::LATE_SAVE));
    }
    if let Some(at) = mb.clear_markers.iter().position(|c| c.account == account && c.marker == *marker) {
        let kept = mb.clear_markers.get(at).cloned().unwrap_or_default();
        if !told {
            // (A copy the server keeps is said once; one taken away each time it is.)
            let refused = if kept.told { 0 } else { looked.refused };
            say(lang.t("(a message sent Encrypted)"), &mailcraft_model::sync::ClearCopies { refused, ..looked.clone() }, lang, said);
            if looked.refused > 0 && !kept.told {
                if let Some(c) = mb.clear_markers.get_mut(at) {
                    c.told = true;
                }
                changed = true;
            }
            changed |= !looked.taken.is_empty();
        }
        if !looked.unfinished && now >= kept.until {
            mb.clear_markers.remove(at);
            changed = true;
        } else if at.saturating_add(1) < mb.clear_markers.len() {
            // (Looked for: to the end of the list, the others' turn next.)
            let c = mb.clear_markers.remove(at);
            mb.clear_markers.push(c);
            changed = true;
        }
    }
    changed
}

/// Tell the owner what a look for the clear copies of `subject` found.
fn say(subject: &str, looked: &mailcraft_model::sync::ClearCopies, lang: mailcraft_i18n::Lang, said: &mut Vec<String>) {
    if !looked.taken.is_empty() {
        let what = lang.t("a copy saved on the server before, not Encrypted, was found in Drafts there and moved to its Deleted Items");
        said.push(format!("'{subject}': {what}"));
    }
    if looked.refused > 0 {
        let what = lang
            .t("a copy saved on the server before, not Encrypted, is in Drafts there and the server wouldn't let it be taken away: delete it there");
        said.push(format!("'{subject}': {what}"));
    }
}

/// A draft made on the server in the clear by a run that set out before the owner turned Encrypt
/// on and sent it (#30 part 7, review of #1116): the draft is no longer here (Send made it the
/// Outbox message that carries its marker), and what the server made of it is deleted there as a
/// discarded draft is, and the owner told so, never left there unsaid. Whether anything changed.
fn clear_copy_of_one_sent(mb: &mut Mailbox, account: Id, done: &DraftDone, lang: mailcraft_i18n::Lang, said: &mut Vec<String>) -> bool {
    let marker = &done.change.marker;
    if done.id.is_empty() || marker.is_empty() {
        return false;
    }
    let Some(sent) = mb.messages.values().find(|m| {
        m.account == account
            && m.server_draft.as_ref().is_some_and(|sd| sd.marker == *marker)
            && (m.encrypt == Some(true) || m.encrypt_with.is_some() || m.local_only)
    }) else {
        return false;
    };
    let subject: String = sent.subject.chars().filter(|c| !c.is_control()).take(60).collect();
    let queued = mb.queued.iter().any(|q| matches!(q, Queued::DeleteMessage { account: a, id, .. } if *a == account && *id == done.id));
    if queued {
        return false;
    }
    mb.queued.push(Queued::DeleteMessage { account, id: done.id.clone(), kept: None });
    let what = lang.t("the copy saved on the server before, not Encrypted, is being deleted there, and may stay among its deleted items for a while");
    said.push(format!("'{subject}': {what}"));
    true
}

/// Take in what became of one draft. Whether anything changed here; a line for the owner, when
/// the server wouldn't take it.
pub fn draft_done(mb: &mut Mailbox, account: Id, done: &DraftDone, lang: mailcraft_i18n::Lang, said: &mut Vec<String>) -> bool {
    let change = &done.change;
    let Some(m) = mb.message(change.message).filter(|m| m.account == account) else {
        return clear_copy_of_one_sent(mb, account, done, lang, said);
    };
    // Made on the server while Encrypt was turned on here (it set out before that save): the draft
    // stays on this computer now, and what the server was given of it, in the clear, is deleted
    // there as a discarded draft is (#30 part 7).
    if m.local_only && !done.id.is_empty() {
        let subject: String = m.subject.chars().filter(|c| !c.is_control()).take(60).collect();
        let there = Queued::DeleteMessage { account, id: done.id.clone(), kept: None };
        // (The owner is told, once, as for the copy of one sent: CodeRabbit on #1116.)
        if !mb.queued.iter().any(|q| matches!(q, Queued::DeleteMessage { account: a, id, .. } if *a == account && *id == done.id)) {
            mb.queued.push(there);
            let what = lang
                .t("the copy saved on the server before, not Encrypted, is being deleted there, and may stay among its deleted items for a while");
            said.push(format!("'{subject}': {what}"));
        }
        // (Its copy is accounted for: the marker that would have found it is no longer needed. Only
        // that one: a later save's marker still finds what that save may have left, CodeRabbit on
        // #1116.)
        if let Ok(m) = mb.message_mut(change.message)
            && m.server_draft.as_ref().is_some_and(|sd| sd.marker == change.marker)
        {
            m.server_draft = None;
        }
        return true;
    }
    let Some(sd) = m.server_draft.clone().filter(|sd| sd.marker == change.marker) else { return false };
    let subject: String = m.subject.chars().filter(|c| !c.is_control()).take(60).collect();
    let subject = if subject.trim().is_empty() { lang.t("(no subject)").to_string() } else { subject };
    let drafts_there =
        mb.folder_of_kind(account, FolderKind::Drafts).and_then(|f| mb.folder(f)).and_then(|f| f.server.as_ref()).map(|s| s.id.clone());
    if done.conflict {
        // Changed elsewhere too: the server's version comes down by itself, as a draft of its own.
        return keep_twice(mb, change.message, None).is_some();
    }
    if let Some(status) = done.refused {
        let Ok(m) = mb.message_mut(change.message) else { return false };
        let Some(sd) = m.server_draft.as_mut() else { return false };
        if matches!(status, 404 | 410) && !change.id.is_empty() {
            // The server's copy is gone: this one is made there again, nothing of it lost.
            log::info!("graph drafts: a draft was gone from the server; it is made there again");
            m.server = None;
            sd.synced = None;
        } else {
            // Not taken: it waits until it is saved again, and that is said once.
            sd.pending = false;
            let why = if status == 403 { lang.t("this account may not save it") } else { lang.t("it can't take it") };
            let line = lang.t("Couldn't save the draft '{subject}' on the server: the server says {why}.");
            said.push(mailcraft_i18n::fmt(line, &[("subject", &subject), ("why", why)]));
        }
        return true;
    }
    if !done.id.is_empty() {
        // Come down meanwhile (its make's answer was lost, and the delta brought it): that is this one.
        let twins: Vec<Id> = mb
            .messages
            .values()
            .filter(|o| o.account == account && o.id != change.message && o.server.as_ref().is_some_and(|s| s.id == done.id))
            .map(|o| o.id)
            .collect();
        for twin in twins {
            let _ = mb.forget_message(twin);
        }
    }
    let Ok(m) = mb.message_mut(change.message) else { return false };
    if !done.id.is_empty() {
        let folder = if done.folder.is_empty() { drafts_there.unwrap_or_default() } else { done.folder.clone() };
        match m.server.as_mut().filter(|s| s.id == done.id) {
            Some(server) => {
                if !done.change_key.is_empty() {
                    server.change_key = done.change_key.clone();
                }
                if !folder.is_empty() {
                    server.folder = folder;
                }
            }
            None => {
                m.server = Some(ServerMessage {
                    id: done.id.clone(),
                    folder,
                    read: Some(m.read),
                    flag: m.flag,
                    flag_due: m.flag_due,
                    categories: m.categories.clone(),
                    importance: m.importance,
                    change_key: done.change_key.clone(),
                    ..Default::default()
                })
            }
        }
    }
    let mut synced = sd.synced.clone();
    if done.fields {
        let state = synced.get_or_insert_with(DraftState::default);
        if let Some(subject) = &change.subject {
            state.subject = subject.clone();
        }
        if let Some(body) = &change.body {
            state.body = body.hash;
        }
        if let Some(to) = &change.to {
            state.to = to.clone();
        }
        if let Some(cc) = &change.cc {
            state.cc = cc.clone();
        }
        if let Some(bcc) = &change.bcc {
            state.bcc = bcc.clone();
        }
        if let Some(reply_to) = &change.reply_to {
            state.reply_to = reply_to.clone();
        }
        if let Some(read_receipt) = change.read_receipt {
            state.read_receipt = read_receipt;
        }
        if let Some(importance) = change.importance {
            state.importance = importance;
            if let Some(server) = m.server.as_mut() {
                server.importance = importance;
            }
        }
    }
    if let Some(attachments) = &done.attachments {
        synced.get_or_insert_with(DraftState::default).attachments = attachments.clone();
    }
    let complete = !done.id.is_empty() && done.fields && (change.attachments.is_none() || done.attachments.is_some());
    let sd = ServerDraft { synced, pending: sd.pending && !(complete && sd.saves == change.saves), ..sd };
    m.server_draft = Some(sd);
    true
}

/// A draft here and on the server each changed since the last run (S26): both are kept. The
/// server's comes down as `there` (under its server id: a draft of its own, or the message as
/// sent when the server sent it meanwhile, #611); this one lets go of the server's copy and is
/// made there anew with the next run. The id of the server's version here.
pub fn keep_twice(mb: &mut Mailbox, here: Id, there: Option<Message>) -> Option<Id> {
    let tag = mb.draft_tag();
    let m = mb.message_mut(here).ok()?;
    let key = m.server.as_ref().map(|s| s.change_key.clone()).unwrap_or_default();
    m.server = None;
    if let Some(sd) = m.server_draft.as_mut() {
        sd.synced = None;
        sd.pending = true;
        sd.saves = sd.saves.saturating_add(1);
        sd.marker = marker(&tag, here, fingerprint(key.as_bytes()) ^ u64::from(sd.saves));
    }
    log::info!("graph drafts: a draft was changed here and elsewhere; both are kept");
    match there {
        Some(there) => mb.add_message(there).ok(),
        None => Some(here),
    }
}

#[cfg(test)]
mod tests {
    use mailcraft_model::Mailbox;
    use mailcraft_model::sync::ServerMessage;
    use serde_json::json;

    use crate::Session;

    /// A draft saved again keeps its server id (it was dropped, and the server would have had a
    /// second draft made), its marker and its Message-ID; and it waits to go up again.
    #[test]
    fn a_draft_saved_again_keeps_its_server_id_and_waits_to_go_up() {
        let mut s = Session::at(Mailbox::with_local_account("", ""), 1_800_000_000, 0);
        let account = s.run("account.add", &json!({"email": "avery@mail.example", "kind": "microsoft"})).unwrap()["id"].as_u64().unwrap();
        s.run("mail.new", &json!({"account": account, "to": "kit@example.org", "subject": "One"})).unwrap();
        let draft = s.run("compose.saveDraft", &json!({})).unwrap()["draft"].as_u64().unwrap();
        let first = s.mailbox.message(draft).unwrap().clone();
        let sd = first.server_draft.clone().unwrap();
        assert!(sd.pending && sd.saves == 1 && !sd.marker.is_empty());
        assert_eq!(super::pending(&s.mailbox, account), 1);
        s.mailbox.message_mut(draft).unwrap().server = Some(ServerMessage { id: "AAkA-draft".into(), ..Default::default() });
        s.run("compose.set", &json!({"subject": "Two"})).unwrap();
        s.run("compose.saveDraft", &json!({})).unwrap();
        let again = s.mailbox.message(draft).unwrap();
        assert_eq!(again.server.as_ref().unwrap().id, "AAkA-draft");
        assert_eq!(again.message_id, first.message_id);
        let sd2 = again.server_draft.clone().unwrap();
        assert_eq!((sd2.marker.as_str(), sd2.saves, sd2.pending), (sd.marker.as_str(), 2, true));
        let up = super::draft_up(again).unwrap();
        assert_eq!((up.id.as_str(), up.subject.as_deref()), ("AAkA-draft", Some("Two")));
    }
}
