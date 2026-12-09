//! Bundled fonts. The type presets need fonts that many systems do not
//! have, so the binary carries them. Licenses: `assets/fonts/*.txt`.

use std::borrow::Cow;

use gpui_kit::App;

const FONTS: [&[u8]; 8] = [
    include_bytes!("../assets/fonts/Ubuntu-Regular.ttf"),
    include_bytes!("../assets/fonts/Ubuntu-Medium.ttf"),
    include_bytes!("../assets/fonts/CascadiaMono-Regular.ttf"),
    include_bytes!("../assets/fonts/CascadiaMono-SemiBold.ttf"),
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"),
    include_bytes!("../assets/fonts/JetBrainsMono-SemiBold.ttf"),
];

/// Register the bundled fonts with the GPUI text system.
pub fn register(cx: &mut App) {
    let fonts = FONTS.iter().map(|bytes| Cow::Borrowed(*bytes)).collect();
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        log::warn!("cannot load the bundled fonts: {err}");
    }
}
