//! On macOS 27 a status button's native tooltip can linger over other apps.
//! Show a non-activating panel anchored to the button for the hover instead.

use std::{
	cell::{OnceCell, RefCell},
	ptr::NonNull,
};

use block2::RcBlock;
use objc2::{
	AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send,
	rc::{Retained, Weak},
	runtime::AnyObject,
	sel,
};
use objc2_app_kit::{
	NSAccessibility, NSBackingStoreType, NSColor, NSEvent, NSEventMask, NSFont,
	NSMenuDidBeginTrackingNotification, NSPanel, NSStatusBarButton, NSStatusWindowLevel,
	NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSVisualEffectMaterial, NSVisualEffectState,
	NSVisualEffectView, NSWindow, NSWindowAnimationBehavior, NSWindowCollectionBehavior,
	NSWindowStyleMask,
};
use objc2_foundation::{
	NSMouseInRect, NSNotification, NSNotificationCenter, NSObject, NSPoint, NSRect, NSSize,
	NSString, NSTimer,
};

/// The button owns its tracking area but holds the owner weakly.
pub(super) struct TrayTip {
	owner: Retained<TrayTipOwner>,
	area:  Retained<NSTrackingArea>,
}

struct Hover {
	button: Retained<NSStatusBarButton>,
	label:  Retained<NSTextField>,
	state:  RefCell<State>,
	panel:  OnceCell<Retained<NSPanel>>,
}

#[derive(Default)]
enum State {
	#[default]
	Idle,
	Waiting(Retained<NSTimer>),
	Visible([Option<Retained<AnyObject>>; 2]),
}

define_class!(
	// SAFETY: NSObject has no subclassing requirements. All callbacks and
	// the AppKit objects they touch live on the main thread.
	#[unsafe(super(NSObject))]
	#[thread_kind = MainThreadOnly]
	#[ivars = Hover]
	struct TrayTipOwner;

	impl TrayTipOwner {
		#[unsafe(method(mouseEntered:))]
		fn entered(&self, _event: &NSEvent) {
			self.arm();
		}

		#[unsafe(method(mouseExited:))]
		fn exited(&self, _event: &NSEvent) {
			self.dismiss();
		}

		#[unsafe(method(menuTracking:))]
		fn menu_tracking(&self, _notification: &NSNotification) {
			self.dismiss();
		}

		#[unsafe(method(showTip:))]
		fn show_tip(&self, _timer: &NSTimer) {
			self.refresh();
		}
	}
);

impl TrayTip {
	/// Keep the same tracking area through changes to the title and menu.
	pub(super) fn set(
		slot: &mut Option<Self>,
		button: &Retained<NSStatusBarButton>,
		text: Option<&str>,
	) {
		let text = text.filter(|s| !s.is_empty()).map(NSString::from_str);
		if !objc2::available!(macos = 27.0) {
			// Reassigning even the same text can orphan an open native tip.
			if button.toolTip() != text {
				button.setToolTip(text.as_deref());
			}
			return;
		}
		let Some(text) = text else {
			*slot = None;
			return;
		};
		if let Some(tip) = slot {
			let iv = tip.owner.ivars();
			if iv.label.stringValue() != text {
				iv.label.setStringValue(&text);
				iv.label.sizeToFit();
				button.setAccessibilityHelp(Some(&text));
				if matches!(*iv.state.borrow(), State::Visible(_)) {
					tip.owner.refresh();
				}
			}
			return;
		}
		button.setAccessibilityHelp(Some(&text));
		*slot = Some(Self::install(button, &text));
	}

