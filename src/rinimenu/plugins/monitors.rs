//! Monitors: night light (on now, its schedule, warmth and fade), sunlight mode (inverted now,
//! the light sensor and its thresholds) and each monitor with its night light, sunlight and
//! touch switches, as a page; night light also as a toolbar button and a home tile, sunlight mode
//! as a toolbar button and a widget (flashed under the clock when it switches).

use chrono::{DateTime, Local};

use crate::config::action::{NightCmd, SunlightCmd};
use crate::config::edit::{ConfigEdit, EditValue};
use crate::config::{Action, NIGHT_MAX_K, NIGHT_MIN_K, NightSchedule, format_clock};
use crate::rinimenu::plugin::{Cx, Effect, MonitorCx, Plugin, PluginInfo, SunlightCx, ToolSpec, ToolView, WidgetInput, WidgetSpec, WidgetView};
use crate::night::{OutputNight, Plan, Source, SunDay};
use crate::backend::hdr::{HdrSetting, HdrSummary, HdrSupport};
use crate::sunlight::OutputSunlight;
use crate::ui::node::{Align, Node, Num, TextStyle, UiEvent, Variant};

const MONITOR: &str = "\u{f0379}";
const LAPTOP: &str = "\u{f0322}";
const MOON: &str = "\u{f0594}";
const TOUCH: &str = "\u{f0741}";
const SUN: &str = "\u{f0599}";

/// The light sensor's thresholds, in lux: from a dim room to full sun.
const LUX_STEPS: [u32; 14] = [50, 100, 200, 300, 400, 600, 800, 1000, 1500, 2000, 3000, 5000, 10000, 20000];

/// The fade choices, in minutes.
const FADES: [u32; 6] = [0, 10, 20, 30, 45, 60];
/// The start and end times step by this many minutes.
const TIME_STEP: u32 = 15;
/// The warmth slider's steps, in kelvin.
const WARMTH_STEP: u32 = 100;

const SCHEDULES: [(NightSchedule, &str); 4] = [
    (NightSchedule::Off, "Off"),
    (NightSchedule::Sun, "Sunset"),
    (NightSchedule::Times, "Custom"),
    (NightSchedule::Always, "Always"),
];

pub struct Monitors {
    info: PluginInfo,
}

impl Monitors {
    pub fn new() -> Monitors {
        Monitors {
            info: PluginInfo {
                id: "monitors".into(),
                title: "Monitors".into(),
                glyph: MONITOR.into(),
                page: true,
                widgets: vec![WidgetSpec::new("sunlight", "Sunlight mode")],
            },
        }
    }
}

fn hm(at: DateTime<Local>) -> String {
    at.format("%H:%M").to_string()
}

/// The next time in `TIME_STEP`s from `current` (minutes after midnight), around the clock.
fn time_step(current: u32, delta: i8) -> u32 {
    let day = 24 * 60;
    let snapped = if delta > 0 { current / TIME_STEP * TIME_STEP + TIME_STEP } else { current.div_ceil(TIME_STEP) * TIME_STEP };
    let snapped = if delta > 0 { snapped } else { snapped + day - TIME_STEP };
    snapped % day
}

fn fade_step(current: u32, delta: i8) -> u32 {
    if delta > 0 {
        FADES.iter().copied().find(|f| *f > current).unwrap_or(current)
    } else {
        FADES.iter().rev().copied().find(|f| *f < current).unwrap_or(0)
    }
}

fn fade_label(minutes: u32) -> String {
    if minutes == 0 { "Off".into() } else { format!("{minutes} min") }
}

fn warmth_value(kelvin: u32) -> f32 {
    (NIGHT_MAX_K - kelvin.clamp(NIGHT_MIN_K, NIGHT_MAX_K)) as f32 / (NIGHT_MAX_K - NIGHT_MIN_K) as f32
}

fn warmth_kelvin(value: f32) -> u32 {
    let k = NIGHT_MAX_K as f32 - value.clamp(0.0, 1.0) * (NIGHT_MAX_K - NIGHT_MIN_K) as f32;
    ((k / WARMTH_STEP as f32).round() as u32 * WARMTH_STEP).clamp(NIGHT_MIN_K, NIGHT_MAX_K)
}

