//! The desktop adds device artwork to the shared icons.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};
pub(crate) use ritornel_ui::icons::icon;

use crate::devices::drawings;

pub(crate) fn disclosure(open: bool) -> gpui::Svg {
    icon(
        if open { "down" } else { "right" },
        12.,
        crate::theme::dim(),
    )
}

pub(crate) struct Icons;

impl AssetSource for Icons {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if let Some(svg) = path
            .strip_prefix("icons/")
            .and_then(|p| p.strip_suffix(".svg"))
            .and_then(drawings::picture)
        {
            return Ok(Some(Cow::Owned(svg.into_bytes())));
        }
        ritornel_ui::icons::Icons.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut icons = ritornel_ui::icons::Icons.list(path)?;
        icons.extend(drawings::pictures().map(|name| format!("icons/{name}.svg").into()));
        Ok(icons)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_serves_shared_icons() -> gpui::Result<()> {
        let path = "icons/marks/working.svg";
        assert!(Icons.list("")?.iter().any(|name| *name == path));
        assert!(
            Icons
                .load(path)?
                .is_some_and(|svg| svg.starts_with(b"<svg"))
        );
        Ok(())
    }
}
