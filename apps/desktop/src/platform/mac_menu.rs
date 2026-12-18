//! The system's own context menu on a Mac: an `NSMenu` popped up over
//! GPUI's view. Its tracking loop is modal, so it is opened from the run
//! loop after the frame that asked for it has been drawn, when nothing of
//! GPUI's is borrowed: opened inside GPUI's event handler, any event GPUI
//! was sent during tracking would find the app already borrowed.

// AppKit is reached through `unsafe`, each block saying why it is sound.
#![allow(unsafe_code)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use futures::channel::oneshot;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{NSMenu, NSMenuItem, NSView};
use objc2_foundation::{NSPoint, NSString};

use super::MenuItem;

thread_local! {
    /// The menu open now, for a script to put away.
    static OPEN: Cell<Option<Retained<NSMenu>>> = const { Cell::new(None) };
    /// The last Dock menu returned to AppKit and its target, kept alive until
    /// replaced on the next Dock right-click or cleared on quit.
    static DOCK: RefCell<Option<(Retained<NSMenu>, Retained<DockTarget>)>> =
        const { RefCell::new(None) };
}

/// Puts away the menu that is open, as Esc would.
#[cfg(feature = "dev-tools")]
pub(super) fn dismiss() {
    if let Some(menu) = OPEN.with(Cell::take) {
        menu.cancelTracking();
    }
}

struct Request {
    view: Retained<NSView>,
    items: Vec<MenuItem>,
    /// The action the menu opens with under the pointer, as a pop-up button's does.
    under: Option<usize>,
    at: NSPoint,
    /// Minimum menu width in points so narrow pop-ups still cover their trigger button.
    min_width: f32,
    answer: oneshot::Sender<Option<usize>>,
}

#[derive(Default)]
struct Ivars {
    request: RefCell<Option<Request>>,
    chosen: Cell<Option<isize>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this class
    // does not implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RitornelMenu"]
    #[ivars = Ivars]
    struct Target;

    impl Target {
        #[unsafe(method(chosen:))]
        fn chosen(&self, item: &NSMenuItem) {
            self.ivars().chosen.set(Some(item.tag()));
        }

        /// Runs from the run loop, not from GCD's main queue, so that
        /// GPUI's tasks, which are blocks on that queue, go on running
        /// while the menu tracks.
        #[unsafe(method(show))]
        fn show(&self) {
            let Some(request) = self.ivars().request.borrow_mut().take() else { return };
            let mtm = self.mtm();
            let mut numbered = 0;
            let menu = self.menu(&request.items, &mut numbered, mtm);
            if request.min_width > 0. {
                menu.setMinimumWidth(f64::from(request.min_width));
            }
            OPEN.with(|open| open.set(Some(menu.clone())));
            let opened = std::time::Instant::now();
            let positioned = request.under.and_then(|index| menu.itemWithTag(index as isize));
            menu.popUpMenuPositioningItem_atLocation_inView(positioned.as_deref(), request.at, Some(&request.view));
            OPEN.with(Cell::take);
            crate::debug(format_args!("menu: tracked for {} ms", opened.elapsed().as_millis()));
            let chosen = self.ivars().chosen.take().and_then(|tag| usize::try_from(tag).ok());
            let _ = request.answer.send(chosen);
        }
    }
);

impl Target {
    /// A menu of `items`, its actions numbered on from `numbered`.
    fn menu(
        &self,
        items: &[MenuItem],
        numbered: &mut usize,
        mtm: MainThreadMarker,
    ) -> Retained<NSMenu> {
        build_menu(self, sel!(chosen:), items, numbered, mtm)
    }
}

/// Builds an `NSMenu` from `items`, numbering every `MenuItem::Action` in order
/// and disabling auto-enabling so each item's `enabled` flag is honoured directly.
fn build_menu(
    target: &AnyObject,
    action: Sel,
    items: &[MenuItem],
    numbered: &mut usize,
    mtm: MainThreadMarker,
) -> Retained<NSMenu> {
    let menu = NSMenu::new(mtm);
    menu.setAutoenablesItems(false);
    for item in items {
        match item {
            MenuItem::Separator => menu.addItem(&NSMenuItem::separatorItem(mtm)),
            MenuItem::Action {
                title,
                enabled,
                checked,
            } => {
                let selector = enabled.then_some(action);
                // SAFETY: a fresh item; when enabled, `target` implements `action`.
                let entry = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(title),
                        selector,
                        &NSString::from_str(""),
                    )
                };
                entry.setTag(*numbered as isize);
                *numbered += 1;
                entry.setEnabled(*enabled);
                if *checked {
                    entry.setState(objc2_app_kit::NSControlStateValueOn);
                }
                if *enabled {
                    // SAFETY: callers retain `target` for the lifetime of the menu.
                    unsafe { entry.setTarget(Some(target)) };
                }
                menu.addItem(&entry);
            }
            MenuItem::Submenu { title, items } => {
                // SAFETY: a fresh item with no action: it opens its submenu.
                let entry = unsafe {
                    NSMenuItem::initWithTitle_action_keyEquivalent(
                        NSMenuItem::alloc(mtm),
                        &NSString::from_str(title),
                        None,
                        &NSString::from_str(""),
                    )
                };
                let sub = build_menu(target, action, items, numbered, mtm);
                sub.setTitle(&NSString::from_str(title));
                entry.setSubmenu(Some(&sub));
                menu.addItem(&entry);
            }
        }
    }
    menu
}

