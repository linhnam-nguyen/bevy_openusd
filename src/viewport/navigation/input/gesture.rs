//! Exclusive ownership of a pointer-button sequence until every button is released.

use viewport_protocol::PointerButtons;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GestureOwner {
    #[default]
    Idle,
    Selection,
    Context,
    Navigation,
    Retired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NavigationMotion {
    None,
    Pan,
    Orbit,
}

#[derive(Debug, Default)]
pub(super) struct GestureArbitration {
    owner: GestureOwner,
}

impl GestureArbitration {
    pub(super) fn owner(&self) -> GestureOwner {
        self.owner
    }

    /// Returns true on a transition that invalidates a pending selection.
    /// A chord remains consumed after either button is released.
    pub(super) fn update(&mut self, buttons: PointerButtons) -> bool {
        let before = self.owner;
        self.owner = if buttons == PointerButtons::default() {
            GestureOwner::Idle
        } else if before == GestureOwner::Retired {
            GestureOwner::Retired
        } else if before == GestureOwner::Navigation
            || buttons.auxiliary
            || (buttons.primary && buttons.secondary)
        {
            GestureOwner::Navigation
        } else if before == GestureOwner::Idle {
            if buttons.primary {
                GestureOwner::Selection
            } else {
                GestureOwner::Context
            }
        } else if (before == GestureOwner::Selection && !buttons.primary)
            || (before == GestureOwner::Context && !buttons.secondary)
        {
            // A button swap without an observed all-up transition is ambiguous.
            GestureOwner::Retired
        } else {
            before
        };
        matches!(self.owner, GestureOwner::Navigation | GestureOwner::Retired)
            && self.owner != before
    }

    pub(super) fn retire(&mut self, buttons: PointerButtons) {
        self.owner = if buttons == PointerButtons::default() {
            GestureOwner::Idle
        } else {
            GestureOwner::Retired
        };
    }

    pub(super) fn navigation(&self, buttons: PointerButtons) -> NavigationMotion {
        if self.owner != GestureOwner::Navigation {
            return NavigationMotion::None;
        }
        if buttons.primary && buttons.secondary {
            NavigationMotion::Orbit
        } else if buttons.auxiliary {
            NavigationMotion::Pan
        } else {
            NavigationMotion::None
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/input/gesture_tests.rs"]
mod tests;