/// What night light does now and until when, in a line.
fn describe(plan: &Plan) -> String {
    let (edge_on, edge_off) = match plan.source {
        Source::Sun => ("at sunset", "at sunrise"),
        _ => ("at", "at"),
    };
    if let Some(manual) = plan.manual {
        let state = if manual.on { format!("On by hand, {} K", plan.temperature) } else { "Off by hand".into() };
        return match manual.until {
            Some(until) => format!("{state}, back on schedule at {}", hm(until)),
            None => format!("{state}, until it's turned off"),
        };
    }
    match (plan.active, plan.source, plan.next_change) {
        (true, _, _) if plan.fading => {
            let way = if plan.window.is_some_and(|(start, end)| (end - Local::now()) < (Local::now() - start)) {
                "Cooling down"
            } else {
                "Warming up"
            };
            format!("{way}, {} K", plan.temperature)
        }
        (true, Source::Always, _) => format!("On, {} K", plan.temperature),
        (true, _, Some(end)) => format!("On, {} K, until {edge_off} {}", plan.temperature, hm(end)),
        (true, _, None) => format!("On, {} K", plan.temperature),
        (false, Source::Off, _) => "Off".into(),
        (false, _, Some(start)) => format!("Comes on {edge_on} {}", hm(start)),
        (false, _, None) => "Off".into(),
    }
}

/// The next threshold in `LUX_STEPS` from `current`, kept on its side of `other` (the on
/// threshold above the off one).
fn lux_step(current: u32, delta: i8, other: u32, above: bool) -> u32 {
    let next = if delta > 0 {
        LUX_STEPS.iter().copied().find(|s| *s > current).unwrap_or(current)
    } else {
        LUX_STEPS.iter().rev().copied().find(|s| *s < current).unwrap_or(current)
    };
    if (above && next <= other) || (!above && next >= other) { current } else { next }
}

/// What sunlight mode does now and why, in a line.
fn describe_sunlight(s: &SunlightCx, config: &crate::config::SunlightConfig) -> String {
    match s.manual {
        Some(true) if config.auto && s.sensor == Some(true) => return "Inverted by hand, until the light next changes.".into(),
        Some(false) => return "Normal by hand, until the light next changes.".into(),
        Some(true) => return "Inverted by hand.".into(),
        None => {}
    }
    if !config.auto {
        return "Not following the light sensor: switched here, from the toolbar or with Mod+Shift+I.".into();
    }
    match (s.sensor, s.lux) {
        (Some(false), _) => "No light sensor: switched here, from the toolbar or with Mod+Shift+I.".into(),
        (_, Some(lux)) => {
            let state = if s.active { "inverted" } else { "normal colours" };
            format!("{lux} lux now, {state}: inverts at {} lux or more, back at {} or less.", config.on_lux, config.off_lux)
        }
        _ => "Waiting for the light sensor.".into(),
    }
}

fn label(text: impl Into<String>, style: TextStyle) -> Node {
    Node::Label { text: text.into(), style, color: None, wrap: true }
}

/// How `[[output]]` names this monitor: the entry that matches it now, or for a new one the
/// connector of a built-in panel and the make, model and serial of anything else.
fn output_matcher(cx: &Cx<'_>, m: &MonitorCx) -> String {
    if let Some(entry) = cx.config.output_config(&m.name, &m.description) {
        return entry.match_.clone();
    }
    let description = m.description.trim();
    if m.builtin || description.is_empty() { m.name.clone() } else { format!("desc:{description}") }
}

