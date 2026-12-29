//! Settings › Desktops (src/desktops.rs): a shortcut for each desktop, the
//! one before and the one after; or macOS's own keys for them, in a click.

use gpui::prelude::FluentBuilder as _;
use gpui::*;

use super::{Recording, SettingsWindow};
use crate::desktops::Go;
use crate::settings::Settings;
use crate::style::{glass, symbol};

impl SettingsWindow {
    pub(super) fn render_desktops(&self, settings: &Settings, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let palette = self.palette;
        let heading = |text: &'static str| div().mt_3().mb_1().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(palette.secondary).child(text);
        let note = |text: &'static str| div().text_size(px(11.)).text_color(palette.secondary).child(text);
        let every: Vec<Go> = Go::all(crate::desktops::count()).collect();
        let recording = |go: Go| Recording::Key(go.key().into());
        let same = every.iter().any(|&go| recording(go).get(settings).is_some_and(|s| crate::hotkeys::same(&s, &go.macos_keys())));
        let trusted = crate::macos::accessibility(false);
        let (given, cleared) = (every.clone(), every.clone());
        div()
            .when(!trusted, |d| {
                d.child(
                    div()
                        .mt_2()
                        .p_2()
                        .rounded_md()
                        .bg(rgb(0xff9f0a).opacity(0.12))
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().flex_1().min_w_0().text_size(px(11.)).child(format!(
                            "Switching desktops needs Accessibility: allow {} in System Settings > Privacy & Security > Accessibility.",
                            crate::APP_NAME
                        )))
                        .child(glass(24., &palette).id("allow-desktops").px_3().text_size(px(12.)).child("Allow…").on_click(|_, _, cx| {
                            crate::macos::accessibility(true);
                            cx.open_url("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
                        })),
                )
            })
            .child(heading("Switch desktops without the slide:"))
            .child(note("At once, with the shortcuts here. Nothing else changes: apps and web pages still move, as Reduce Motion is left alone, and a swipe on the trackpad still slides."))
            .child(
                div()
                    .mt_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(glass(24., &palette).id("desktops-macos").px_3().text_size(px(12.)).child("Use macOS's Keys").on_click(move |_, _, cx| {
                        Settings::update(cx, |s| {
                            for &go in &given {
                                recording(go).take(s, Some(go.macos_keys()));
                            }
                        })
                    }))
                    .child(glass(24., &palette).id("desktops-none").px_3().text_size(px(12.)).child("Clear All").on_click(move |_, _, cx| {
                        Settings::update(cx, |s| {
                            for &go in &cleared {
                                recording(go).set(s, None);
                            }
                        })
                    })),
            )
            .child(div().mt_1().mb_1().child(note(if same {
                "While F2 is open, macOS's own shortcuts with these keys are off. They're back when F2 quits."
            } else {
                "⌃← and ⌃→ for the ones beside, ⌃1, ⌃2… for each. macOS's own are off while F2 is open, and back when it quits."
            })))
            .children(every.into_iter().enumerate().map(|(i, go)| {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .py(px(2.))
                    .child(div().w(px(20.)).flex().justify_center().child(symbol(go.about().0, 13., 0., palette.label, window)))
                    .child(div().flex_1().child(go.title()))
                    .child(self.recorder(400 + i, recording(go), settings, window, cx))
            }))
            .child(div().mt_2().child(note("With more than one display, they switch the one the pointer's on.")))
            .into_any_element()
    }
}
