use eframe::egui::IconData;
use std::sync::Arc;

const ICON_SIZE: u32 = 64;
const ICON_64_RGBA: &[u8; (ICON_SIZE * ICON_SIZE * 4) as usize] =
    include_bytes!("../assets/icon_64.rgba");

/// Returns the embedded 64x64 straight-RGBA window/taskbar icon for NulKast.
pub fn app_icon() -> Arc<IconData> {
    Arc::new(IconData {
        rgba: ICON_64_RGBA.to_vec(),
        width: ICON_SIZE,
        height: ICON_SIZE,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icon_dimensions_and_alpha_are_valid() {
        let icon = app_icon();
        assert_eq!(icon.width, 64);
        assert_eq!(icon.height, 64);
        assert_eq!(icon.rgba.len(), 64 * 64 * 4);
        // Corner pixel (0, 0) outside the rounded squircle must be transparent.
        assert_eq!(icon.rgba[3], 0);
        // Center pixel (32, 32) inside the squircle must be fully opaque.
        let center_alpha_idx = (32 * 64 + 32) * 4 + 3;
        assert_eq!(icon.rgba[center_alpha_idx], 255);
    }
}