fn monitor_card(cx: &Cx<'_>, m: &MonitorCx) -> Node {
    let mut rows = vec![Node::row(vec![
        Node::Glyph { glyph: if m.builtin { LAPTOP } else { MONITOR }.into(), size: Some(Num(26.0)), color: Some("primary".into()) },
        Node::column(vec![Node::styled(m.name.clone(), TextStyle::Body), label(m.description.trim(), TextStyle::Small)]),
        Node::spacer(),
    ])];
    if let Some((w, h, refresh)) = m.mode {
        let hz = f64::from(refresh) / 1000.0;
        let hz = if (hz - hz.round()).abs() < 0.05 { format!("{hz:.0}") } else { format!("{hz:.2}") };
        let scale = format!("{:.2}", m.scale).trim_end_matches('0').trim_end_matches('.').to_string();
        rows.push(label(format!("{w}×{h} at {hz} Hz, scale {scale}"), TextStyle::Small));
    }

    let night_on = cx.config.output_night(&m.name, &m.description);
    let can_night = !matches!(m.night, Some(OutputNight::NoGamma | OutputNight::Client));
    rows.push(Node::Toggle { id: format!("night:{}", m.name), label: Some("Night light".into()), value: night_on, enabled: can_night });
    match m.night {
        Some(OutputNight::NoGamma) => rows.push(label("Its colours can't be changed here (no gamma table).", TextStyle::Small)),
        Some(OutputNight::Client) => rows.push(label("Another app sets its colours.", TextStyle::Small)),
        _ => {}
    }
    rows.push(Node::Toggle {
        id: format!("sunlight:{}", m.name),
        label: Some("Sunlight mode".into()),
        value: cx.config.output_sunlight(&m.name, &m.description),
        enabled: m.sunlight != Some(OutputSunlight::NoGamma),
    });

    hdr_rows(cx, m, &mut rows);

    if !cx.monitors.touchscreens.is_empty() {
        let has_touch = !m.touchscreens.is_empty();
        rows.push(Node::Toggle {
            id: format!("touch:{}", m.name),
            label: Some("Touch".into()),
            value: m.touch && has_touch,
            enabled: has_touch,
        });
        let on_it = if has_touch { m.touchscreens.join(", ") } else { "No touchscreen on this monitor".into() };
        rows.push(label(on_it, TextStyle::Small));
        // A touchscreen on another monitor can be moved here.
        if cx.monitors.monitors.len() > 1 {
            for (device, _) in cx.monitors.touchscreens.iter().filter(|(_, on)| on.as_deref() != Some(m.name.as_str())) {
                rows.push(Node::row(vec![
                    Node::Button {
                        id: format!("use-touch:{}:{device}", m.name),
                        label: Some(format!("Use {device} here")),
                        glyph: Some(TOUCH.into()),
                        variant: Variant::Ghost,
                        vertical: false,
                        enabled: true,
                        countdown: None,
                        submit: None,
                        color: None,
                        text_color: None,
                    },
                    Node::spacer(),
                ]));
            }
        }
    }
    Node::card(Node::Column { gap: Some(Num(8.0)), align: Align::Default, children: rows })
}

/// The HDR choices, as `[[output]] hdr` has them.
const HDR_CHOICES: [(HdrSetting, &str); 3] = [(HdrSetting::Off, "Off"), (HdrSetting::OnDemand, "On demand"), (HdrSetting::On, "On")];

/// A monitor's HDR choice and what it does now (nothing for a monitor that can't show HDR).
fn hdr_rows(cx: &Cx<'_>, m: &MonitorCx, rows: &mut Vec<Node>) {
    let Some(hdr) = m.hdr else { return };
    match hdr.support {
        HdrSupport::Supported => {}
        HdrSupport::Monitor => return,
        HdrSupport::Driver => {
            rows.push(label("It can show HDR, but its driver can't send it.", TextStyle::Small));
            return;
        }
    }
    let setting = cx.config.output_config(&m.name, &m.description).and_then(|c| c.hdr).unwrap_or_default();
    rows.push(Node::row(vec![label("HDR", TextStyle::Body), Node::spacer()]));
    rows.push(Node::Segmented {
        id: format!("hdr:{}", m.name),
        options: HDR_CHOICES.iter().map(|(_, l)| l.to_string()).collect(),
        selected: HDR_CHOICES.iter().position(|(s, _)| *s == setting),
    });
    let inverted = cx.monitors.sunlight.active && cx.config.output_sunlight(&m.name, &m.description);
    rows.push(label(describe_hdr(&hdr, setting, inverted), TextStyle::Small));
}

/// What a monitor's HDR does now, in a line.
fn describe_hdr(hdr: &HdrSummary, setting: HdrSetting, inverted: bool) -> String {
    let now = if hdr.failed {
        "Switching to HDR failed; choose again to retry.".to_string()
    } else if inverted && hdr.effective != HdrSetting::Off {
        "Off while sunlight mode inverts its colours.".to_string()
    } else {
        match (hdr.effective, hdr.enabled) {
            (HdrSetting::Off, _) => "SDR: what apps send in HDR is fitted into it.".into(),
            (HdrSetting::On, true) => "In HDR; the desktop looks as it does without.".into(),
            (HdrSetting::On, false) => "Switching to HDR.".into(),
            (HdrSetting::OnDemand, true) => "In HDR for the fullscreen window.".into(),
            (HdrSetting::OnDemand, false) => "Switches to HDR while a fullscreen window shows HDR (a video, a game).".into(),
        }
    };
    if hdr.effective != setting { format!("{now} Switched by hand.") } else { now }
}

