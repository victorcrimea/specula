//! Sound and join notifications on the setup page. The game's audio needs a
//! loaded asset store and a frame loop, neither of which exists here, so the
//! two short cues are synthesized and the browser owns the generated sounds.

use std::rc::Rc;
use std::rc::Weak;

use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_futures::spawn_local;
use web_sys::AudioContext;
use web_sys::AudioContextState;
use web_sys::Document;
use web_sys::GainNode;
use web_sys::HtmlElement;
use web_sys::HtmlInputElement;
use web_sys::Notification;
use web_sys::NotificationOptions;
use web_sys::NotificationPermission;
use web_sys::OscillatorType;

use super::Shared;
use super::by_id;
use super::listen;
use super::show;
use crate::chat;
use crate::lang;
use crate::lang::translate;

const SOUND_KEY: &str = "specula.setup.sound";
const NOTIFICATIONS_KEY: &str = "specula.setup.join_notifications";

const UNSUPPORTED: &str = "Notifications need HTTPS and a browser that supports them.";
const REFUSED: &str =
    "Notifications were not enabled. Check this site's notification permission in your browser.";
const JOIN_BODY: &str = "%(name)s joined the setup.";

enum Cue {
    Join,
    Chat,
}

struct SetupAudio {
    context: AudioContext,
    output: GainNode,
}

pub(super) struct Alerts {
    document: Document,
    sound_box: HtmlInputElement,
    notification_box: HtmlInputElement,
    status: HtmlElement,
    sound: bool,
    notifications: bool,
    audio: Option<SetupAudio>,
}

impl Alerts {
    pub(super) fn new(document: &Document) -> Result<Alerts, String> {
        let sound_box: HtmlInputElement = by_id(document, "setup-sound")?;
        let notification_box: HtmlInputElement = by_id(document, "setup-notifications")?;
        let status: HtmlElement = by_id(document, "setup-alert-status")?;
        let sound = chat::setting(SOUND_KEY, true);
        sound_box.set_checked(sound);
        let notifications = notifications_supported()
            && chat::setting(NOTIFICATIONS_KEY, false)
            && Notification::permission() == NotificationPermission::Granted;
        notification_box.set_checked(notifications);
        let alerts = Alerts {
            document: document.clone(),
            sound_box,
            notification_box,
            status,
            sound,
            notifications,
            audio: None,
        };
        if !notifications_supported() {
            alerts.notification_box.set_disabled(true);
            alerts.show_status(UNSUPPORTED);
        }
        Ok(alerts)
    }

    pub(super) fn join(&mut self, name: &str) {
        self.play(Cue::Join);
        self.show_join_notification(name);
    }

    pub(super) fn chat(&self) {
        self.play(Cue::Chat);
    }

    fn show_status(&self, text: &str) {
        lang::set_text(&self.status, text);
        show(&self.status, true);
    }

    fn hide_status(&self) {
        show(&self.status, false);
    }

    fn set_sound(&mut self, on: bool) {
        self.sound = on;
        chat::store_setting(SOUND_KEY, on);
        if on {
            self.unlock_audio();
        }
        if let Some(audio) = &self.audio {
            audio.output.gain().set_value(if on { 1.0 } else { 0.0 });
        }
    }

    fn disable_notifications(&mut self) {
        self.notifications = false;
        chat::store_setting(NOTIFICATIONS_KEY, false);
        self.notification_box.set_checked(false);
        self.hide_status();
    }

    fn finish_permission(&mut self, wanted: bool) {
        let granted = notifications_supported()
            && Notification::permission() == NotificationPermission::Granted;
        if wanted && granted {
            self.notifications = true;
            chat::store_setting(NOTIFICATIONS_KEY, true);
            self.notification_box.set_checked(true);
            self.hide_status();
        } else if wanted {
            self.notifications = false;
            chat::store_setting(NOTIFICATIONS_KEY, false);
            self.notification_box.set_checked(false);
            self.show_status(REFUSED);
        } else {
            self.notifications = false;
            self.notification_box.set_checked(false);
        }
    }

    /// A browser only lets a context start in a user gesture, so creation is
    /// delayed until then even when the saved setting is on.
    fn unlock_audio(&mut self) {
        if !self.sound {
            return;
        }
        if self.audio.is_none() {
            let Ok(context) = AudioContext::new() else {
                return;
            };
            let Ok(output) = context.create_gain() else {
                return;
            };
            if output
                .connect_with_audio_node(&context.destination())
                .is_err()
            {
                return;
            }
            output.gain().set_value(1.0);
            self.audio = Some(SetupAudio { context, output });
        }
        if let Some(audio) = &self.audio
            && audio.context.state() == AudioContextState::Suspended
        {
            let _ = audio.context.resume();
        }
    }

