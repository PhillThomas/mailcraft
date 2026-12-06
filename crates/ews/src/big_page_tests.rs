// SPDX-FileCopyrightText: MailCraft contributors
// SPDX-License-Identifier: MIT OR Apache-2.0
//! A server that answers a page of a folder with more than any answer this program reads
//! (#964, measured on Kerio Connect, which sends whole messages when only the list was asked
//! for): the run asks for fewer changes at a time instead of never reading the folder, and
//! takes every message in.

use std::sync::atomic::AtomicBool;

use mailcraft_model::sync::{EwsMailRequest, EwsMailResult};

use crate::standin::{AUTHORIZATION, StandIn, block_on};
use crate::*;

const URL: &str = "https://mail.example.org/EWS/Exchange.asmx";

/// The weight of one item's asked-for properties. Three hundred of them at a page of two
/// hundred is 18 MB: over the 16 MiB any answer is read at (`RESPONSE_LIMIT`). At a page of a
/// hundred it is 9 MB: under, and the folder reads.
const PAD: usize = 90_000;
const ITEMS: usize = 300;

fn client() -> Client {
    Client::new(URL, Secret::new(AUTHORIZATION)).unwrap()
}

fn request() -> EwsMailRequest {
    EwsMailRequest { email: "ada@example.org".into(), url: URL.into(), list_folders: true, ..Default::default() }
}

/// One full run of the folder over the stand-in, pieces collected.
fn sync(standin: &StandIn, pieces: &mut Vec<EwsMailResult>) {
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
}

/// The stand-in with a heavy inbox: every message's `Preview` padded, as an item's weight is
/// what its asked-for properties weigh.
fn heavy_inbox() -> StandIn {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        for n in 0..ITEMS {
            let id = s.deliver("inbox", &format!("Heavy {n:03}"), false);
            if let Some(item) = s.items.iter_mut().find(|i| i.id == id) {
                item.preview = "x".repeat(PAD);
            }
        }
    }
    standin
}

#[test]
fn a_folder_whose_pages_are_too_heavy_is_read_in_smaller_pages() {
    let standin = heavy_inbox();
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    let subjects: Vec<String> = pieces.iter().flat_map(|p| &p.pages).flat_map(|page| &page.messages).map(|m| m.subject.clone()).collect();
    let mut sorted = subjects.clone();
    sorted.sort();
    assert_eq!(subjects.len(), ITEMS, "every message was listed, and none of them twice");
    sorted.dedup();
    assert_eq!(sorted.len(), ITEMS, "and every one of them a different message");
    for piece in &pieces {
        assert!(piece.errors.is_empty(), "the heavy pages were asked smaller, not failed: {:?}", piece.errors);
    }
    assert!(pieces.last().is_some_and(|p| p.whole), "the folder's delta reached its end");
    // (Before the shrinking: one ask, no message, and "The server's answer couldn't be used".)
    let asks = standin.state().requests.iter().filter(|r| r.operation == "SyncFolderItems").count();
    assert!(asks >= 4, "the page shrinks and the folder reads in pages of a hundred: {asks} asks");
}

#[test]
fn a_transport_that_refuses_heavy_answers_is_asked_smaller_too() {
    // (Over a socket the transport, not the reader, is the one that refuses an answer heavier
    // than the limit: `TransportError::BodyTooLarge`, which used to end the run as
    // "Couldn't reach the server" — the stall of #1783 as its owner met it.)
    let standin = heavy_inbox();
    standin.state().transport_caps_bodies = true;
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    let subjects: Vec<String> = pieces.iter().flat_map(|p| &p.pages).flat_map(|page| &page.messages).map(|m| m.subject.clone()).collect();
    let mut sorted = subjects.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), ITEMS, "every heavy message came down");
    assert_eq!(subjects.len(), ITEMS, "and none of them came down twice");
    for piece in &pieces {
        assert!(piece.errors.is_empty(), "refused pages are asked smaller, never a problem: {:?}", piece.errors);
    }
    assert!(pieces.last().is_some_and(|p| p.whole), "the folder's delta reached its end");
}

#[test]
fn a_message_heavier_than_the_floor_is_read_once_big_and_the_run_moves_on() {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        // (One message so heavy that a page of it alone outweighs the floor: the run shrinks
        // to the floor, reads this one answer big — within the one-off budget — and the mail
        // arrives instead of the folder dying (#2407).)
        let id = s.deliver("inbox", "Mountain", false);
        if let Some(item) = s.items.iter_mut().find(|i| i.id == id) {
            item.preview = "x".repeat(20_000_000);
        }
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    let problems: Vec<&String> = pieces.iter().flat_map(|p| &p.errors).collect();
    assert!(problems.is_empty(), "a monster read once big is no problem at all: {problems:?}");
    let arrived = pieces.iter().flat_map(|p| &p.pages).flat_map(|page| &page.messages).any(|m| m.subject == "Mountain");
    assert!(arrived, "the monster arrived as mail");
    let asks = standin.state().requests.iter().filter(|r| r.operation == "SyncFolderItems").count();
    // (9 asks down the ladder, and the floor asked once more with room: no loop, no more.)
    assert!((10..=31).contains(&asks), "the floor is asked big once and no further: {asks} asks");
}