type OnChoose = Rc<dyn Fn(usize)>;

#[derive(Default)]
struct DockIvars {
    on_choose: RefCell<Option<OnChoose>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and this class does not
    // implement Drop.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "RitornelDockMenu"]
    #[ivars = DockIvars]
    struct DockTarget;

    impl DockTarget {
        #[unsafe(method(chosen:))]
        fn chosen(&self, item: &NSMenuItem) {
            let Some(index) = usize::try_from(item.tag()).ok() else {
                return;
            };
            let callback = self.ivars().on_choose.borrow().clone();
            if let Some(callback) = callback {
                callback(index);
            }
        }
    }
);

/// Builds a fresh Dock `NSMenu` for `items`, retains it and its target on the
/// main thread until the next Dock right-click or quit, and returns an unowned
/// pointer as `applicationDockMenu:` expects.
pub(super) fn dock_menu(
    items: &[MenuItem],
    on_choose: OnChoose,
    mtm: MainThreadMarker,
) -> *mut NSMenu {
    if items.is_empty() {
        clear_dock_menu();
        return std::ptr::null_mut();
    }
    let target = DockTarget::alloc(mtm).set_ivars(DockIvars {
        on_choose: RefCell::new(Some(on_choose)),
    });
    // SAFETY: NSObject's init.
    let target: Retained<DockTarget> = unsafe { msg_send![super(target), init] };
    let mut numbered = 0;
    let menu = build_menu(&target, sel!(chosen:), items, &mut numbered, mtm);
    let ptr = Retained::as_ptr(&menu).cast_mut();
    DOCK.with(|slot| *slot.borrow_mut() = Some((menu, target)));
    ptr
}

/// Releases the cached Dock menu and its target.
pub(super) fn clear_dock_menu() {
    DOCK.with(|slot| *slot.borrow_mut() = None);
}

/// Half the height of a standard AppKit `NSMenuItem` row in points.
/// `popUpMenuPositioningItem:atLocation:inView:` places the positioned item's
/// top edge at `location`, while callers pass the trigger button's vertical
/// midpoint so drawn and native menus share one anchor contract.
const POSITIONED_ITEM_HALF_HEIGHT: f32 = 11.;

/// Shows the menu at `x`, `y` (points from the view's top left). The
/// index of the item chosen, if any, once it has closed.
pub(super) async fn pop_up(
    view: Retained<NSView>,
    items: Vec<MenuItem>,
    under: Option<usize>,
    at_x: f32,
    at_y: f32,
    min_width: f32,
) -> Option<usize> {
    let mtm = MainThreadMarker::new()?;
    let height = view.frame().size.height;
    let gpui_y = if under.is_some() {
        (at_y - POSITIONED_ITEM_HALF_HEIGHT).max(0.)
    } else {
        at_y
    };
    let y = if view.isFlipped() {
        f64::from(gpui_y)
    } else {
        height - f64::from(gpui_y)
    };
    let (answer, answered) = oneshot::channel();
    let request = Request {
        view,
        items,
        under,
        at: NSPoint::new(f64::from(at_x), y),
        min_width,
        answer,
    };
    let target = Target::alloc(mtm).set_ivars(Ivars {
        request: RefCell::new(Some(request)),
        ..Ivars::default()
    });
    // SAFETY: NSObject's init.
    let target: Retained<Target> = unsafe { msg_send![super(target), init] };
    // SAFETY: `show` takes no argument; the run loop retains the target until it runs.
    let _: () = unsafe {
        msg_send![&*target, performSelector: sel!(show), withObject: None::<&AnyObject>, afterDelay: 0.0f64]
    };
    answered.await.ok().flatten()
}