	fn install(button: &Retained<NSStatusBarButton>, text: &NSString) -> Self {
		let mtm = button.mtm();
		let label = NSTextField::labelWithString(text, mtm);
		label.setFont(Some(&NSFont::toolTipsFontOfSize(0.0)));
		label.sizeToFit();
		let this = TrayTipOwner::alloc(mtm).set_ivars(Hover {
			button: button.clone(),
			label,
			state: RefCell::default(),
			panel: OnceCell::new(),
		});
		// SAFETY: NSObject's designated initializer.
		let owner: Retained<TrayTipOwner> = unsafe { msg_send![super(this), init] };
		// SAFETY: the owner implements both tracking callbacks and the menu
		// notification selector, and is retained until both are unregistered.
		let area = unsafe {
			NSNotificationCenter::defaultCenter().addObserver_selector_name_object(
				&owner,
				sel!(menuTracking:),
				Some(NSMenuDidBeginTrackingNotification),
				None,
			);
			NSTrackingArea::initWithRect_options_owner_userInfo(
				NSTrackingArea::alloc(),
				NSRect::ZERO,
				NSTrackingAreaOptions::MouseEnteredAndExited
					| NSTrackingAreaOptions::ActiveAlways
					| NSTrackingAreaOptions::InVisibleRect,
				Some(&owner),
				None,
			)
		};
		button.addTrackingArea(&area);
		Self { owner, area }
	}

	pub(super) fn dismiss(&self) {
		self.owner.dismiss();
	}
}

impl Drop for TrayTip {
	fn drop(&mut self) {
		let button = &self.owner.ivars().button;
		button.removeTrackingArea(&self.area);
		// SAFETY: this is the live observer registered in `set`.
		unsafe { NSNotificationCenter::defaultCenter().removeObserver(&self.owner) };
		self.dismiss();
		button.setAccessibilityHelp(None);
	}
}

impl TrayTipOwner {
	fn arm(&self) {
		let iv = self.ivars();
		if !matches!(*iv.state.borrow(), State::Idle) {
			return;
		}
		// SAFETY: showTip: takes one NSTimer. Its target lives until the
		// one-shot fires or is cancelled on this same main run loop.
		let timer = unsafe {
			NSTimer::scheduledTimerWithTimeInterval_target_selector_userInfo_repeats(
				0.5,
				self,
				sel!(showTip:),
				None,
				false,
			)
		};
		iv.state.replace(State::Waiting(timer));
	}

	fn dismiss(&self) {
		let iv = self.ivars();
		match iv.state.take() {
			State::Idle => {},
			State::Waiting(timer) => timer.invalidate(),
			State::Visible(monitors) => {
				for monitor in monitors.into_iter().flatten() {
					// SAFETY: each token came from NSEvent and is removed once.
					unsafe { NSEvent::removeMonitor(&monitor) };
				}
				if let Some(panel) = iv.panel.get() {
					panel.orderOut(None);
				}
			},
		}
	}

	/// AppKit can miss mouseExited: when the pointer moves into another
	/// app. Local and global monitors cover disjoint mouse event streams.
	fn watch_pointer(&self) {
		let mask = NSEventMask::MouseMoved
			| NSEventMask::LeftMouseDown
			| NSEventMask::RightMouseDown
			| NSEventMask::OtherMouseDown;
		let owner = Weak::new(self);
		let check = move |_: NonNull<NSEvent>| {
			if let Some(owner) = owner.load()
				&& owner.ivars().anchor(NSEvent::mouseLocation()).is_none()
			{
				owner.dismiss();
			}
		};
		let global =
			NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &RcBlock::new(check.clone()));
		let passthrough = RcBlock::new(move |event: NonNull<NSEvent>| {
			check(event);
			event.as_ptr()
		});
		// SAFETY: return the incoming event unchanged for normal delivery.
		let local =
			unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &passthrough) };
		self.ivars().state.replace(State::Visible([global, local]));
	}

	fn refresh(&self) {
		let iv = self.ivars();
		let Some((anchor, window)) = iv.anchor(NSEvent::mouseLocation()) else {
			self.dismiss();
			return;
		};
		let Some(screen) = window.screen() else {
			self.dismiss();
			return;
		};
		let frame = hover_frame(anchor, screen.frame(), iv.label.frame().size);
		let panel = iv.panel.get_or_init(|| iv.panel(frame));
		if panel.frame() != frame {
			panel.setFrame_display(frame, true);
		}
		if matches!(*iv.state.borrow(), State::Waiting(_)) {
			self.watch_pointer();
			panel.orderFrontRegardless();
		}
	}
}

