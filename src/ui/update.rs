use egui::{Align, CornerRadius, Frame, Layout, Margin, RichText, Stroke};

use crate::app::App;
use crate::i18n::gettext;
use crate::theme::{self, Icon};

pub fn show(app: &mut App, ctx: &egui::Context) {
    if !app.show_update {
        return;
    }
    let Some(release) = &app.update else {
        app.show_update = false;
        return;
    };
    let palette = app.palette;
    let locale = app.locale;
    let title = gettext(locale, "Update Spotifast");
    let mut close = ctx.input(|input| input.key_pressed(egui::Key::Escape));
    let frame = Frame::new()
        .fill(palette.overlay)
        .stroke(Stroke::new(1.0, palette.outline))
        .corner_radius(CornerRadius::same(theme::RADIUS + 4))
        .inner_margin(Margin::same(24))
        .shadow(egui::epaint::Shadow {
            offset: [0, 10],
            blur: 40,
            spread: 0,
            color: palette.shadow,
        });
    egui::Window::new(title.as_ref())
        .id(egui::Id::unique("spotifast-update"))
        .title_bar(false)
        .resizable(false)
        .auto_sized()
        .frame(frame)
        .default_width(420.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.set_width(420.0_f32.min((ctx.content_rect().width() - 64.0).max(240.0)));
            ui.horizontal(|ui| {
                theme::text(ui, title.as_ref(), theme::bold(20.0), palette.text);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    close |= theme::icon_button(
                        ui,
                        Icon::X,
                        18.0,
                        palette.secondary,
                        palette.text,
                        &gettext(locale, "Close update"),
                    )
                    .clicked();
                });
            });
            ui.add_space(4.0);
            theme::text(
                ui,
                format!("{} → {}", env!("CARGO_PKG_VERSION"), release.version),
                theme::regular(14.0),
                palette.secondary,
            );
            ui.add_space(20.0);
            // Even a stale installable or ready state only links to the release.
            match &app.update_support {
                None => {
                    theme::spinner(ui, 16.0, palette.accent);
                }
                Some(Err(notice)) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&notice.reason)
                                .font(theme::regular(14.0))
                                .color(palette.secondary),
                        )
                        .wrap(),
                    );
                }
                Some(Ok(_)) => {}
            }
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add(egui::Hyperlink::from_label_and_url(
                        RichText::new(gettext(locale, "Release notes"))
                            .font(theme::medium(13.0))
                            .color(palette.secondary),
                        &release.url,
                    ));
                });
            });
        });
    if close {
        app.show_update = false;
    }
}
