//! The browser's own "Leave site?" question while the visitor holds a seat
//! in a running match: leaving drops the seat, while closing the tab or
//! typing another address cannot be intercepted any other way. While the
//! question is up the game is held paused, and released once the visitor
//! stays or the page goes on to leave, as an away seat is already paused.

use std::cell::Cell;
use std::cell::RefCell;
use std::rc::Weak;

use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;
use web_sys::Event;

use crate::App;
use crate::game_menu;

thread_local! {
    /// Set before leaving for a page chosen after our own confirmation, so
    /// the browser does not ask again.
    static SUPPRESSED: Cell<bool> = const { Cell::new(false) };
    /// A guard pause was posted and not yet released.
    static HELD: Cell<bool> = const { Cell::new(false) };
}

/// Silences the question for the rest of this page's life.
pub fn suppress() {
    SUPPRESSED.with(|suppressed| suppressed.set(true));
}

/// Lets go of the guard pause once the pause request has been answered, so
/// a resume cannot overtake it.
fn release_after(pause: js_sys::Promise) {
    wasm_bindgen_futures::spawn_local(async move {
        let _ = JsFuture::from(pause).await;
        release();
    });
}

/// Lets go of the guard pause from a page that is going away, where there
/// is no time to wait for the pause request.
fn release() {
    if HELD.with(|held| held.replace(false)) {
        let _ = game_menu::post_keepalive("resume");
    }
}

/// Registers the `beforeunload` and `pagehide` listeners on the 3D page.
pub fn start(app: Weak<RefCell<App>>) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let on_unload = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
        if SUPPRESSED.with(Cell::get) {
            return;
        }
        let (warn, pause) = match app.upgrade().and_then(|app| {
            app.try_borrow()
                .ok()
                .map(|app| (app.warn_on_leave(), app.should_guard_pause()))
        }) {
            Some(flags) => flags,
            None => return,
        };
        if !warn {
            return;
        }
        event.prevent_default();
        // Older Chrome and some embeds still require the legacy field.
        let _ = js_sys::Reflect::set(&event, &"returnValue".into(), &JsValue::from_str(""));
        if pause
            && !HELD.with(Cell::get)
            && let Some(pause) = game_menu::post_keepalive("pause")
        {
            HELD.with(|held| held.set(true));
            // The browser blocks timers while the question is up, so this
            // runs only when the visitor chose to stay.
            let on_stay = Closure::once_into_js(move || release_after(pause));
            if let Some(window) = web_sys::window() {
                let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
                    on_stay.unchecked_ref(),
                    0,
                );
            }
        }
    });
    let _ =
        window.add_event_listener_with_callback("beforeunload", on_unload.as_ref().unchecked_ref());
    on_unload.forget();
    let on_hide = Closure::<dyn FnMut()>::new(release);
    let _ = window.add_event_listener_with_callback("pagehide", on_hide.as_ref().unchecked_ref());
    on_hide.forget();
}