#[test]
fn a_message_beyond_the_one_big_answer_costs_one_problem_and_no_loop() {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        // (A monster past the one answer's room even: the run shrinks to the floor, reads the
        // one answer big, the answer outweighs the room too, and the folder says one problem
        // exactly as it did — the budget has a limit and says so once, not forever (#2407).)
        let id = s.deliver("inbox", "Everest", false);
        if let Some(item) = s.items.iter_mut().find(|i| i.id == id) {
            item.preview = "x".repeat(70_000_000);
        }
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    let problems: Vec<&String> = pieces.iter().flat_map(|p| &p.errors).collect();
    assert_eq!(problems.len(), 1, "one problem said, as ever: {problems:?}");
    let asks = standin.state().requests.iter().filter(|r| r.operation == "SyncFolderItems").count();
    assert!((10..=31).contains(&asks), "the floor is asked big once and the folder is let go: {asks} asks");
}

#[test]
fn a_monster_in_the_changes_is_read_once_big_and_never_read_afresh() {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        s.deliver("inbox", "First", false);
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    let (folder, state) = pieces
        .iter()
        .flat_map(|p| &p.pages)
        .find(|page| page.messages.iter().any(|m| m.subject == "First"))
        .map(|page| (page.folder.clone(), page.state.clone()))
        .expect("a state to carry on from");
    {
        let mut s = standin.state();
        // (The delta answered past the floor however small the page: whole messages on the
        // list, a megabyte of answer saying one new message.)
        s.oversized_deltas = true;
        s.deliver("inbox", "Fresh one", false);
    }
    let second = EwsMailRequest {
        email: "ada@example.org".into(),
        url: URL.into(),
        states: vec![mailcraft_model::sync::EwsFolderState { folder: folder.clone(), state }],
        ..Default::default()
    };
    let before = standin.state().requests.len();
    let mut again: Vec<EwsMailResult> = Vec::new();
    block_on(sync_mail(&client(), &standin, &second, &cancel, &mut |_| true, &mut |piece| again.push(piece))).unwrap();
    for piece in &again {
        assert!(piece.errors.is_empty(), "an answer read once big is no error: {:?}", piece.errors);
    }
    assert!(again.iter().flat_map(|p| &p.pages).flat_map(|page| &page.messages).any(|m| m.subject == "Fresh one"), "the monster message arrived");
    let state = standin.state();
    assert!(
        !state
            .requests
            .iter()
            .skip(before)
            .any(|a| a.operation == "SyncFolderItems" && a.body.contains(&folder) && !a.body.contains("<m:SyncState>")),
        "the folder was never read afresh: the answer fit the one big read"
    );
}

/// A servlet with more monsters than a mailbox has a limit too: eight pages may cost a run
/// the heavy read each, and the ninth lets the folder go with its one problem — the budget
/// is per answer, and the count is per folder (review, #2407).
#[test]
fn a_folder_of_more_monsters_than_the_budget_dies_once() {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        s.deliver("inbox", "Quiet one", false);
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    let (folder, state) = pieces
        .iter()
        .flat_map(|p| &p.pages)
        .find(|page| page.messages.iter().any(|m| m.subject == "Quiet one"))
        .map(|page| (page.folder.clone(), page.state.clone()))
        .expect("a state to carry on from");
    {
        let mut s = standin.state();
        s.oversized_deltas = true;
        for n in 0..12 {
            s.deliver("inbox", &format!("Monster {n}"), false);
        }
    }
    let second = EwsMailRequest {
        email: "ada@example.org".into(),
        url: URL.into(),
        states: vec![mailcraft_model::sync::EwsFolderState { folder, state }],
        ..Default::default()
    };
    let mut again: Vec<EwsMailResult> = Vec::new();
    block_on(sync_mail(&client(), &standin, &second, &cancel, &mut |_| true, &mut |piece| again.push(piece))).unwrap();
    let problems: Vec<&String> = again.iter().flat_map(|p| &p.errors).collect();
    assert_eq!(problems.len(), 1, "past the budget the folder says one problem, not nine: {problems:?}");
    let asks = standin.state().requests.iter().filter(|r| r.operation == "SyncFolderItems").count();
    assert!((20..=32).contains(&asks), "the budget paid eight pages and the folder was let go: {asks} asks");
}