impl Plugin for Monitors {
    fn info(&self) -> &PluginInfo {
        &self.info
    }

    fn tools(&self) -> Vec<ToolSpec> {
        vec![ToolSpec::new("night", "Night light"), ToolSpec::new("sunlight", "Sunlight mode")]
    }

    fn tool(&self, id: &str, cx: &Cx<'_>) -> Option<ToolView> {
        match id {
            "sunlight" => Some(ToolView::new(SUN, cx.monitors.sunlight.active)),
            _ => Some(ToolView::new(MOON, cx.night.plan(cx.config, cx.now).active)),
        }
    }

    /// On ↔ off; the schedule and the rest are on the page (right click).
    fn tool_input(&mut self, id: &str, input: WidgetInput, _cx: &Cx<'_>, out: &mut Vec<Effect>) {
        let WidgetInput::Click { button } = input;
        if button == 0x111 {
            out.push(Effect::OpenPage("monitors".into()));
        } else if id == "sunlight" {
            out.push(Effect::Action(Action::Sunlight(SunlightCmd::Set(None))));
        } else {
            out.push(Effect::Action(Action::Night(NightCmd::Set(None))));
        }
    }

    /// Sunlight mode, flashed under the clock when it switches.
    fn widget(&self, id: &str, cx: &Cx<'_>) -> Option<WidgetView> {
        if id != "sunlight" {
            return None;
        }
        let s = &cx.monitors.sunlight;
        let text = if s.active { "Inverted" } else { "Normal colours" };
        let view = WidgetView::glyph(SUN).with_text(text);
        Some(if s.active { view.with_color(crate::theme::Role::Primary) } else { view })
    }

    fn tiles(&self, cx: &Cx<'_>) -> Vec<Node> {
        let plan = cx.night.plan(cx.config, cx.now);
        vec![Node::Tile {
            id: "night-tile".into(),
            glyph: MOON.into(),
            label: "Night light".into(),
            detail: Some(if plan.active { format!("{} K", plan.temperature) } else { "Off".into() }),
            active: plan.active,
        }]
    }

