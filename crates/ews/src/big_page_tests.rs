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

/// Kerio's folder listing was measured naming a folder with the id `<id>` — its own template
/// placeholder, leaked. A client that syncs it back fails on it, faulting with a code nobody
/// named, every run, forever. Such an id is no id: the folder is not listed and never asked
/// about; the rest of the mailbox reads as if it never existed.
#[test]
fn a_leaked_template_folder_is_never_listed_nor_asked_about() {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        let parent = s.folder_id("msgfolderroot").unwrap_or_default();
        s.rev = s.rev.saturating_add(1);
        let rev = s.rev;
        s.folders.push(crate::standin::Folder {
            distinguished: String::new(),
            id: "<id>".into(),
            name: "Broken template".into(),
            total: 0,
            unread: 0,
            parent,
            class: "IPF.Note".into(),
        });
        s.folder_log.push(crate::standin_mail::FolderLog { rev, id: "<id>".into(), kind: "Create" });
        s.deliver("inbox", "Real mail", true);
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    sync(&standin, &mut pieces);
    let listed: Vec<String> =
        pieces.iter().filter_map(|p| p.folders.as_ref()).flat_map(|listing| listing.changed.iter()).map(|f| f.id.clone()).collect();
    assert!(!listed.iter().any(|id| id == "<id>"), "the template-leaked folder is not taken in: {listed:?}");
    assert!(
        pieces.iter().all(|p| p.errors.is_empty()),
        "and the run says nothing about it: {:?}",
        pieces.iter().flat_map(|p| p.errors.clone()).collect::<Vec<_>>()
    );
}

/// folder is read afresh once instead of costing the run its problem, and the mail comes.
#[test]
fn a_delta_that_cant_be_told_is_a_state_lost_and_is_read_afresh() {
    let standin = StandIn::new();
    {
        let mut s = standin.state();
        s.deliver("inbox", "First", false);
    }
    let mut pieces: Vec<EwsMailResult> = Vec::new();
    sync(&standin, &mut pieces);
    let (folder, state) = pieces
        .iter()
        .flat_map(|p| p.pages.iter())
        .find(|page| page.messages.iter().any(|m| m.subject == "First"))
        .map(|page| (page.folder.clone(), page.state.clone()))
        .expect("a state to carry");
    {
        let mut s = standin.state();
        s.oversized_deltas = true;
        s.deliver("inbox", "Fresh one", false);
    }
    let request = EwsMailRequest {
        email: "ada@example.org".into(),
        url: URL.into(),
        states: vec![mailcraft_model::sync::EwsFolderState { folder, state }],
        ..Default::default()
    };
    let cancel = AtomicBool::new(false);
    let mut again: Vec<EwsMailResult> = Vec::new();
    block_on(sync_mail(&client(), &standin, &request, &cancel, &mut |_| true, &mut |piece| again.push(piece))).unwrap();
    for piece in &again {
        assert!(piece.errors.is_empty(), "the untellable state cost an afresh read, not a problem: {:?}", piece.errors);
    }
    assert!(again.iter().flat_map(|p| &p.pages).flat_map(|page| &page.messages).any(|m| m.subject == "Fresh one"), "and the mail came");
    let state = standin.state();
    assert!(
        state.requests.iter().filter(|a| a.operation == "SyncFolderItems").any(|a| !a.body.contains("<m:SyncState>S")),
        "the folder was asked afresh, from nothing"
    );
}
