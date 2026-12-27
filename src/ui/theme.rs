//! Flat, neutral-monochrome OLED-dark and crisp light palettes plus egui style application.

pub use wooly_ui::theme::{apply_theme, font_atlas_epoch, resolve_theme, ThemeColors};

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{FontFamily, FontId, TextStyle};

    #[test]
    fn apply_theme_styles_both_dark_and_light_slots() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::dark();
        apply_theme(&ctx, &theme);
        assert_eq!(ctx.theme(), egui::Theme::Dark);
        for slot in [egui::Theme::Dark, egui::Theme::Light] {
            let style = ctx.style_of(slot);
            assert_eq!(style.visuals.panel_fill, theme.bg_base);
            assert_eq!(style.visuals.window_fill, theme.bg_surface);
            assert_eq!(style.visuals.override_text_color, Some(theme.text_primary));
            assert_eq!(style.spacing.item_spacing, egui::vec2(6.0, 6.0));
            assert_eq!(
                style.text_styles.get(&TextStyle::Body),
                Some(&FontId::new(13.0, FontFamily::Proportional))
            );
        }
    }

    #[test]
    fn apply_theme_light_styles_both_slots() {
        let ctx = egui::Context::default();
        let theme = ThemeColors::light();
        apply_theme(&ctx, &theme);
        assert_eq!(ctx.theme(), egui::Theme::Light);
        for slot in [egui::Theme::Dark, egui::Theme::Light] {
            let style = ctx.style_of(slot);
            assert_eq!(style.visuals.panel_fill, theme.bg_base);
            assert_eq!(style.visuals.window_fill, theme.bg_surface);
            assert!(!style.visuals.dark_mode);
        }
    }
}
