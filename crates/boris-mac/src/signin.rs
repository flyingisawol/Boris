//! Sign-in dialogs: paste an nsec, or pair with a remote signer (NIP-46).
//!
//! Remote pairing waits on relays in the background while a modal alert is
//! up; when the signer answers, the task wakes the alert (`abortModal`) and
//! the result is picked up here.

use std::future::Future;
use std::sync::{Arc, Mutex};

use boris_nostr::keychain;
use boris_nostr::remote::{pair_bunker, Pairing, RemoteLogin};
use boris_nostr::Keys;
use dispatch2::DispatchQueue;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertThirdButtonReturn, NSApplication, NSFont,
    NSImageView, NSLineBreakMode, NSModalResponseAbort, NSPasteboard, NSPasteboardTypeString, NSSecureTextField, NSTextField,
    NSView,
};

use crate::app::{rect, runtime};
use crate::render::ns;

/// How the user chose to sign in.
pub enum Login {
    Local(Keys),
    Remote(RemoteLogin),
}

/// Asks how to sign in: paste an nsec (or ncryptsec + password), or use a
/// remote signer. `None` = user chose Quit.
pub fn prompt_sign_in(mtm: MainThreadMarker) -> Option<Login> {
    let mut error: Option<String> = None;
    loop {
        let a = NSAlert::new(mtm);
        a.setMessageText(&ns("Sign in to Boris"));
        let mut info = "Paste your nsec to sign-in. It's stored only in your macOS Keychain and never leaves this Mac.\n\nOr use a remote signer (Amber, nsec.app, …) so Boris never holds your key.".to_string();
        if let Some(e) = error.take() {
            info = format!("{e}\n\n{info}");
        }
        a.setInformativeText(&ns(&info));
        a.addButtonWithTitle(&ns("Sign In"));
        a.addButtonWithTitle(&ns("Quit"));
        a.addButtonWithTitle(&ns("Use Remote Signer\u{2026}"));
        let field = NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), rect(0.0, 0.0, 320.0, 24.0));
        field.setPlaceholderString(Some(&ns("nsec1…")));
        a.setAccessoryView(Some(&field));
        a.window().setInitialFirstResponder(Some(&field));
        let response = a.runModal();
        if response == NSAlertThirdButtonReturn {
            if let Some(login) = prompt_remote(mtm) {
                return Some(Login::Remote(login));
            }
            continue;
        }
        if response != NSAlertFirstButtonReturn {
            return None;
        }
        let secret = field.stringValue().to_string();
        let password = if secret.trim().starts_with("ncryptsec1") { prompt_password(mtm) } else { None };
        match keychain::parse_secret(&secret, password.as_deref()) {
            Ok(keys) => return Some(Login::Local(keys)),
            Err(e) => error = Some(e.to_string()),
        }
    }
}

pub fn prompt_password(mtm: MainThreadMarker) -> Option<String> {
    let a = NSAlert::new(mtm);
    a.setMessageText(&ns("Password for your ncryptsec"));
    a.addButtonWithTitle(&ns("Unlock"));
    a.addButtonWithTitle(&ns("Cancel"));
    let field = NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), rect(0.0, 0.0, 320.0, 24.0));
    a.setAccessoryView(Some(&field));
    a.window().setInitialFirstResponder(Some(&field));
    (a.runModal() == NSAlertFirstButtonReturn).then(|| field.stringValue().to_string())
}