    fn page(&self, cx: &Cx<'_>) -> Option<Node> {
        let night = &cx.config.night;
        let plan = cx.night.plan(cx.config, cx.now);
        let mut children = vec![
            Node::styled("Night light", TextStyle::Title),
            Node::Toggle { id: "night-now".into(), label: Some("On now".into()), value: plan.active, enabled: true },
            label(describe(&plan), TextStyle::Small),
            Node::Segmented {
                id: "schedule".into(),
                options: SCHEDULES.iter().map(|(_, l)| l.to_string()).collect(),
                selected: SCHEDULES.iter().position(|(s, _)| *s == night.schedule),
            },
        ];
        let (start, end) = night.times();
        let steppers = [
            Node::Stepper { id: "start".into(), label: "Starts at".into(), value: format_clock(start) },
            Node::Stepper { id: "end".into(), label: "Back to normal at".into(), value: format_clock(end) },
        ];
        match plan.source {
            Source::Off => children.push(label("No schedule: it comes on when switched on here, from the toolbar or with `night on`.", TextStyle::Small)),
            Source::Always => {}
            Source::Times => children.extend(steppers),
            Source::Sun => {
                if let Some((lat, lon)) = cx.config.night_location() {
                    let line = match crate::night::sun_day(cx.now.date_naive(), lat, lon) {
                        SunDay::Normal { rise, set } => {
                            format!("Today the sun rises at {} and sets at {}.", hm(rise.with_timezone(&Local)), hm(set.with_timezone(&Local)))
                        }
                        SunDay::PolarDay => "The sun doesn't set today.".into(),
                        SunDay::PolarNight => "The sun doesn't rise today.".into(),
                    };
                    children.push(label(line, TextStyle::Small));
                }
            }
            Source::SunWithoutPlace => {
                children.push(label(
                    "Set a place on the Weather page (or [night] latitude and longitude) to follow the sun. Until then it goes by these times:",
                    TextStyle::Small,
                ));
                children.extend(steppers);
            }
        }
        let warmth = cx.night.preview.unwrap_or_else(|| night.temperature());
        children.push(label("Warmth", TextStyle::Body));
        children.push(Node::Slider {
            id: "warmth".into(),
            value: Num::from(warmth_value(warmth)),
            glyph: Some(MOON.into()),
            label: Some(format!("{warmth} K")),
        });
        children.push(Node::Stepper { id: "fade".into(), label: "Fade".into(), value: fade_label(night.fade_minutes()) });

        let sun = &cx.config.sunlight;
        let s = &cx.monitors.sunlight;
        children.push(Node::styled("Sunlight mode", TextStyle::Title));
        children.push(label("The colours inverted, so the screen stays readable in bright light.", TextStyle::Small));
        children.push(Node::Toggle { id: "sunlight-now".into(), label: Some("Inverted now".into()), value: s.active, enabled: true });
        children.push(label(describe_sunlight(s, sun), TextStyle::Small));
        children.push(Node::Toggle {
            id: "sunlight-auto".into(),
            label: Some("Follow the light sensor".into()),
            value: sun.auto,
            enabled: true,
        });
        if sun.auto && s.sensor != Some(false) {
            children.push(Node::Stepper { id: "sunlight-on".into(), label: "Inverted from".into(), value: format!("{} lux", sun.on_lux) });
            children.push(Node::Stepper { id: "sunlight-off".into(), label: "Back to normal at".into(), value: format!("{} lux", sun.off_lux) });
        }
        children.push(Node::Toggle {
            id: "sunlight-video".into(),
            label: Some("Videos keep their colours".into()),
            value: sun.keep_video,
            enabled: true,
        });
        children.push(Node::Toggle {
            id: "sunlight-brightness".into(),
            label: Some("Full brightness while inverted".into()),
            value: sun.max_brightness,
            enabled: true,
        });
        if !cx.monitors.monitors.is_empty() && cx.monitors.monitors.iter().all(|m| m.sunlight == Some(OutputSunlight::NoGamma)) {
            children.push(label("No monitor here has a gamma table to invert.", TextStyle::Small));
        }

        children.push(Node::styled("Monitors", TextStyle::Title));
        for m in &cx.monitors.monitors {
            children.push(monitor_card(cx, m));
        }
        if cx.monitors.touchscreens.is_empty() {
            children.push(label("No touchscreen connected.", TextStyle::Small));
        }
        Some(Node::Column { gap: Some(Num(12.0)), align: Align::Default, children })
    }

