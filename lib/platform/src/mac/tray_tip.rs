//! macOS 27 can leave a status button's native tooltip following the pointer
//! over other apps, even when its text never changes. Own just this tip: a
//! tracking area starts the delay and a non-activating panel stays anchored
//! to the button. Only an active hover has a timer.

use std::cell::{OnceCell, RefCell};

use objc2::{AnyThread, DefinedClass, MainThreadOnly, define_class, msg_send, rc::Retained, sel};
use objc2_app_kit::{
	NSAccessibility, NSBackingStoreType, NSColor, NSEvent, NSFont,
	NSMenuDidBeginTrackingNotification, NSPanel, NSStatusBarButton, NSStatusWindowLevel,
	NSTextField, NSTrackingArea, NSTrackingAreaOptions, NSVisualEffectMaterial, NSVisualEffectState,
	NSVisualEffectView, NSWindowAnimationBehavior, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_foundation::{
	NSDate, NSMouseInRect, NSNotification, NSNotificationCenter, NSObject, NSPoint, NSRect,
	NSRunLoop, NSRunLoopCommonModes, NSSize, NSString, NSTimer,
};

/// The button owns its tracking area but holds the owner weakly.
pub(super) struct TrayTip {
	owner: Retained<TrayTipOwner>,
	area:  Retained<NSTrackingArea>,
}

struct Hover {
	button: Retained<NSStatusBarButton>,
	label:  Retained<NSTextField>,
	timer:  RefCell<Option<Retained<NSTimer>>>,
	panel:  OnceCell<Retained<NSPanel>>,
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

		#[unsafe(method(checkHover:))]
		 fn check_hover(&self, timer: &NSTimer) {
			 if timer.isValid() {
				 self.refresh(NSEvent::mouseLocation());
			 }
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
				button.setAccessibilityLabel(Some(&text));
			}
			return;
		}
		button.setAccessibilityLabel(Some(&text));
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
			timer: RefCell::default(),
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
		button.setAccessibilityLabel(None);
	}
}

impl TrayTipOwner {
	fn arm(&self) {
		let iv = self.ivars();
		if iv.timer.borrow().is_some() {
			return;
		}
		// Wait for hover intent, then check for missed exits while visible.
		// SAFETY: checkHover: takes an NSTimer. The timer retains its target
		// until dismissed; both scheduling and invalidation are on main.
		let timer = unsafe {
			NSTimer::initWithFireDate_interval_target_selector_userInfo_repeats(
				NSTimer::alloc(),
				&NSDate::dateWithTimeIntervalSinceNow(0.5),
				0.1,
				self,
				sel!(checkHover:),
				None,
				true,
			)
		};
		// SAFETY: on main; the common modes include menu tracking.
		unsafe { NSRunLoop::mainRunLoop().addTimer_forMode(&timer, NSRunLoopCommonModes) };
		iv.timer.replace(Some(timer));
	}

	fn dismiss(&self) {
		let iv = self.ivars();
		if let Some(timer) = iv.timer.take() {
			timer.invalidate();
		}
		if let Some(panel) = iv.panel.get() {
			panel.orderOut(None);
		}
	}

	fn refresh(&self, pointer: NSPoint) {
		let iv = self.ivars();
		let Some(frame) = iv.frame(pointer) else {
			self.dismiss();
			return;
		};
		let panel = iv.panel.get_or_init(|| iv.panel(frame));
		if panel.frame() != frame {
			panel.setFrame_display(frame, true);
		}
		if !panel.isVisible() {
			panel.orderFrontRegardless();
		}
	}
}

impl Hover {
	fn frame(&self, pointer: NSPoint) -> Option<NSRect> {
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
		hover_frame(anchor, pointer, window.screen()?.frame(), self.label.frame().size)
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

/// Screen coordinates, y up. The pointer gates visibility, never position.
fn hover_frame(anchor: NSRect, pointer: NSPoint, screen: NSRect, text: NSSize) -> Option<NSRect> {
	if !NSMouseInRect(pointer, anchor, false) {
		return None;
	}
	let width = (text.width + 2.0 * INSET.x).min(screen.size.width);
	let height = text.height + 2.0 * INSET.y;
	let x = (anchor.mid().x - width * 0.5)
		.round()
		.clamp(screen.min().x, screen.max().x - width);
	let y = anchor.min().y - height - 4.0;
	Some(NSRect::new(NSPoint::new(x, y), NSSize::new(width, height)))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_missed_exit_hides_the_tip_instead_of_following_the_pointer() {
		let screen = NSRect::new(NSPoint::ZERO, NSSize::new(1440.0, 900.0));
		let anchor = NSRect::new(NSPoint::new(920.0, 876.0), NSSize::new(24.0, 24.0));
		let frame = |x, y| hover_frame(anchor, NSPoint::new(x, y), screen, NSSize::new(110.0, 16.0));
		let shown = frame(921.0, 880.0).unwrap();
		assert!(shown.max().y < anchor.min().y);
		assert_eq!(frame(943.0, 900.0), Some(shown));
		assert_eq!(frame(932.0, 875.0), None);
		assert_eq!(frame(600.0, 400.0), None);
		assert_eq!(frame(932.0, 890.0), Some(shown));
		assert_eq!(frame(944.0, 890.0), None);
	}

	#[test]
	fn a_wider_status_stays_on_the_buttons_display() {
		let screen = NSRect::new(NSPoint::new(-1280.0, 100.0), NSSize::new(1280.0, 800.0));
		let anchor = NSRect::new(NSPoint::new(-32.0, 876.0), NSSize::new(24.0, 24.0));
		let tip = hover_frame(anchor, anchor.mid(), screen, NSSize::new(270.0, 16.0)).unwrap();
		assert_eq!(tip.max().x, screen.max().x);
		assert!(tip.max().y < anchor.min().y);
	}
}