/// Pairs with a remote signer: shows a nostrconnect:// QR code (and link)
/// to scan, and accepts a pasted bunker:// link. `None` = user went back.
fn prompt_remote(mtm: MainThreadMarker) -> Option<RemoteLogin> {
    let mut note: Option<String> = None;
    'pair: loop {
        let pairing = Pairing::new();
        let link = pairing.uri.clone();
        let (slot, task) = background(pairing.wait());
        loop {
            if let Some(result) = slot.lock().unwrap().take() {
                match result {
                    Ok(login) => return Some(login),
                    Err(e) => {
                        note = Some(e);
                        continue 'pair;
                    }
                }
            }
            let a = NSAlert::new(mtm);
            a.setMessageText(&ns("Sign in with a remote signer"));
            let mut info = "Scan this code with your signer app, or paste a bunker:// link from your signer below. Your secret key stays in the signer.".to_string();
            if let Some(n) = note.take() {
                info = format!("{n}\n\n{info}");
            }
            a.setInformativeText(&ns(&info));
            a.addButtonWithTitle(&ns("Connect"));
            a.addButtonWithTitle(&ns("Back"));
            a.addButtonWithTitle(&ns("Copy Link"));
            let (view, field) = remote_view(mtm, &link);
            a.setAccessoryView(Some(&view));
            a.window().setInitialFirstResponder(Some(&field));
            let response = a.runModal();
            if response == NSModalResponseAbort {
                continue; // the pairing task finished: handled at the top
            }
            if response == NSAlertThirdButtonReturn {
                let pb = NSPasteboard::generalPasteboard();
                pb.clearContents();
                pb.setString_forType(&ns(&link), unsafe { NSPasteboardTypeString });
                note = Some("Link copied — paste it into your signer.".into());
                continue;
            }
            if response == NSAlertSecondButtonReturn {
                task.abort();
                return None;
            }
            let bunker = field.stringValue().to_string();
            if bunker.trim().is_empty() {
                note = Some("Paste a bunker:// link, or scan the code with your signer.".into());
                continue;
            }
            task.abort();
            let waiting = "Approve Boris in your signer. (Some signers open a page in your browser to approve.)";
            match wait_or_cancel(mtm, "Waiting for your signer\u{2026}", waiting, async move { pair_bunker(&bunker).await }) {
                Some(Ok(login)) => return Some(login),
                Some(Err(e)) => note = Some(e),
                None => {}
            }
            continue 'pair;
        }
    }
}

/// The QR code, the link as selectable text, and a field for a bunker:// link.
fn remote_view(mtm: MainThreadMarker, link: &str) -> (objc2::rc::Retained<NSView>, objc2::rc::Retained<NSTextField>) {
    const W: f64 = 320.0;
    const QR: f64 = 200.0;
    let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 0.0, W, QR + 64.0));

    if let Some(image) = crate::qr::image(link, QR) {
        let iv = NSImageView::imageViewWithImage(&image, mtm);
        iv.setFrame(rect((W - QR) / 2.0, 64.0, QR, QR));
        view.addSubview(&iv);
    }

    let text = NSTextField::labelWithString(&ns(link), mtm);
    text.setSelectable(true);
    text.setFont(Some(&NSFont::monospacedSystemFontOfSize_weight(10.0, unsafe { objc2_app_kit::NSFontWeightRegular })));
    text.setTextColor(Some(&objc2_app_kit::NSColor::secondaryLabelColor()));
    text.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    text.setFrame(rect(0.0, 38.0, W, 18.0));
    view.addSubview(&text);

    let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(0.0, 0.0, W, 24.0));
    field.setPlaceholderString(Some(&ns("bunker://…")));
    view.addSubview(&field);
    (view, field)
}

type Slot<T> = Arc<Mutex<Option<Result<T, String>>>>;

/// Runs `fut` on the runtime; its result lands in the slot and wakes any
/// modal alert that's up.
fn background<T: Send + 'static>(fut: impl Future<Output = Result<T, String>> + Send + 'static) -> (Slot<T>, tokio::task::JoinHandle<()>) {
    let slot: Slot<T> = Arc::new(Mutex::new(None));
    let out = slot.clone();
    let task = runtime().spawn(async move {
        let result = fut.await;
        *out.lock().unwrap() = Some(result);
        DispatchQueue::main().exec_async(|| {
            let Some(mtm) = MainThreadMarker::new() else { return };
            let app = NSApplication::sharedApplication(mtm);
            if app.modalWindow().is_some() {
                app.abortModal();
            }
        });
    });
    (slot, task)
}

/// Shows a "waiting" alert with Cancel until `fut` finishes. `None` = cancelled.
fn wait_or_cancel<T: Send + 'static>(
    mtm: MainThreadMarker,
    title: &str,
    body: &str,
    fut: impl Future<Output = Result<T, String>> + Send + 'static,
) -> Option<Result<T, String>> {
    let (slot, task) = background(fut);
    loop {
        if let Some(result) = slot.lock().unwrap().take() {
            return Some(result);
        }
        let a = NSAlert::new(mtm);
        a.setMessageText(&ns(title));
        a.setInformativeText(&ns(body));
        a.addButtonWithTitle(&ns("Cancel"));
        if a.runModal() != NSModalResponseAbort {
            task.abort();
            return None;
        }
    }
}