impl Hover {
	fn anchor(&self, pointer: NSPoint) -> Option<(NSRect, Retained<NSWindow>)> {
		let button = &self.button;
		if button.isHiddenOrHasHiddenAncestor()
			|| button.isHighlighted()
			|| NSEvent::pressedMouseButtons() != 0
		{
			return None;
		}
		let window = button.window()?;
		let anchor =
			window.convertRectToScreen(button.convertRect_toView(button.visibleRect(), None));
		NSMouseInRect(pointer, anchor, false).then_some((anchor, window))
	}

	fn panel(&self, frame: NSRect) -> Retained<NSPanel> {
		let mtm = self.button.mtm();
		let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
			NSPanel::alloc(mtm),
			frame,
			NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel,
			NSBackingStoreType::Buffered,
			false,
		);
		// SAFETY: ownership stays with `Retained`, not the window on close.
		unsafe { panel.setReleasedWhenClosed(false) };
		panel.setRestorable(false);
		panel.setIgnoresMouseEvents(true);
		panel.setHidesOnDeactivate(false);
		panel.setLevel(NSStatusWindowLevel);
		panel.setAnimationBehavior(NSWindowAnimationBehavior::None);
		panel.setCollectionBehavior(
			NSWindowCollectionBehavior::MoveToActiveSpace
				| NSWindowCollectionBehavior::FullScreenAuxiliary,
		);
		panel.setOpaque(false);
		panel.setBackgroundColor(Some(&NSColor::clearColor()));
		panel.setHasShadow(true);
		let bounds = NSRect::new(NSPoint::ZERO, frame.size);
		let effect = NSVisualEffectView::initWithFrame(NSVisualEffectView::alloc(mtm), bounds);
		effect.setMaterial(NSVisualEffectMaterial::ToolTip);
		effect.setState(NSVisualEffectState::Active);
		effect.setWantsLayer(true);
		if let Some(layer) = effect.layer() {
			layer.setCornerRadius(6.0);
			layer.setMasksToBounds(true);
		}
		self.label.setFrameOrigin(INSET);
		effect.addSubview(&self.label);
		panel.setContentView(Some(&effect));
		panel
	}
}

const INSET: NSPoint = NSPoint::new(6.0, 4.0);

/// Screen coordinates, y up. Placement depends on the button, not the pointer.
fn hover_frame(anchor: NSRect, screen: NSRect, text: NSSize) -> NSRect {
	let width = (text.width + 2.0 * INSET.x).min(screen.size.width);
	let height = text.height + 2.0 * INSET.y;
	let x = (anchor.mid().x - width * 0.5)
		.round()
		.clamp(screen.min().x, screen.max().x - width);
	let y = anchor.min().y - height - 4.0;
	NSRect::new(NSPoint::new(x, y), NSSize::new(width, height))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn status_is_centered_below_the_button() {
		let screen = NSRect::new(NSPoint::ZERO, NSSize::new(1440.0, 900.0));
		let anchor = NSRect::new(NSPoint::new(920.0, 876.0), NSSize::new(24.0, 24.0));
		let tip = hover_frame(anchor, screen, NSSize::new(110.0, 16.0));
		assert!(tip.max().y < anchor.min().y);
		assert_eq!(tip.mid().x, anchor.mid().x);
	}

	#[test]
	fn a_wider_status_stays_on_the_buttons_display() {
		let screen = NSRect::new(NSPoint::new(-1280.0, 100.0), NSSize::new(1280.0, 800.0));
		let anchor = NSRect::new(NSPoint::new(-32.0, 876.0), NSSize::new(24.0, 24.0));
		let tip = hover_frame(anchor, screen, NSSize::new(270.0, 16.0));
		assert_eq!(tip.max().x, screen.max().x);
		assert!(tip.max().y < anchor.min().y);
	}
}
