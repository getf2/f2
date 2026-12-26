//! Settings › System Monitor (src/monitor.rs): on or off, what it shows in
//! the menu bar and how, and how often it looks.

use gpui::prelude::FluentBuilder as _;
use gpui::*;

use super::SettingsWindow;
use crate::settings::{MonitorStyle, Settings};
use crate::style::{SEMIBOLD, symbol};

impl SettingsWindow {
    pub(super) fn render_monitor(&mut self, settings: &Settings, window: &mut Window) -> AnyElement {
        let palette = self.palette;
        let m = settings.monitor.clone();
        let heading = |text: &'static str| div().mt_3().mb_1().text_size(px(12.)).font_weight(FontWeight::SEMIBOLD).text_color(palette.secondary).child(text);
        let note = |text: &'static str| div().text_size(px(11.)).text_color(palette.secondary).child(text);
        let check = |id: &'static str, label: &'static str, on: bool, enabled: bool, f: fn(&mut Settings)| {
            div()
                .id(id)
                .flex()
                .items_center()
                .gap_2()
                .py(px(3.))
                .when(!enabled, |d| d.opacity(0.45))
                .child(
                    div()
                        .size(px(14.))
                        .rounded_sm()
                        .border_1()
                        .border_color(palette.glass_border)
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(on, |d| d.bg(palette.accent).child(symbol("checkmark", 8., SEMIBOLD, palette.selected_text, window))),
                )
                .child(label)
                .when(enabled, |d| d.on_click(move |_, _, cx| Settings::update(cx, f)))
        };
        let choice = |id: &'static str, label: &'static str, on: bool, f: fn(&mut Settings)| {
            div()
                .id(id)
                .px_3()
                .py(px(3.))
                .rounded_md()
                .text_size(px(12.))
                .when(!m.on, |d| d.opacity(0.45))
                .when(on, |d| d.bg(palette.glass_selected))
                .child(label)
                .when(m.on, |d| d.on_click(move |_, _, cx| Settings::update(cx, f)))
        };
        div()
            .child(heading("System monitor:"))
            .child(check("monitor-on", "Show how your Mac's doing in the menu bar", m.on, true, |s| s.monitor.on = !s.monitor.on))
            .child(div().pl(px(22.)).child(note(
                "Click it for the last few minutes, every core, memory, the network and the disk, and the apps using the most, to quit. \
                 Hold ⌘ and drag it to where you want it in the menu bar.",
            )))
            .child(heading("In the menu bar:"))
            .child(check("monitor-processor", "Processor", m.processor, m.on, |s| s.monitor.processor = !s.monitor.processor))
            .child(check("monitor-memory", "Memory", m.memory, m.on, |s| s.monitor.memory = !s.monitor.memory))
            .child(check("monitor-graphics", "Graphics", m.graphics, m.on, |s| s.monitor.graphics = !s.monitor.graphics))
            .child(check("monitor-network", "Network", m.network, m.on, |s| s.monitor.network = !s.monitor.network))
            .child(heading("Shown as:"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(choice("monitor-both", "Graphs and Numbers", m.style == MonitorStyle::Both, |s| s.monitor.style = MonitorStyle::Both))
                    .child(choice("monitor-graphs", "Graphs", m.style == MonitorStyle::Graphs, |s| s.monitor.style = MonitorStyle::Graphs))
                    .child(choice("monitor-numbers", "Numbers", m.style == MonitorStyle::Numbers, |s| s.monitor.style = MonitorStyle::Numbers)),
            )
            .child(div().pl(px(2.)).child(note("The network is always numbers.")))
            .child(heading("Memory shows:"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(choice("monitor-pressure", "Pressure", !m.memory_used, |s| s.monitor.memory_used = false))
                    .child(choice("monitor-used", "How Much Is Used", m.memory_used, |s| s.monitor.memory_used = true)),
            )
            .child(div().pl(px(2.)).child(note(
                "Pressure is the one that says whether your Mac needs more: macOS fills most of the memory even when there's plenty. \
                 It turns orange when memory's tight, and red when it's nearly out.",
            )))
            .child(heading("Looks every:"))
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(choice("monitor-1", "Second", m.every == 1, |s| s.monitor.every = 1))
                    .child(choice("monitor-2", "2 Seconds", m.every == 2, |s| s.monitor.every = 2))
                    .child(choice("monitor-5", "5 Seconds", m.every == 5, |s| s.monitor.every = 5)),
            )
            .child(div().pl(px(2.)).child(note("It rests while the screen's asleep.")))
            .into_any_element()
    }
}