    fn event(&mut self, event: UiEvent, cx: &Cx<'_>, out: &mut Vec<Effect>) {
        let night = &cx.config.night;
        let set = |key: &str, value: EditValue| Effect::EditConfig(vec![ConfigEdit::set(&["night", key], value)]);
        let monitor = |name: &str| cx.monitors.monitors.iter().find(|m| m.name == name);
        match event {
            UiEvent::Toggle { id, value } if id == "night-now" => {
                out.push(Effect::Action(Action::Night(NightCmd::Set(Some(value)))));
            }
            UiEvent::Click { id } if id == "night-tile" => out.push(Effect::Action(Action::Night(NightCmd::Set(None)))),
            UiEvent::Toggle { id, value } if id == "sunlight-now" => {
                out.push(Effect::Action(Action::Sunlight(SunlightCmd::Set(Some(value)))));
            }
            UiEvent::Toggle { id, value } if id.starts_with("sunlight-") && !id.contains(':') => {
                let key = match id.as_str() {
                    "sunlight-auto" => "auto",
                    "sunlight-video" => "keep_video",
                    "sunlight-brightness" => "max_brightness",
                    _ => return,
                };
                out.push(Effect::EditConfig(vec![ConfigEdit::set(&["sunlight", key], EditValue::Bool(value))]));
                if key == "auto" && value {
                    // Following the sensor again: what was set by hand gives way.
                    out.push(Effect::Action(Action::Sunlight(SunlightCmd::Auto)));
                }
            }
            UiEvent::Select { id, index } if id.starts_with("hdr:") => {
                let (Some(m), Some((setting, _))) = (id.strip_prefix("hdr:").and_then(monitor), HDR_CHOICES.get(index)) else { return };
                let matcher = output_matcher(cx, m);
                let value = EditValue::Str(setting.name().into());
                out.push(Effect::EditConfig(vec![ConfigEdit::set_in(&["output"], ("match", &matcher), "hdr", value)]));
            }
            UiEvent::Select { id, index } if id == "schedule" => {
                if let Some((schedule, _)) = SCHEDULES.get(index) {
                    out.push(set("schedule", EditValue::Str(schedule.as_str().into())));
                    // A switch made by hand was for the old schedule.
                    out.push(Effect::Action(Action::Night(NightCmd::Auto)));
                }
            }
            UiEvent::Step { id, delta } => {
                let (start, end) = night.times();
                let sun = &cx.config.sunlight;
                let lux = |key: &str, value: u32| Effect::EditConfig(vec![ConfigEdit::set(&["sunlight", key], EditValue::Int(i64::from(value)))]);
                match id.as_str() {
                    "start" => out.push(set("start", EditValue::Str(format_clock(time_step(start, delta))))),
                    "end" => out.push(set("end", EditValue::Str(format_clock(time_step(end, delta))))),
                    "fade" => out.push(set("fade", EditValue::Int(i64::from(fade_step(night.fade_minutes(), delta))))),
                    "sunlight-on" => out.push(lux("on_lux", lux_step(sun.on_lux, delta, sun.off_lux, true))),
                    "sunlight-off" => out.push(lux("off_lux", lux_step(sun.off_lux, delta, sun.on_lux, false))),
                    _ => {}
                }
            }
            // Shown on every monitor while dragged; written when let go.
            UiEvent::Slide { id, value, done } if id == "warmth" => {
                let kelvin = warmth_kelvin(value);
                if done {
                    out.push(set("temperature", EditValue::Int(i64::from(kelvin))));
                    out.push(Effect::Action(Action::Night(NightCmd::Preview(None))));
                } else {
                    out.push(Effect::Action(Action::Night(NightCmd::Preview(Some(kelvin)))));
                }
            }
            UiEvent::Toggle { id, value } => {
                let (key, name) = match id.split_once(':') {
                    Some(("night", name)) => ("night", name),
                    Some(("sunlight", name)) => ("sunlight", name),
                    Some(("touch", name)) => ("touch", name),
                    _ => return,
                };
                let Some(m) = monitor(name) else { return };
                let matcher = output_matcher(cx, m);
                out.push(Effect::EditConfig(vec![ConfigEdit::set_in(&["output"], ("match", &matcher), key, EditValue::Bool(value))]));
            }
            UiEvent::Click { id } => {
                let Some((name, device)) = id.strip_prefix("use-touch:").and_then(|rest| rest.split_once(':')) else { return };
                let Some(m) = monitor(name) else { return };
                let entry = cx
                    .config
                    .device_config(device)
                    .map_or_else(|| crate::config::normalize_device_name(device), |d| d.name.clone());
                let matcher = output_matcher(cx, m);
                out.push(Effect::EditConfig(vec![ConfigEdit::set_in(
                    &["input", "device"],
                    ("name", &entry),
                    "output",
                    EditValue::Str(matcher),
                )]));
            }
            _ => {}
        }
    }
}

impl crate::state::Rini {
    /// Takes the monitors and touchscreens in again for the Monitors page; true when something
    /// changed.
    pub fn refresh_monitors_cx(&mut self) -> bool {
        let lid_output = self.config.idle.lid_output.clone();
        let mut touchscreens: Vec<(String, Option<String>)> =
            self.touch.devices.values().map(|name| (name.clone(), self.touch_output(name).map(|o| o.name()))).collect();
        touchscreens.sort();
        touchscreens.dedup();
        let monitors = self
            .outputs
            .iter()
            .map(|os| {
                let output = &os.output;
                let name = output.name();
                let description = crate::backend::udev::output_description(output);
                MonitorCx {
                    mode: output.current_mode().map(|m| (m.size.w, m.size.h, m.refresh)),
                    scale: output.current_scale().fractional_scale(),
                    night: self.night.outputs.get(&name).copied(),
                    sunlight: self.sunlight.outputs.get(&name).copied(),
                    touch: self.config.output_touch(&name, &description),
                    touchscreens: touchscreens.iter().filter(|(_, on)| on.as_deref() == Some(name.as_str())).map(|(d, _)| d.clone()).collect(),
                    builtin: crate::power::lid::is_panel(&name, lid_output.as_deref()),
                    hdr: os.hdr,
                    name,
                    description,
                }
            })
            .collect();
        let sunlight = SunlightCx {
            active: self.sunlight.active,
            manual: self.sunlight.manual,
            lux: self.sunlight.lux.filter(|_| self.config.sunlight.auto).map(round_lux),
            sensor: self.sunlight.has_sensor,
        };
        let fresh = crate::rinimenu::plugin::MonitorsCx { monitors, touchscreens, sunlight };
        if fresh == self.monitors_cx {
            return false;
        }
        self.monitors_cx = fresh;
        true
    }
}

