//! Assets: the gpui-kit icons and the icons that the kit does not bundle by
//! default. The extra icons are Lucide SVGs (ISC licence:
//! `assets/icons/Lucide-ISC.txt`).

use std::borrow::Cow;

use gpui_kit::{AssetSource, Result, SharedString};

/// Speaker with sound waves: a track that plays.
pub const VOLUME_ON: &str = "revry/icons/volume-2.svg";
/// Speaker with a cross: a muted track.
pub const VOLUME_X: &str = "revry/icons/volume-x.svg";

const ICONS: [(&str, &[u8]); 2] = [
    (VOLUME_ON, include_bytes!("../assets/icons/volume-2.svg")),
    (VOLUME_X, include_bytes!("../assets/icons/volume-x.svg")),
];

/// The asset source of the app: the Revry icons, then the gpui-kit icons.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        match ICONS.iter().find(|(p, _)| *p == path) {
            Some((_, bytes)) => Ok(Some(Cow::Borrowed(bytes))),
            None => gpui_kit::assets::Assets.load(path),
        }
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut all = gpui_kit::assets::Assets.list(path)?;
        all.extend(
            ICONS
                .iter()
                .filter(|(p, _)| p.starts_with(path))
                .map(|(p, _)| SharedString::from(*p)),
        );
        Ok(all)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serves_the_revry_icons_and_the_kit_icons() {
        for path in [VOLUME_ON, VOLUME_X] {
            let bytes = Assets.load(path).unwrap().unwrap();
            assert!(bytes.starts_with(b"<svg"), "{path}");
        }
        let kit = gpui_kit::assets::IconName::Close;
        assert!(Assets.load(&kit.path()).unwrap().is_some());
    }
}