    fn play(&self, cue: Cue) {
        if !self.sound {
            return;
        }
        let Some(audio) = &self.audio else {
            return;
        };
        if audio.context.state() != AudioContextState::Running {
            return;
        }
        let context = &audio.context;
        let now = context.current_time();
        let (first, second, peak, end): (f32, Option<f32>, f32, f64) = match cue {
            Cue::Join => (660.0, Some(880.0), 0.12, 0.22),
            Cue::Chat => (520.0, None, 0.08, 0.08),
        };
        let Ok(oscillator) = context.create_oscillator() else {
            return;
        };
        let Ok(envelope) = context.create_gain() else {
            return;
        };
        oscillator.set_type(OscillatorType::Sine);
        let frequency = oscillator.frequency();
        let _ = frequency.set_value_at_time(first, now);
        if let Some(second) = second {
            let _ = frequency.set_value_at_time(second, now + 0.10);
        }
        let gain = envelope.gain();
        let _ = gain.set_value_at_time(0.0, now);
        let _ = gain.linear_ramp_to_value_at_time(peak, now + 0.01);
        let _ = gain.set_value_at_time(peak, now + (end - 0.06).max(0.02));
        let _ = gain.linear_ramp_to_value_at_time(0.0, now + end);
        if oscillator.connect_with_audio_node(&envelope).is_err()
            || envelope.connect_with_audio_node(&audio.output).is_err()
        {
            return;
        }
        let _ = oscillator.stop_with_when(now + end);
        let _ = oscillator.start_with_when(now);
    }

    fn show_join_notification(&mut self, name: &str) {
        if !self.notifications
            || !self.document.hidden()
            || !notifications_supported()
            || Notification::permission() != NotificationPermission::Granted
        {
            return;
        }
        let body = lang::format(&translate(JOIN_BODY), &[("name", name)]);
        let options = NotificationOptions::new();
        options.set_body(&body);
        let Ok(shown) = Notification::new_with_options(&translate("Match Setup"), &options) else {
            self.disable_notifications();
            self.show_status(REFUSED);
            return;
        };
        let Some(window) = web_sys::window() else {
            return;
        };
        let close = shown.clone();
        let click = Closure::once_into_js(move || {
            let _ = window.focus();
            close.close();
        });
        shown.set_onclick(Some(click.unchecked_ref()));
    }
}

fn notifications_supported() -> bool {
    let Some(window) = web_sys::window() else {
        return false;
    };
    window.is_secure_context()
        && js_sys::Reflect::get(&window, &JsValue::from_str("Notification"))
            .is_ok_and(|value| !value.is_undefined() && !value.is_null())
}

pub(super) fn wire(page: &Shared) {
    let (sound_box, notification_box) = {
        let guard = page.borrow();
        (
            guard.alerts.sound_box.clone(),
            guard.alerts.notification_box.clone(),
        )
    };

    let weak = Rc::downgrade(page);
    listen(&sound_box, "change", move |_| {
        if let Some(page) = weak.upgrade() {
            let mut guard = page.borrow_mut();
            let on = guard.alerts.sound_box.checked();
            guard.alerts.set_sound(on);
        }
    });

    let weak = Rc::downgrade(page);
    listen(&notification_box, "change", move |_| {
        let Some(page) = weak.upgrade() else {
            return;
        };
        let wanted = page.borrow().alerts.notification_box.checked();
        if !wanted {
            page.borrow_mut().alerts.disable_notifications();
            return;
        }
        match Notification::request_permission() {
            Ok(promise) => {
                let weak: Weak<_> = Rc::downgrade(&page);
                spawn_local(async move {
                    let _ = JsFuture::from(promise).await;
                    if let Some(page) = weak.upgrade() {
                        let wanted = page.borrow().alerts.notification_box.checked();
                        page.borrow_mut().alerts.finish_permission(wanted);
                    }
                });
            }
            Err(_) => {
                page.borrow_mut().alerts.finish_permission(true);
            }
        }
    });

    let Some(window) = web_sys::window() else {
        return;
    };
    let weak = Rc::downgrade(page);
    let gesture = Closure::<dyn FnMut()>::new(move || {
        if let Some(page) = weak.upgrade() {
            page.borrow_mut().alerts.unlock_audio();
        }
    });
    for event in ["pointerdown", "keydown"] {
        let _ = window.add_event_listener_with_callback(event, gesture.as_ref().unchecked_ref());
    }
    gesture.forget();
}