/// Lux to two significant digits (19, 220, 1500): what the page shows, so it isn't redrawn for
/// every flicker of the light.
fn round_lux(lux: f64) -> u32 {
    let lux = lux.max(0.0).round() as u32;
    let mut unit = 1;
    while lux / unit >= 100 {
        unit *= 10;
    }
    (lux + unit / 2) / unit * unit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sunlight_steps() {
        // The on threshold climbs and falls through the steps but stays above the off one.
        assert_eq!(lux_step(1500, 1, 400, true), 2000);
        assert_eq!(lux_step(1500, -1, 400, true), 1000);
        assert_eq!(lux_step(600, -1, 400, true), 600);
        assert_eq!(lux_step(20000, 1, 400, true), 20000);
        // And the off one below it.
        assert_eq!(lux_step(400, 1, 1500, false), 600);
        assert_eq!(lux_step(1000, 1, 1500, false), 1000);
        assert_eq!(lux_step(50, -1, 1500, false), 50);
        // An odd value snaps to the next step that way.
        assert_eq!(lux_step(1234, 1, 400, true), 1500);
        assert_eq!(lux_step(1234, -1, 400, true), 1000);
        assert_eq!((round_lux(19.4), round_lux(223.0), round_lux(1549.0), round_lux(98765.0)), (19, 220, 1500, 99000));
    }

    #[test]
    fn sunlight_switches_write_the_config() {
        let config = crate::config::Config::default();
        let monitors = crate::rinimenu::plugin::MonitorsCx {
            monitors: vec![MonitorCx { name: "eDP-1".into(), builtin: true, ..Default::default() }],
            ..Default::default()
        };
        let cx = Cx {
            now: chrono::Local::now(),
            config: &config,
            sysinfo: &Default::default(),
            procs: &Default::default(),
            levels: &Default::default(),
            services: &Default::default(),
            keep_awake: Default::default(),
            awake_hold: None,
            output: None,
            widgets: &[],
            tools: &[],
            notification_images: &std::collections::HashMap::new(),
            clipboard: &Default::default(),
            monitors: &monitors,
            night: &Default::default(),
            plugins: &[],
            kb_layout: &(0, Vec::new()),
            input_devices: &[],
        };
        let mut plugin = Monitors::new();
        let edits = |event: UiEvent, plugin: &mut Monitors| {
            let mut out = Vec::new();
            plugin.event(event, &cx, &mut out);
            out
        };
        let out = edits(UiEvent::Toggle { id: "sunlight:eDP-1".into(), value: false }, &mut plugin);
        assert!(matches!(&out[..], [Effect::EditConfig(e)]
            if *e == vec![ConfigEdit::set_in(&["output"], ("match", "eDP-1"), "sunlight", EditValue::Bool(false))]));
        let out = edits(UiEvent::Toggle { id: "sunlight-video".into(), value: false }, &mut plugin);
        assert!(matches!(&out[..], [Effect::EditConfig(e)] if *e == vec![ConfigEdit::set(&["sunlight", "keep_video"], EditValue::Bool(false))]));
        // Following the sensor again drops what was set by hand.
        let out = edits(UiEvent::Toggle { id: "sunlight-auto".into(), value: true }, &mut plugin);
        assert!(matches!(&out[..], [Effect::EditConfig(_), Effect::Action(Action::Sunlight(SunlightCmd::Auto))]));
        let out = edits(UiEvent::Step { id: "sunlight-off".into(), delta: 1 }, &mut plugin);
        assert!(matches!(&out[..], [Effect::EditConfig(e)] if *e == vec![ConfigEdit::set(&["sunlight", "off_lux"], EditValue::Int(600))]));
        let out = edits(UiEvent::Toggle { id: "sunlight-now".into(), value: true }, &mut plugin);
        assert!(matches!(&out[..], [Effect::Action(Action::Sunlight(SunlightCmd::Set(Some(true))))]));
        assert!(plugin.page(&cx).is_some());
        assert!(plugin.widget("sunlight", &cx).is_some());
    }

    #[test]
    fn the_hdr_choice_writes_the_config() {
        use crate::backend::hdr::{HdrSetting, HdrSummary, HdrSupport};
        let config = crate::config::Config::parse("[[output]]\nmatch = \"desc:Acme HDR 7\"\nhdr = \"on-demand\"\n", None).unwrap();
        let summary = |support| HdrSummary {
            support,
            failed: false,
            effective: HdrSetting::OnDemand,
            available: support == HdrSupport::Supported,
            enabled: false,
            display: None,
        };
        let monitors = crate::rinimenu::plugin::MonitorsCx {
            monitors: vec![
                MonitorCx { name: "DP-1".into(), description: "Acme HDR 7".into(), hdr: Some(summary(HdrSupport::Supported)), ..Default::default() },
                MonitorCx { name: "DP-2".into(), description: "Acme SDR 1".into(), hdr: Some(summary(HdrSupport::Monitor)), ..Default::default() },
            ],
            ..Default::default()
        };
        let cx = Cx {
            now: chrono::Local::now(),
            config: &config,
            sysinfo: &Default::default(),
            procs: &Default::default(),
            levels: &Default::default(),
            services: &Default::default(),
            keep_awake: Default::default(),
            awake_hold: None,
            output: None,
            widgets: &[],
            tools: &[],
            notification_images: &std::collections::HashMap::new(),
            clipboard: &Default::default(),
            monitors: &monitors,
            night: &Default::default(),
            plugins: &[],
            kb_layout: &(0, Vec::new()),
            input_devices: &[],
        };
        // The HDR monitor shows its choice as set; the SDR one has none.
        let card = |m: &MonitorCx| serde_json::to_string(&monitor_card(&cx, m)).unwrap();
        let hdr = card(&monitors.monitors[0]);
        assert!(hdr.contains("hdr:DP-1") && hdr.contains("On demand") && hdr.contains("while a fullscreen window shows HDR"), "{hdr}");
        assert!(!card(&monitors.monitors[1]).contains("hdr:"));
        let mut plugin = Monitors::new();
        let mut out = Vec::new();
        plugin.event(UiEvent::Select { id: "hdr:DP-1".into(), index: 2 }, &cx, &mut out);
        assert!(matches!(&out[..], [Effect::EditConfig(e)]
            if *e == vec![ConfigEdit::set_in(&["output"], ("match", "desc:Acme HDR 7"), "hdr", EditValue::Str("on".into()))]));
        // What's in force, said as it is.
        let on = HdrSummary { effective: HdrSetting::On, enabled: true, ..summary(HdrSupport::Supported) };
        assert_eq!(describe_hdr(&on, HdrSetting::OnDemand, false), "In HDR; the desktop looks as it does without. Switched by hand.");
        assert_eq!(describe_hdr(&on, HdrSetting::On, true), "Off while sunlight mode inverts its colours.");
        let failed = HdrSummary { failed: true, ..on };
        assert!(describe_hdr(&failed, HdrSetting::On, false).starts_with("Switching to HDR failed"));
    }

    #[test]
    fn steps() {
        assert_eq!(time_step(20 * 60, 1), 20 * 60 + 15);
        assert_eq!(time_step(20 * 60, -1), 19 * 60 + 45);
        assert_eq!(time_step(23 * 60 + 45, 1), 0);
        assert_eq!(time_step(0, -1), 23 * 60 + 45);
        // An odd time snaps to the step that way.
        assert_eq!(time_step(20 * 60 + 7, 1), 20 * 60 + 15);
        assert_eq!(time_step(20 * 60 + 7, -1), 20 * 60);
        assert_eq!(fade_step(30, 1), 45);
        assert_eq!(fade_step(0, -1), 0);
        assert_eq!(fade_step(60, 1), 60);
        assert_eq!(warmth_kelvin(warmth_value(3500)), 3500);
        assert_eq!(warmth_kelvin(0.0), NIGHT_MAX_K);
        assert_eq!(warmth_kelvin(1.0), NIGHT_MIN_K);
    }
}
