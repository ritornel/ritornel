//! Desktop bridge to [`ritornel_ui::elastic`], enriching GPUI scroll events
//! with native platform rubber-band settings and gesture/momentum details.

#[cfg(feature = "dev-tools")]
pub(crate) use ritornel_ui::elastic::ScrollPhase;
pub(crate) use ritornel_ui::elastic::{Elastic, Wheel};

/// Converts GPUI's scroll event with the platform's rubber-band feel and
/// native scroll details when available.
pub(crate) fn wheel(event: &gpui::ScrollEvent) -> Wheel {
    Wheel::from_gpui(
        event,
        crate::platform::FEEL.rubber_band,
        crate::platform::scroll_details(),
    )
}