#[test]
fn the_folder_after_a_heavy_one_is_asked_at_the_full_page_again() {
    let standin = heavy_inbox();
    {
        let mut s = standin.state();
        for n in 0..3 {
            s.deliver("sentitems", &format!("Light {n}"), true);
        }
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    let cancel = AtomicBool::new(false);
    block_on(sync_mail(&client(), &standin, &request(), &cancel, &mut |_| true, &mut |piece| pieces.push(piece))).unwrap();
    for piece in &pieces {
        assert!(piece.errors.is_empty(), "both folders read: {:?}", piece.errors);
    }
    // (The inbox's pages halve; the page size is that folder's own lesson, and the next folder
    // is asked at the full page — not one, not a hundred, but the 200 every folder starts at.)
    let state = standin.state();
    let (inbox, sent) = (state.folder_id("inbox").unwrap(), state.folder_id("sentitems").unwrap());
    let asked = |id: &str| -> Vec<usize> {
        state
            .requests
            .iter()
            .filter(|r| r.operation == "SyncFolderItems" && r.body.contains(id))
            .filter_map(|r| r.body.split("MaxChangesReturned>").nth(1)?.split('<').next()?.trim().parse::<usize>().ok())
            .collect()
    };
    let (inbox, sent) = (asked(&inbox), asked(&sent));
    assert!(inbox.iter().any(|m| *m < crate::run::PAGE as usize && *m > 1), "the heavy inbox pages halved: {inbox:?}");
    assert_eq!(sent.first().copied(), Some(crate::run::PAGE as usize), "the folder after the heavy one starts at the full page: {sent:?}");
}

/// The three answers of a too-heavy response, told by who was asked (#1783 with #1947):
/// a read that is not a folder's page is that read's own trouble, a folder's page is asked
/// smaller, and a mutation's answer stays main's — lost, outcome unknown, never a plain failure.
#[test]
fn a_refused_weight_is_told_by_who_was_asked() {
    use crate::run::{Asked, Run};
    use std::future::ready;
    struct AlwaysRefused;
    impl HttpExchange for AlwaysRefused {
        fn exchange(&self, _request: &HttpRequest) -> impl Future<Output = Result<HttpResponse, TransportError>> {
            ready(Err(TransportError::BodyTooLarge))
        }
    }
    let client = client();
    let cancel = AtomicBool::new(false);
    let refused = AlwaysRefused;
    let never = |_reply: &Reply| -> Result<(), Error> { Err(Error::Unexpected) };
    let ask = |op: &str, once: bool| -> Result<(), Asked> {
        let mut wait = |_: u32| true;
        let mut run: Run<'_, AlwaysRefused> = Run::new(&client, &refused, &cancel, &mut wait);
        let op = Element::new(op);
        if once { block_on(run.ask_once(&op, &never)).unwrap() } else { block_on(run.ask(&op, &never)).unwrap() }
    };
    assert!(matches!(ask("m:GetItem", false), Err(Asked::Bad)), "a read of one item: that read's own trouble, as #1947 has it");
    assert!(matches!(ask(crate::items::SyncFolderItems::NAME, false), Err(Asked::TooLarge)), "a folder's page: asked smaller, #1783");
    assert!(matches!(ask("m:CreateItem", true), Err(Asked::Lost)), "a mutation: lost, outcome unknown — main's answer, kept");
}

/// A server measured not to bring the read state in its `Default` shape (#1783): an ask that
/// names it is answered, an ask that doesn't answers without it — which used to parse as
/// unread and flip a whole afresh-read folder. A read message must survive the fresh read in
/// the light shapes with its read state, because every shape now names it.
#[test]
fn a_read_message_survives_a_fresh_read_by_a_server_that_omits_the_read_state() {
    let standin = heavy_inbox();
    {
        let mut s = standin.state();
        s.omits_read_in_default = true;
        s.deliver("inbox", "Worth reading", true);
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    sync(&standin, &mut pieces);
    let read_one = pieces
        .iter()
        .flat_map(|p| &p.pages)
        .flat_map(|page| &page.messages)
        .find(|m| m.subject == "Worth reading")
        .expect("the read message came down the first time");
    assert_eq!(read_one.server.read, Some(true), "the first read brought the read state, which every shape names");
    // (The same folder read afresh again, as a folder whose state was lost is: the heavy pages
    // send the run down the shapes, and none of them may answer the read message unread.)
    let mut again: Vec<EwsMailResult> = Vec::new();
    sync(&standin, &mut again);
    let read_one = again
        .iter()
        .flat_map(|p| &p.pages)
        .flat_map(|page| &page.messages)
        .find(|m| m.subject == "Worth reading")
        .expect("the read message came down the fresh read too");
    assert_eq!(read_one.server.read, Some(true), "the fresh read kept it read: an answer without the read state would say nothing, never unread");
    assert!(
        again.iter().all(|piece| piece.errors.is_empty()),
        "the heavy folder's fresh read cost no problem: {:?}",
        again.iter().map(|p| &p.errors).collect::<Vec<_>>()
    );
}

/// Every page shape names the read state in its ask (measured, the lab: one server's `Default`
/// base answers without `IsRead`, and an answer without it parses as unread — a folder read
/// afresh in a light shape would turn its read messages unread by the folderful).
#[test]
fn every_page_shape_asks_for_the_read_state() {
    let standin = heavy_inbox();
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    sync(&standin, &mut pieces);
    let state = standin.state();
    let mut asked = 0;
    for ask in state.requests.iter().filter(|r| r.operation == "SyncFolderItems") {
        asked += 1;
        assert_eq!(ask.body.matches("message:IsRead").count(), 1, "a page shape named the read state otherwise than once");
    }
    assert!(asked >= 4, "the heavy folder made this run walk the asks: {asked} of them");
}
