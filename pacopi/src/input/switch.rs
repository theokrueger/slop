//! [`SwitchPosition`] — a latching two-position control.

/// Position of a latching two-position switch.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum SwitchPosition {
    /// Down / off / inactive.
    #[default]
    Off,
    /// Up / on / active.
    On,
}

impl SwitchPosition {
    /// From the usual boolean convention: `true` is [`SwitchPosition::On`].
    pub const fn from_bool(on: bool) -> Self {
        if on { Self::On } else { Self::Off }
    }

    /// `true` for [`SwitchPosition::On`].
    pub const fn is_on(self) -> bool {
        matches!(self, Self::On)
    }

    /// The other position — what a physical toggle does when flipped.
    pub const fn toggled(self) -> Self {
        match self {
            Self::Off => Self::On,
            Self::On => Self::Off,
        }
    }
}
