//! Menu bar icon (NSStatusItem) and the Dock-vs-menu-bar activation policy.
//! Left click opens Devices in the strip (or folds it); right (or ctrl) click opens the
//! Open / Quit menu. Both set a flag and wake egui; `App::logic` acts on it.

use std::{
    cell::RefCell,
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use eframe::egui;
use objc2::{
    AllocAnyThread, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained,
    runtime::AnyObject, runtime::NSObject, sel,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSColor, NSEventMask, NSEventModifierFlags,
    NSEventType, NSImage, NSImageSymbolConfiguration, NSMenu, NSMenuItem, NSStatusBar,
    NSStatusItem, NSVariableStatusItemLength,
};
use objc2_foundation::{NSData, NSSize, NSString};

static QUIT: AtomicBool = AtomicBool::new(false);
static OPEN: AtomicBool = AtomicBool::new(false);
static CTX: OnceLock<egui::Context> = OnceLock::new();

thread_local! {
    // The live status item and its right-click menu, for the click handler.
    static ITEM: RefCell<Option<(Retained<NSStatusItem>, Retained<NSMenu>)>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RecordrMenuTarget"]
    struct Target;

    impl Target {
        #[unsafe(method(clicked:))]
        fn clicked(&self, _sender: Option<&AnyObject>) {
            let app = NSApplication::sharedApplication(self.mtm());
            let right = app.currentEvent().is_some_and(|e| {
                e.r#type() == NSEventType::RightMouseUp
                    || e.modifierFlags().contains(NSEventModifierFlags::Control)
            });
            if right {
                // Attach the menu just for this click, so a left click stays a plain action.
                ITEM.with_borrow(|i| {
                    if let Some((item, menu)) = i {
                        item.setMenu(Some(menu));
                        if let Some(b) = item.button(self.mtm()) {
                            unsafe { b.performClick(None) };
                        }
                        item.setMenu(None);
                    }
                });
            } else {
                OPEN.store(true, Relaxed);
                wake();
            }
        }

        #[unsafe(method(open:))]
        fn open(&self, _sender: Option<&AnyObject>) {
            OPEN.store(true, Relaxed);
            wake();
        }

        #[unsafe(method(quit:))]
        fn quit(&self, _sender: Option<&AnyObject>) {
            // `logic` runs while nothing is shown, sees the flag, and closes (saving state).
            QUIT.store(true, Relaxed);
            wake();
        }
    }
);

fn wake() {
    if let Some(ctx) = CTX.get() {
        ctx.request_repaint();
    }
}

pub fn take_quit() -> bool {
    QUIT.swap(false, Relaxed)
}

/// The icon was clicked, or Open chosen: open Devices in the strip.
pub fn take_open() -> bool {
    OPEN.swap(false, Relaxed)
}

pub struct Tray {
    item: Retained<NSStatusItem>,
    _target: Retained<Target>, // menu items hold their target weakly
    recording: Option<bool>,
}

impl Tray {
    pub fn new(ctx: &egui::Context) -> Self {
        let _ = CTX.set(ctx.clone());
        let mtm = MainThreadMarker::new().expect("main thread");
        let target: Retained<Target> = unsafe { msg_send![Target::alloc(mtm), init] };
        let menu = NSMenu::new(mtm);
        for (title, action) in [("Open recordr", sel!(open:)), ("Quit recordr", sel!(quit:))] {
            let item = unsafe {
                NSMenuItem::initWithTitle_action_keyEquivalent(
                    NSMenuItem::alloc(mtm),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::new(),
                )
            };
            unsafe { item.setTarget(Some(&target)) };
            menu.addItem(&item);
        }
        let item = NSStatusBar::systemStatusBar().statusItemWithLength(NSVariableStatusItemLength);
        if let Some(b) = item.button(mtm) {
            unsafe {
                b.setTarget(Some(&target));
                b.setAction(Some(sel!(clicked:)));
            }
            b.sendActionOn(NSEventMask::LeftMouseUp | NSEventMask::RightMouseUp);
        }
        ITEM.set(Some((item.clone(), menu)));
        let mut tray = Tray {
            item,
            _target: target,
            recording: None,
        };
        tray.set_recording(false);
        tray
    }

    /// The app icon's loop (a template image, so it follows the menu bar's color);
    /// a red record dot while any device records.
    pub fn set_recording(&mut self, on: bool) {
        if self.recording == Some(on) {
            return;
        }
        self.recording = Some(on);
        let mtm = MainThreadMarker::new().expect("main thread");
        let Some(button) = self.item.button(mtm) else {
            return;
        };
        let image = icon(on);
        button.setImage(image.as_deref());
    }
}

/// Waveform (template, follows the menu bar's color), or a red record dot.
pub(crate) fn icon(on: bool) -> Option<Retained<NSImage>> {
    if !on {
        // The app icon's loop as a template image; NSImage reads SVG natively (macOS 14+).
        let data = NSData::with_bytes(include_bytes!("../assets/menubar.svg"));
        let image = NSImage::initWithData(NSImage::alloc(), &data)?;
        image.setTemplate(true);
        image.setSize(NSSize::new(18.0, 18.0));
        image.setAccessibilityDescription(Some(&NSString::from_str("recordr")));
        return Some(image);
    }
    let image = NSImage::imageWithSystemSymbolName_accessibilityDescription(
        &NSString::from_str("record.circle.fill"),
        Some(&NSString::from_str("recordr: recording")),
    )?;
    // The menu bar draws template images monochrome and ignores contentTintColor,
    // so bake the red into the symbol and opt out of templating.
    let red =
        NSImageSymbolConfiguration::configurationWithHierarchicalColor(&NSColor::systemRedColor());
    let image = image.imageWithSymbolConfiguration(&red).unwrap_or(image);
    image.setTemplate(false);
    Some(image)
}

impl Drop for Tray {
    fn drop(&mut self) {
        ITEM.set(None);
        NSStatusBar::systemStatusBar().removeStatusItem(&self.item);
    }
}

/// With a Dock icon (Regular) or menu bar only (Accessory).
pub fn set_dock(visible: bool) {
    let mtm = MainThreadMarker::new().expect("main thread");
    let policy = if visible {
        NSApplicationActivationPolicy::Regular
    } else {
        NSApplicationActivationPolicy::Accessory
    };
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(policy);
}
